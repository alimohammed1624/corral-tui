use crate::{Error, Event, Result, control::Rpc};
use futures_util::future::try_join_all;
use serde::{Deserialize, Deserializer};
use serde_json::json;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{broadcast, watch};

pub(crate) fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(
    d: D,
) -> std::result::Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Clone, Debug, Default)]
pub struct Model {
    pub sessions: Vec<Session>,
}
impl Model {
    pub fn find_block(&self, id: &str) -> Option<(&Session, &Block)> {
        self.sessions
            .iter()
            .find_map(|s| s.blocks().find(|b| b.block_id == id).map(|b| (s, b)))
    }
}
#[derive(Clone, Debug, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    #[serde(default)]
    pub label: String,
}
#[derive(Clone, Debug, Deserialize)]
pub struct Session {
    pub session_id: String,
    pub revision: u64,
    #[serde(default)]
    pub label: String,
    pub active_window_id: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub windows: Vec<Window>,
}
impl Session {
    pub fn blocks(&self) -> impl Iterator<Item = &Block> {
        self.windows
            .iter()
            .flat_map(|w| &w.layers)
            .flat_map(|l| &l.blocks)
    }
    fn blocks_mut(&mut self) -> impl Iterator<Item = &mut Block> {
        self.windows
            .iter_mut()
            .flat_map(|w| &mut w.layers)
            .flat_map(|l| &mut l.blocks)
    }
}
#[derive(Clone, Debug, Deserialize)]
pub struct Window {
    pub window_id: String,
    #[serde(default)]
    pub label: String,
    pub focused_block_id: Option<String>,
    pub zoomed_block_id: Option<String>,
    pub tiled_zoomed_block_id: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub layers: Vec<Layer>,
}
pub type Rect = [f64; 4];
#[derive(Clone, Debug, Deserialize)]
pub struct Layer {
    pub layer_id: String,
    pub kind: String,
    pub bounds: Rect,
    pub state: Option<String>,
    pub layout: Option<Node>,
    #[serde(default, deserialize_with = "nullable")]
    pub blocks: Vec<Block>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct Node {
    pub rect: Rect,
    pub block_id: Option<String>,
    pub split: Option<Box<Split>>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct Split {
    pub split_id: String,
    pub direction: String,
    pub ratio: f64,
    pub before: Node,
    pub after: Node,
}
#[derive(Clone, Debug, Deserialize)]
pub struct Block {
    pub block_id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub creator_name: String,
    #[serde(default)]
    pub flavor: String,
    pub host_id: Option<String>,
    pub owner: Option<String>,
    /// Populated in the live model, absent in plain session.view replies.
    #[serde(skip)]
    pub title: String,
    #[serde(skip)]
    pub programs: Vec<ProgramStatus>,
}
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProgramState {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
    #[serde(other)]
    Unknown,
}
#[derive(Clone, Debug, Deserialize)]
pub struct ProgramStatus {
    #[serde(default)]
    pub id: String,
    pub state: ProgramState,
    pub kind: Option<String>,
    pub progress: Option<u8>,
    pub app: Option<String>,
    pub effective_app: Option<String>,
    pub title: Option<String>,
    pub msg: Option<String>,
    pub updated_at: Option<String>,
}

pub(crate) struct Follower {
    pub model: Model,
    list_seq: u64,
    // session.view does not include terminal metadata. Track independent
    // watermarks for the two read methods, even during bootstrap.
    metadata: HashMap<String, [u64; 2]>,
}

impl Follower {
    pub async fn load(rpc: &Rpc) -> Result<Self> {
        let result = rpc
            .call(
                "session.bootstrap",
                json!({"event_scope":"all","attach_session_ids":[]}),
            )
            .await?;
        let sessions: Option<Vec<SessionSummary>> =
            serde_json::from_value(result.payload["attach_all"]["sessions"].clone())?;
        let mut this = Self {
            model: Model::default(),
            list_seq: result.seq,
            metadata: HashMap::new(),
        };
        // Preserve sidebar order even when the sessions answer out of order.
        for chunk in sessions.unwrap_or_default().chunks(16) {
            let views = try_join_all(chunk.iter().map(|s| Self::view(rpc, &s.session_id))).await?;
            this.install(rpc, views.into_iter().flatten().collect())
                .await?;
        }
        Ok(this)
    }
    async fn view(rpc: &Rpc, sid: &str) -> Result<Option<Session>> {
        let result = match rpc.call("session.view", json!({"session_id":sid})).await {
            Err(Error::Server { status: 404, .. }) => return Ok(None),
            other => other?,
        };
        Ok(Some(serde_json::from_value(result.payload)?))
    }
    async fn install(&mut self, rpc: &Rpc, mut views: Vec<Session>) -> Result<()> {
        let mut reads = Vec::new();
        for session in &mut views {
            let sid = session.session_id.clone();
            let old = self.model.sessions.iter().find(|s| s.session_id == sid);
            let mut previous: HashMap<_, _> = old
                .into_iter()
                .flat_map(Session::blocks)
                .map(|b| (&b.block_id, b))
                .collect();
            for b in session.blocks_mut() {
                if let Some(prev) = previous.remove(&b.block_id) {
                    b.title.clone_from(&prev.title);
                    b.programs.clone_from(&prev.programs);
                } else if b.creator_name == "com.superlogical.terminal" {
                    reads.push((sid.clone(), b));
                }
            }
            for key in previous.keys() {
                self.metadata.remove(*key);
            }
        }
        // Batch across sessions too. Keep separate read watermarks so a
        // late title reply cannot suppress a newer program status or vice versa.
        for chunk in reads.chunks_mut(8) {
            let replies = try_join_all(chunk.iter().flat_map(|(sid, b)| {
                [
                    metadata(rpc, sid, &b.block_id, 0),
                    metadata(rpc, sid, &b.block_id, 1),
                ]
            }))
            .await?;
            let mut replies = replies.into_iter();
            for (_, b) in chunk {
                let seq = [
                    store(b, 0, replies.next().unwrap())?,
                    store(b, 1, replies.next().unwrap())?,
                ];
                self.metadata.insert(b.block_id.clone(), seq);
            }
        }
        for session in views {
            match self
                .model
                .sessions
                .iter_mut()
                .find(|s| s.session_id == session.session_id)
            {
                Some(s) => *s = session,
                None => self.model.sessions.push(session),
            }
        }
        Ok(())
    }

    async fn apply(&mut self, rpc: &Rpc, event: &Event) -> Result<bool> {
        if event.seq <= self.list_seq {
            return Ok(false);
        }
        let sid = event.session_id.as_deref().unwrap_or_default();
        match event.name.as_str() {
            "session_created" | "session_destroyed" | "session_moved" | "event_dropped" => {
                *self = Self::load(rpc).await?
            }
            "session_view_changed" => {
                let rev = event.payload["revision"].as_u64();
                if self
                    .model
                    .sessions
                    .iter()
                    .any(|s| s.session_id == sid && rev.is_some_and(|r| r <= s.revision))
                {
                    return Ok(false);
                }
                if let Some(session) = Self::view(rpc, sid).await? {
                    self.install(rpc, vec![session]).await?;
                }
            }
            "block_event" => {
                let i = match event.payload["name"].as_str() {
                    Some("title_changed") => 0,
                    Some("program_status_changed" | "program_status_removed") => 1,
                    _ => return Ok(false),
                };
                let Some(bid) = event.payload["block_id"].as_str() else {
                    return Ok(false);
                };
                let Some(seq) = self.metadata.get_mut(bid) else {
                    return Ok(false);
                };
                if event.seq <= seq[i] {
                    return Ok(false);
                }
                let Some(b) = self
                    .model
                    .sessions
                    .iter_mut()
                    .find(|s| s.session_id == sid)
                    .and_then(|s| s.blocks_mut().find(|b| b.block_id == bid))
                else {
                    return Ok(false);
                };
                // Re-read all records to cover removals and inherited app changes.
                let response = metadata(rpc, sid, &b.block_id, i).await?;
                seq[i] = store(b, i, response)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub async fn follow(
        mut self,
        rpc: &Rpc,
        mut events: broadcast::Receiver<Arc<Event>>,
        model: &watch::Sender<Arc<Model>>,
    ) -> Result<()> {
        loop {
            match events.recv().await {
                Ok(event) => {
                    if !self.apply(rpc, &event).await? {
                        continue;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => self = Self::load(rpc).await?,
                Err(_) => return Err(Error::Disconnected),
            }
            model.send_replace(Arc::new(self.model.clone()));
        }
    }
}

async fn metadata(
    rpc: &Rpc,
    sid: &str,
    bid: &str,
    index: usize,
) -> Result<Option<crate::Response>> {
    let method = if index == 0 {
        "com.superlogical.terminal.title"
    } else {
        "com.superlogical.terminal.program_status"
    };
    let response = match rpc
        .call(method, json!({"session_id":sid,"block_id":bid,"args":{}}))
        .await
    {
        Err(Error::Server { .. }) => return Ok(None), // deleted block or older creator
        other => other?,
    };
    Ok(Some(response))
}
fn store(b: &mut Block, index: usize, response: Option<crate::Response>) -> Result<u64> {
    let Some(response) = response else {
        return Ok(0);
    };
    if index == 0 {
        b.title = response.payload["title"]
            .as_str()
            .unwrap_or_default()
            .into();
    } else {
        b.programs = serde_json::from_value::<Option<_>>(response.payload["records"].clone())?
            .unwrap_or_default();
    }
    Ok(response.seq)
}
