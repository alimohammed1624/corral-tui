//! Reconnecting watch channel. Dropping all receivers cancels connection,
//! backoff, and pending subscription reads.
use crate::{
    Change, Client, Endpoint, Error, Event, Events, LAYOUT, Layout, Result, Snapshot, Terminal,
};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ConnectionState {
    #[default]
    Connecting,
    Connected,
    Backoff {
        error: String,
        retry_in: Duration,
    },
}

#[derive(Clone, Debug, Default)]
pub struct Model {
    pub connection: ConnectionState,
    /// Increments on each successful subscription. Sequence numbers and
    /// attachments from a previous connection must then be discarded.
    pub epoch: u64,
    pub seq: u64,
    pub version: u64,
    pub layout: Arc<Layout>,
    pub document: Option<Arc<crate::Document>>,
    /// If the app changes schema, keep reporting terminals independently.
    pub layout_error: Option<String>,
    pub terminals: BTreeMap<String, Arc<Terminal>>,
    pub unplaced: Vec<String>,
}

impl Model {
    fn reset(&mut self, snapshot: Snapshot) {
        self.seq = snapshot.seq;
        self.terminals = snapshot
            .terminals
            .into_iter()
            .map(|t| (t.address.clone(), Arc::new(t)))
            .collect();
    }
    async fn refresh(&mut self, c: &Client) -> Result<()> {
        self.set_document(c.doc_get(LAYOUT).await?);
        Ok(())
    }
    fn set_document(&mut self, doc: crate::Document) {
        self.version = doc.version;
        match Layout::project(&doc.value) {
            Ok(layout) => {
                self.document = Some(Arc::new(doc));
                self.layout = Arc::new(layout);
                self.layout_error = None;
            }
            Err(e) => {
                self.layout_error = Some(e.to_string());
            }
        }
        self.index();
    }
    /// Immediately reflect a local edit without replacing the subscription
    /// or skipping queued lifecycle events (in particular, restarts).
    pub async fn reload(&mut self, c: &Client) -> Result<()> {
        let (list, doc) = tokio::try_join!(c.list(false), c.doc_get(LAYOUT))?;
        self.terminals = list
            .terminals
            .into_iter()
            .map(|t| (t.address.clone(), Arc::new(t)))
            .collect();
        self.set_document(doc);
        Ok(())
    }

    fn index(&mut self) {
        let mut refs = HashSet::new();
        self.layout.visit(|node| {
            if let Some(t) = node.terminal() {
                refs.insert(t.to_owned());
            }
        });
        self.unplaced = self
            .terminals
            .keys()
            .filter(|t| !refs.contains(*t))
            .cloned()
            .collect();
    }
    /// Apply an item from Client::model's subscription. Returns false for
    /// heartbeats, unknown methods and superseded changes. On error, obtain
    /// a fresh model and subscription, as Endpoint::watch does.
    pub async fn apply_event(&mut self, c: &Client, event: Event) -> Result<bool> {
        match event {
            Event::Missed(s) if s.seq >= self.seq => {
                self.reset(s);
                self.refresh(c).await?;
            }
            Event::Change(e) if e.seq > self.seq => {
                self.seq = e.seq;
                if e.kind == "doc" && e.machine.is_none() && e.data["name"] == LAYOUT {
                    if e.data["version"].as_u64() != Some(self.version) {
                        self.refresh(c).await?;
                    }
                } else {
                    self.change(e)?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
    fn change(&mut self, e: Change) -> Result<()> {
        let Some(id) = e.terminal else { return Ok(()) };
        let kind = e.kind.as_str();
        let mut data = e.data;
        if kind == "removed" {
            self.terminals.remove(&id);
            self.index();
        } else if matches!(kind, "created" | "restarted")
            || (kind == "labels" && data["record"].is_object())
        {
            let record: Terminal = serde_json::from_value(if kind == "labels" {
                data["record"].take()
            } else {
                data
            })?;
            if record.address != id {
                return Err(Error::Protocol("event address mismatch"));
            }
            self.terminals.insert(id, Arc::new(record));
            self.index();
        } else if let Some(record) = self.terminals.get_mut(&id) {
            // Only accept fields owned by this event. In particular, a turn's
            // state is a status word, unrelated to the terminal's lifecycle.
            let t = Arc::make_mut(record);
            macro_rules! update {
                ($($field:ident),+) => {
                    $(if let Some(v)=data.get_mut(stringify!($field)) {
                        t.$field=serde_json::from_value(v.take())?;
                    })+
                };
            }
            match kind {
                "foreground" => t.foreground = serde_json::from_value(data)?,
                "lost" | "finished" => {
                    t.foreground = None;
                    t.pid = None;
                    t.state = if kind == "lost" { "live" } else { "finished" }.into();
                    update!(reason, exit_code, signal, finished_ms);
                }
                "title" => {
                    update!(title);
                }
                "turn" => {
                    update!(turn);
                }
                "status" => {
                    update!(status, records, reported, status_ms);
                }
                "keep" => {
                    update!(keep);
                }
                "labels" => {
                    update!(labels);
                }
                "size" => {
                    update!(cols, rows);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Client {
    /// Subscribe first, then read the layout, so later changes queue safely.
    pub async fn model(&self) -> Result<(Model, Events)> {
        let (s, events) = self.subscribe().await?;
        let mut model = Model::default();
        model.reset(s);
        model.refresh(self).await?;
        model.epoch = 1;
        model.connection = ConnectionState::Connected;
        Ok((model, events))
    }
}

impl Endpoint {
    /// Latest complete state. While disconnected, retains the previous
    /// snapshot and reports backoff. Runs until the last receiver is dropped.
    pub fn watch(&self) -> watch::Receiver<Model> {
        let (tx, rx) = watch::channel(Model::default());
        let endpoint = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                _=tx.closed()=>{},
                _=endpoint.reconnect(&tx)=>{},
            }
        });
        rx
    }

    async fn reconnect(&self, tx: &watch::Sender<Model>) {
        let initial = Duration::from_millis(100);
        let mut delay = initial;
        loop {
            tx.send_modify(|m| m.connection = ConnectionState::Connecting);
            let result: Result<()> = async {
                let c = self.connect().await?;
                let (mut model, mut events) = c.model().await?;
                model.epoch = tx.borrow().epoch.saturating_add(1);
                tx.send_replace(model.clone());
                delay = initial;
                loop {
                    // Idle subscriptions receive heartbeats every 15 seconds.
                    let event = timeout(Duration::from_secs(50), events.recv())
                        .await
                        .map_err(|_| Error::Timeout)??;
                    if model.apply_event(&c, event).await? {
                        tx.send_replace(model.clone());
                    }
                }
            }
            .await;
            if let Err(e) = result {
                tx.send_modify(|m| {
                    m.connection = ConnectionState::Backoff {
                        error: e.to_string(),
                        retry_in: delay,
                    }
                });
            }
            sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(10));
        }
    }
}
