//! One control connection, with a data stream for visible and recently hidden blocks.
use super::{
    server::{self, Driver, Live, title},
    *,
};
use anyhow::{Context, Result, ensure};
use corral_rex as api;
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
};
use tokio::sync::watch;

pub struct Rex {
    pub name: String,
    pub address: Address,
}
#[async_trait]
impl Backend for Rex {
    fn host(&self) -> Host {
        Host {
            id: self.name.clone(),
            title: crate::config::Kind::Rex.title(&self.name),
            capabilities: Capabilities::all(),
        }
    }
    fn divider_mode(&self) -> DividerMode {
        DividerMode::Shared
    }
    fn native_paste(&self) -> bool {
        true
    }
    fn rename_limits(&self) -> RenameLimits {
        RenameLimits {
            session: Some(128),
            tab: Some(128),
            pane: Some(128),
        }
    }
    fn terminal_quirks(&self) -> TerminalQuirks {
        TerminalQuirks {
            pull_history_on_narrow_growth: true,
            break_wrap_above_scroll: true,
            clamp_image_columns: true,
        }
    }
    async fn run(self: Box<Self>, rx: Receiver<Request>, tx: Sender<Event>) -> Result<()> {
        server::run(&*self, rx, tx, None).await
    }
    async fn run_with_palette(
        self: Box<Self>,
        rx: Receiver<Request>,
        tx: Sender<Event>,
        palette: OuterPalette,
    ) -> Result<()> {
        server::run(&*self, rx, tx, Some(palette)).await
    }
}
async fn open(address: Address) -> Result<api::Client> {
    let (transport, remote) = match address {
        Address::Local => (api::Transport::discover()?, None),
        Address::Socket(path) => (api::Transport::unix(path), None),
        Address::Ssh { host, socket } => {
            let socket = socket.context("Missing remote socket")?;
            (api::Transport::ssh(&host, &socket)?, Some(socket.into()))
        }
    };
    let path = match remote {
        Some(path) => path,
        None => transport.local_path().await?.to_owned(),
    };
    api::Client::connect_once(transport)
        .await
        .map_err(|e| server::connect_error(e.into(), &path))
}
#[async_trait]
impl Driver for Rex {
    async fn connect(&self, colors: server::Colors) -> Result<Box<dyn Live>> {
        let client = super::remote::connect(&self.address, crate::config::Kind::Rex, open).await?;
        Ok(Box::new(Control {
            colors,
            name: self.name.clone(),
            model: client.model(),
            lifecycle: client.events(),
            published: HashMap::new(),
            state: client.connection(),
            client,
            streams: HashMap::new(),
            prepared: None,
            retiring: tokio::task::JoinSet::new(),
            dividers: HashMap::new(),
            completions: server::Completions::default(),
        }))
    }
}

struct Control {
    colors: server::Colors,
    name: String,
    client: api::Client,
    model: watch::Receiver<Arc<api::Model>>,
    lifecycle: tokio::sync::broadcast::Receiver<Arc<api::Event>>,
    // First conclusive control event per published terminal block.
    published: HashMap<String, Option<bool>>,
    state: watch::Receiver<api::Connection>,
    streams: HashMap<Id, Stream>,
    prepared: Option<(Id, api::Terminal, tokio::time::Instant)>,
    retiring: tokio::task::JoinSet<Option<i32>>,
    dividers: HashMap<Id, Divider>,
    completions: server::Completions,
}
struct Stream {
    data: api::Terminal,
    sid: String,
    desired: Size,
    claimed: bool,
    ownership: Option<(u64, tokio::sync::broadcast::Receiver<Arc<api::Event>>)>,
    focus_known: bool,
    pending_turn: bool,
    closing: bool,
    visible: bool,
}
struct Divider {
    sid: String,
    split: String,
    before: String,
    after: String,
    direction: api::Direction,
}
fn active_block(model: &api::Model, id: &Id) -> bool {
    model
        .sessions
        .iter()
        .flat_map(|s| &s.windows)
        .flat_map(|w| &w.layers)
        .any(|layer| {
            layer.state.as_deref() != Some("minimized")
                && layer.blocks.iter().any(|b| b.block_id == id.local)
        })
}

fn layer_window<'a>(
    model: &'a api::Model,
    id: &Id,
) -> Option<(&'a api::Session, &'a api::Window, &'a api::Layer)> {
    model.sessions.iter().find_map(|s| {
        s.windows.iter().find_map(|w| {
            w.layers
                .iter()
                .find(|l| l.layer_id == id.local)
                .map(|l| (s, w, l))
        })
    })
}

fn focused(model: &api::Model, sid: &str, bid: &str) -> bool {
    model
        .sessions
        .iter()
        .find(|session| session.session_id == sid)
        .is_some_and(|session| {
            session.windows.iter().any(|w| {
                session.active_window_id.as_ref() == Some(&w.window_id)
                    && w.focused_block_id.as_deref() == Some(bid)
            })
        })
}

fn direction(axis: Axis) -> api::Direction {
    match axis {
        Axis::Columns => api::Direction::Horizontal,
        Axis::Rows => api::Direction::Vertical,
    }
}

fn pane(name: &str, b: &api::Block, unread: bool) -> Layout {
    use api::ProgramState::*;
    let status = b
        .programs
        .iter()
        .map(|p| match p.state {
            Blocked | Error => Agent::Blocked,
            Working => Agent::Working,
            Idle => Agent::Idle,
            Done if unread => Agent::Done,
            Done => Agent::Idle,
            Unknown => Agent::Unknown,
        })
        .max_by_key(|a| match a {
            Agent::Blocked => 4,
            Agent::Working => 3,
            Agent::Done => 2,
            Agent::Idle => 1,
            Agent::Unknown => 0,
        })
        .unwrap_or_default();
    Layout::Leaf(Pane {
        id: Id::new(name, &b.block_id),
        title: title(&[&b.label, &b.title]),
        cwd: None,
        status,
        attention: matches!(status, Agent::Blocked | Agent::Done),
    })
}
/// Rex names unlabelled items after their ID, such as "Window 89abcdef".
fn placeholder(prefix: &str, label: &str, object: &str) -> bool {
    label.strip_prefix(prefix).is_some_and(|id| {
        id.len() == 8 && object.ends_with(id) && id.bytes().all(|b| b.is_ascii_hexdigit())
    })
}
// X10/normal mode reports use arbitrary bytes for cell coordinates.
// Convert them to Rex events before the UTF-8 text path sees them.
fn legacy_mouse(data: &[u8]) -> Option<api::Input<'static>> {
    let &[27, b'[', b'M', button, x, y] = data else {
        return None;
    };
    let (code, x, y) = (
        button.checked_sub(32)?,
        u16::from(x.checked_sub(33)?),
        u16::from(y.checked_sub(33)?),
    );
    if code & 64 != 0 {
        let (delta_x, delta_y) = [(0, -1), (0, 1), (-1, 0), (1, 0)][usize::from(code & 3)];
        return Some(api::Input::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        });
    }
    let button = match code & 3 {
        0 => Some(api::Button::Left),
        1 => Some(api::Button::Middle),
        2 => Some(api::Button::Right),
        _ => None,
    };
    let action = if code & 32 != 0 {
        api::MouseAction::Motion
    } else if button.is_none() {
        api::MouseAction::Release
    } else {
        api::MouseAction::Press
    };
    let mods = [
        "",
        "shift",
        "alt",
        "shift+alt",
        "ctrl",
        "shift+ctrl",
        "alt+ctrl",
        "shift+alt+ctrl",
    ][usize::from((code >> 2) & 7)];
    Some(api::Input::Mouse {
        action,
        button,
        x,
        y,
        mods,
    })
}

// Rex addresses a divider by two anchor blocks. Bind the UI drag to the
// actual split and its two subtrees too, so a moved anchor cannot redirect it.
fn split_key(split: &api::Split) -> String {
    fn visit(s: &api::Split, key: &mut DefaultHasher) {
        (&s.split_id, &s.direction).hash(key);
        for node in [&s.before, &s.after] {
            if let Some(child) = &node.split {
                visit(child, key);
            } else {
                node.block_id.hash(key);
            }
        }
    }
    let mut key = DefaultHasher::new();
    visit(split, &mut key);
    format!("{}:{}", key.finish(), split.split_id)
}

fn has_split(node: &api::Node, split: &str, key: &str) -> bool {
    node.split.as_ref().is_some_and(|s| {
        if s.split_id == split {
            split_key(s) == key
        } else {
            has_split(&s.before, split, key) || has_split(&s.after, split, key)
        }
    })
}

impl Control {
    fn project(&mut self, sid: &str, layer: &api::Layer, node: &api::Node) -> Option<Layout> {
        if let Some(split) = &node.split {
            let left = self.project(sid, layer, &split.before);
            let right = self.project(sid, layer, &split.after);
            return match (left, right) {
                (Some(first), Some(second)) => {
                    let id = Id::new(&self.name, split_key(split));
                    let axis = if split.direction == "horizontal" {
                        Axis::Columns
                    } else {
                        Axis::Rows
                    };
                    self.dividers.insert(
                        id.clone(),
                        Divider {
                            sid: sid.into(),
                            split: split.split_id.clone(),
                            before: first.panes().last()?.id.local.clone(),
                            after: second.panes().first()?.id.local.clone(),
                            direction: direction(axis),
                        },
                    );
                    Some(Layout::Split {
                        id,
                        axis,
                        ratio: (split.ratio * 1000.).round() as u16,
                        first: Box::new(first),
                        second: Box::new(second),
                    })
                }
                (l, r) => l.or(r),
            };
        }
        let bid = node.block_id.as_ref()?;
        layer
            .blocks
            .iter()
            .find(|b| &b.block_id == bid && b.creator_name == "com.superlogical.terminal")
            .map(|b| pane(&self.name, b, self.completions.unread(bid)))
    }
    async fn publish(&mut self, tx: &Sender<Event>) -> Result<()> {
        self.publish_checked(tx, None, None).await
    }
    async fn publish_checked(
        &mut self,
        tx: &Sender<Event>,
        created: Option<&Id>,
        restoring: Option<Id>,
    ) -> Result<()> {
        let model = self.model.borrow_and_update().clone();
        let mut sessions = vec![];
        let mut limits = HashMap::new();
        let mut closing = HashMap::new();
        self.dividers.clear();
        self.completions
            .retain(|key| model.find_block(key).is_some());
        for (i, s) in model.sessions.iter().enumerate() {
            let mut tabs = vec![];
            let mut minimized = vec![];
            for w in &s.windows {
                // A minimized layer is an action in the switcher, never a
                // live pane. Keep it separate from this window's split tree.
                for layer in w
                    .layers
                    .iter()
                    .filter(|l| l.state.as_deref() == Some("minimized"))
                {
                    limits.insert(
                        Id::new(&self.name, &s.session_id),
                        Capabilities::all() - Capabilities::CLOSE_SESSION,
                    );
                    limits.insert(
                        Id::new(&self.name, &w.window_id),
                        Capabilities::all() - Capabilities::CLOSE_TAB,
                    );
                    let Some(block) = layer
                        .blocks
                        .iter()
                        .find(|b| b.creator_name == "com.superlogical.terminal")
                    else {
                        continue;
                    };
                    let mut id = Id::new(&self.name, &layer.layer_id);
                    id.restore = true;
                    limits.insert(id.clone(), Capabilities::FOCUS);
                    let label = title(&[&block.label, &block.title, &w.label, "layer"]);
                    minimized.push(Tab {
                        id: Id::new(&self.name, format!("restore:{}", layer.layer_id)),
                        title: format!("Minimized · {label}"),
                        root: Layout::Leaf(Pane {
                            id: id.clone(),
                            title: format!("Restore {label}"),
                            cwd: None,
                            status: Agent::Idle,
                            attention: false,
                        }),
                        focused: Some(id),
                    });
                }
                for b in w.layers.iter().flat_map(|l| &l.blocks) {
                    let done = b
                        .programs
                        .iter()
                        .filter(|p| matches!(p.state, api::ProgramState::Done))
                        .map(|p| (p.id.clone(), p.updated_at.clone()))
                        .collect();
                    self.completions.observe(&b.block_id, None, None, done);
                }
                let mut roots = w
                    .layers
                    .iter()
                    .filter(|l| l.state.as_deref() != Some("minimized"))
                    .filter_map(|l| self.project(&s.session_id, l, l.layout.as_ref()?));
                let Some(mut root) = roots.next() else {
                    continue;
                };
                let extra: Vec<_> = roots.collect();
                for (index, other) in extra.into_iter().enumerate() {
                    let id = Id::new(&self.name, format!("layer:{}:{index}", w.window_id));
                    limits.insert(id.clone(), Capabilities::all() - Capabilities::DIVIDER);
                    root = Layout::Split {
                        id,
                        axis: Axis::Columns,
                        ratio: 500,
                        first: Box::new(root),
                        second: Box::new(other),
                    };
                }
                let focused = w.focused_block_id.as_ref().map(|b| Id::new(&self.name, b));
                let label = if placeholder("Window ", &w.label, &w.window_id) {
                    let panes = root.panes();
                    panes
                        .iter()
                        .find(|p| Some(&p.id) == focused.as_ref())
                        .or(panes.first())
                        .map_or(String::new(), |p| p.title.clone())
                } else {
                    w.label.clone()
                };
                tabs.push(Tab {
                    id: Id::new(&self.name, &w.window_id),
                    title: title(&[&label, "shell"]),
                    root,
                    focused,
                });
            }
            if let [tab] = tabs.as_slice()
                && s.windows.len() == 1
                && minimized.is_empty()
                && !limits.contains_key(&tab.id)
            {
                let panes = tab.root.panes();
                if panes.len() == s.blocks().count() {
                    let sid = Id::new(&self.name, &s.session_id);
                    closing.insert(tab.id.clone(), sid.clone());
                    if let [pane] = panes.as_slice() {
                        closing.insert(pane.id.clone(), sid);
                    }
                }
            }
            tabs.extend(minimized);
            sessions.push(Session {
                id: Id::new(&self.name, &s.session_id),
                title: if placeholder("Session ", &s.label, &s.session_id) {
                    format!("session {}", i + 1)
                } else {
                    title(&[&s.label, &format!("session {}", i + 1)])
                },
                tabs,
            });
        }
        let present = created.is_none_or(|id| {
            sessions.iter().any(|s| {
                (&s.id == id && s.tabs.is_empty())
                    || s.tabs
                        .iter()
                        .any(|t| t.root.panes().iter().any(|p| &p.id == id))
            })
        });
        tx.send(Event::Limits(limits)).await?;
        // session.list reports creation/manual order, never recency.
        tx.send(Event::ClosingSessions(closing)).await?;
        let mut live = model
            .sessions
            .iter()
            .zip(&sessions)
            .filter(|(_, s)| s.tabs.iter().any(|t| !t.id.local.starts_with("restore:")));
        let preferred = match (live.next(), live.next()) {
            (Some((remote, session)), None) => session
                .tabs
                .iter()
                .find(|tab| Some(&tab.id.local) == remote.active_window_id.as_ref())
                .and_then(|tab| {
                    tab.focused.as_ref().filter(|id| {
                        tab.root
                            .panes()
                            .iter()
                            .any(|p| p.id == **id && !p.id.exited)
                    })
                })
                .cloned(),
            _ => None,
        };
        tx.send(Event::Preferred(preferred)).await?;
        // Always publish this revision, even when the layer was closed
        // or lost focus during the restore. Otherwise borrow_and_update()
        // would consume the removal and leave an obsolete placeholder.
        let restore_failed = if let Some(old) = restoring {
            let target = layer_window(&model, &old).and_then(|(_, window, layer)| {
                let bid = window.focused_block_id.as_ref()?;
                let id = Id::new(&self.name, bid);
                (layer.blocks.iter().any(|b| &b.block_id == bid)
                    && sessions
                        .iter()
                        .flat_map(|s| &s.tabs)
                        .any(|tab| tab.root.panes().iter().any(|p| p.id == id)))
                .then_some(id)
            });
            if let Some(new) = target {
                tx.send(Event::Restoring(old, new)).await?;
                false
            } else {
                true
            }
        } else {
            false
        };
        for id in self.exited(&model) {
            tx.send(Event::ProgramExited(id)).await?;
        }
        tx.send(Event::Tree(sessions)).await?;
        self.publish_turns(tx).await?;
        ensure!(
            !restore_failed,
            "Layer disappeared or lost focus during restore"
        );
        ensure!(present, "Created terminal disappeared");
        Ok(())
    }
    fn exited(&mut self, model: &api::Model) -> Vec<Id> {
        use tokio::sync::broadcast::error::TryRecvError;
        // Only control has a common ordering for child_exited and block_closed.
        // A data EOF, even one with an exit code, cannot establish that order.
        loop {
            let event = match self.lifecycle.try_recv() {
                Ok(e) if e.name != "event_dropped" => e,
                Ok(_) | Err(TryRecvError::Lagged(_)) => {
                    for status in self.published.values_mut() {
                        *status = Some(false);
                    }
                    continue;
                }
                Err(_) => break,
            };
            if let Some(block) = event.payload["block_id"].as_str()
                && let Some(status) = self.published.get_mut(block)
            {
                match event.name.as_str() {
                    "block_event" if event.payload["name"] == "child_exited" => {
                        status.get_or_insert(true);
                    }
                    "block_closed" => {
                        status.get_or_insert(false);
                    }
                    _ => {}
                }
            }
        }
        let mut next = HashMap::new();
        for block in model.sessions.iter().flat_map(api::Session::blocks) {
            next.insert(
                block.block_id.clone(),
                self.published.remove(&block.block_id).flatten(),
            );
        }
        std::mem::replace(&mut self.published, next)
            .into_iter()
            .filter(|(_, status)| *status == Some(true))
            .map(|(block, _)| Id::new(&self.name, block))
            .collect()
    }
    // Control and terminal data travel over separate sockets. Drain the
    // received PTY backlog before making the frame eligible for Seen.
    async fn publish_turns(&mut self, tx: &Sender<Event>) -> Result<()> {
        let mut turns = HashMap::new();
        for (id, s) in &mut self.streams {
            s.pending_turn = false;
            if s.visible
                && self.completions.unread(&id.local)
                && let Some(token) = self.completions.token(&id.local)
            {
                if s.data.caught_up() {
                    turns.insert(id.clone(), token);
                } else {
                    s.pending_turn = true;
                }
            }
        }
        tx.send(Event::AgentTurns(turns)).await?;
        Ok(())
    }
    fn session(&self, id: &Id) -> Result<String> {
        self.model
            .borrow()
            .sessions
            .iter()
            .find(|s| {
                s.windows.iter().any(|w| w.window_id == id.local)
                    || s.blocks().any(|b| b.block_id == id.local)
            })
            .map(|s| s.session_id.clone())
            .context("Session disappeared")
    }
    async fn restore(&mut self, id: Id, tx: &Sender<Event>) -> Result<()> {
        let sid = layer_window(&self.model.borrow(), &id)
            .filter(|(_, _, layer)| layer.state.as_deref() == Some("minimized"))
            .map(|(s, _, _)| s.session_id.clone())
            .context("Layer is no longer minimized")?;
        self.client
            .call(
                "session.set_layer_state",
                serde_json::json!({
                    "session_id": sid, "layer_id": id.local, "state": "normal", "focus": true
                }),
            )
            .await?;
        let mut model = self.model.clone();
        tokio::time::timeout(
            std::time::Duration::from_secs(8),
            model.wait_for(|m| {
                layer_window(m, &id)
                    .is_none_or(|(_, _, layer)| layer.state.as_deref() != Some("minimized"))
            }),
        )
        .await
        .context("Timed out restoring layer")??;
        self.publish_checked(tx, None, Some(id)).await
    }
    async fn claim(&mut self, id: &Id, focus: bool) -> Result<()> {
        ensure!(
            active_block(&self.model.borrow(), id),
            "Block hidden or removed"
        );
        let s = self.streams.get_mut(id).context("Block not attached")?;
        ensure!(!s.data.interrupted(), "Stale pane, input not sent");
        if !s.visible {
            return Ok(());
        }
        let sid = &s.sid;
        let bid = &id.local;
        let c = &self.client;
        // The model follower may still be fetching metadata. Check the
        // control stream directly before reusing a successful claim.
        if !focus && let Some((seq, changes)) = &mut s.ownership {
            loop {
                match changes.try_recv() {
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty) => return Ok(()),
                    Ok(e)
                        if e.seq <= *seq
                            || !matches!(
                                e.name.as_str(),
                                "block_owner_changed" | "event_dropped"
                            ) => {}
                    _ => break,
                }
            }
        }
        s.ownership = None;
        let events = c.events();
        // Rex stages a requested grid until this client owns the block, or
        // applies it immediately if the claim arrived first. All three RPCs
        // target the same explicit ID. Wait for them before sending input.
        let (focused, resized, own) = tokio::join!(biased;
            async { if focus { c.focus_block(sid, bid).await } else { Ok(()) } },
            async {
                if s.claimed { return Ok(()); }
                let size = s.desired;
                c.resize(sid, bid, size.cols, size.rows, Some((size.cell_width, size.cell_height))).await
            },
            c.own_block_at(sid, bid, api::Ownership::Take)
        );
        let (owner, seq) = own?;
        s.claimed = true;
        resized?;
        if matches!(&*self.state.borrow(),api::Connection::Connected{client_id,..} if owner.as_ref() == Some(client_id))
        {
            s.ownership = Some((seq, events));
        }
        focused?;
        s.focus_known |= focus;
        Ok(())
    }
    async fn theme(&self, sid: &str, id: &Id, tx: &Sender<Event>) -> Result<()> {
        let theme = api::Theme {
            foreground: self.colors.hex(256),
            background: self.colors.hex(257),
            cursor: self.colors.hex(258),
            palette: (0..256)
                .filter_map(|i| self.colors.hex(i).map(|c| format!("{i}={c}")))
                .collect(),
            scheme: None,
        };
        if (theme.foreground.is_some()
            || theme.background.is_some()
            || theme.cursor.is_some()
            || !theme.palette.is_empty())
            && let Err(e) = self.client.set_theme(sid, &id.local, &theme).await
        {
            tx.send(Event::Error(format!("Cannot update Rex colors: {e}")))
                .await?;
        }
        Ok(())
    }

    async fn snapshot(
        data: &mut api::Terminal,
        tx: &Sender<Event>,
        id: &Id,
        desired: Size,
    ) -> Result<()> {
        loop {
            match data
                .recv()
                .await
                .context("Terminal closed before snapshot")??
            {
                api::TerminalEvent::Snapshot(snapshot) => {
                    let actual = Size {
                        cols: snapshot.columns,
                        rows: snapshot.rows,
                        ..desired
                    };
                    tx.send(Event::Terminal(id.clone(), Output::Reset(actual)))
                        .await?;
                    return server::bytes(tx, id, snapshot.vt, true).await;
                }
                api::TerminalEvent::Reconnecting | api::TerminalEvent::Resumed { .. } => continue,
                _ => anyhow::bail!("No initial Rex snapshot"),
            }
        }
    }

    async fn create(&mut self, kind: Creation, tx: &Sender<Event>) -> Result<Id> {
        let c = &self.client;
        let new_session = matches!(kind, Creation::Session);
        let (session, blocks) = match kind {
            Creation::Session => {
                // Let Rex allocate its unique label in the creating transaction.
                let created = c.create("").await?;
                (
                    created.session_id,
                    created
                        .initial_windows
                        .into_iter()
                        .flat_map(|w| w.block_ids)
                        .collect(),
                )
            }
            Creation::Tab(id, source) => {
                ensure!(id.backend == self.name, "Session disappeared");
                let source = source
                    .as_ref()
                    .filter(|p| !p.exited && p.backend == self.name)
                    .map(|p| p.local.as_str());
                (
                    id.local.clone(),
                    c.new_window_from(&id.local, "", true, source)
                        .await?
                        .block_ids,
                )
            }
            Creation::Split(id, axis) => {
                ensure!(id.backend == self.name, "Block disappeared");
                let session = self.session(&id)?;
                let split = c
                    .new_split(&session, &id.local, direction(axis), api::Side::After, true)
                    .await?;
                (session, split.block_ids)
            }
        };
        // Rex sends the RPC response and model updates independently. Only
        // acknowledge the returned identity once the UI has its exact tree.
        let (local, empty) = match blocks.as_slice() {
            [block] => (block, false),
            [] if new_session => (&session, true),
            _ => anyhow::bail!("Ambiguous created block IDs"),
        };
        let id = Id::new(&self.name, local);
        // Start just this new pane's passive handshake in parallel with the
        // model follower's view and metadata reads. No claim, resize or input
        // until the UI requests the exact returned ID. Expire an unused paint.
        self.prepared = None;
        let mut model = self.model.clone();
        let wait = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            model.wait_for(|m| {
                if empty {
                    m.sessions.iter().any(|s| &s.session_id == local)
                } else {
                    m.find_block(local).is_some()
                }
            }),
        );
        let prepare = async {
            if empty || !self.streams.values().any(|s| s.sid == session) {
                return Ok::<_, anyhow::Error>(None);
            }
            let (data, theme) = tokio::join!(
                c.terminal_attached(&session, local),
                self.theme(&session, &id, tx)
            );
            theme?;
            Ok(data.ok())
        };
        let (seen, data) = tokio::join!(async { wait.await.map(|r| r.map(drop)) }, prepare);
        seen.context("Timed out waiting for created terminal")??;
        self.publish_checked(tx, Some(&id), None).await?;
        if let Some(data) = data? {
            self.prepared = Some((
                id.clone(),
                data,
                tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            ));
        }
        Ok(id)
    }

    async fn request(
        &mut self,
        req: Request,
        tx: &Sender<Event>,
        requests: &mut server::Requests,
    ) -> Result<()> {
        use Request::*;
        let c = &self.client;
        let typed = matches!(req, Input(..));
        let reveal = matches!(req, Visibility(_, Some(_)));
        match req {
            List | Subscribe => self.publish(tx).await?,
            Reconnect | AutomaticInput(..) | DividerSpans(_) => {}
            Seen(id, token) => {
                if self
                    .streams
                    .get(&id)
                    .is_some_and(|s| s.visible && !s.data.interrupted())
                    && let Some((true, _)) = self.completions.seen(&id.local, token)
                {
                    self.publish(tx).await?;
                }
            }
            Attach(id, desired) | Visibility(id, Some(desired)) if id.restore => {
                tx.send(Event::Terminal(id.clone(), Output::Reset(desired)))
                    .await?;
                server::bytes(tx, &id, b"Press Enter to restore this layer".to_vec(), true).await?;
            }
            Focus(id) if id.restore => self.restore(id, tx).await?,
            Attach(id, desired) => {
                ensure!(
                    active_block(&self.model.borrow(), &id),
                    "Block hidden or removed"
                );
                let sid = self.session(&id)?;
                if !self.streams.values().any(|stream| stream.sid == sid) {
                    c.attach(&sid).await?;
                }
                let mut data = if let Some((_, data, _)) = self
                    .prepared
                    .take_if(|(key, data, _)| key == &id && !data.interrupted())
                {
                    data
                } else {
                    let (data, theme) = tokio::join!(biased; c.terminal_attached(&sid,&id.local),self.theme(&sid,&id,tx));
                    theme?;
                    data?
                };
                tokio::time::timeout(
                    std::time::Duration::from_secs(20),
                    Self::snapshot(&mut data, tx, &id, desired),
                )
                .await
                .context("Rex snapshot timed out")??;
                self.streams.insert(
                    id,
                    Stream {
                        data,
                        sid,
                        desired: server::grid(desired),
                        claimed: false,
                        ownership: None,
                        focus_known: false,
                        pending_turn: false,
                        closing: false,
                        visible: true,
                    },
                );
            }
            Visibility(id, None) => {
                if let Some(s) = self.streams.get_mut(&id) {
                    s.visible = false;
                    s.ownership = None;
                    if std::mem::take(&mut s.claimed) {
                        c.disown_block(&s.sid, &id.local).await?;
                    }
                }
            }
            Detach(id) => {
                if let Some(s) = self.streams.remove(&id) {
                    let sid = s.sid;
                    let removed = self.model.borrow().find_block(&id.local).is_none();
                    if removed && !s.closing {
                        // Tree removal can beat the last WebSocket frames.
                        // Finish checking for an early close off the UI path.
                        self.retiring.spawn(final_status(s.data));
                    } else {
                        drop(s.data);
                    }
                    if s.claimed && !removed {
                        c.disown_block(&sid, &id.local).await?;
                    }
                    if !self.streams.values().any(|s| s.sid == sid) {
                        c.detach(&sid).await?;
                    }
                }
            }
            Visibility(id, Some(size)) | Resize(id, size) => {
                ensure!(
                    active_block(&self.model.borrow(), &id),
                    "Block hidden or removed"
                );
                let s = self
                    .streams
                    .get_mut(&id)
                    .filter(|s| reveal || s.visible)
                    .context(if reveal {
                        "Rex block disconnected"
                    } else {
                        "Pane unavailable, resize not sent"
                    })?;
                s.visible = true;
                // An unowned Rex stream stays at the server's size.
                // claim() submits this new grid before taking control.
                let size = server::grid(size);
                if s.desired == size {
                    return Ok(());
                }
                s.desired = size;
                if s.claimed {
                    c.resize(
                        &s.sid,
                        &id.local,
                        size.cols,
                        size.rows,
                        Some((size.cell_width, size.cell_height)),
                    )
                    .await?;
                }
            }
            Focus(id) => {
                let Some(_) = self
                    .streams
                    .get(&id)
                    .filter(|s| s.visible && !s.data.interrupted())
                else {
                    return Ok(());
                };
                self.claim(&id, true).await?;
            }
            FocusReport(id, gained) => {
                if active_block(&self.model.borrow(), &id)
                    && let Some(s) = self
                        .streams
                        .get_mut(&id)
                        .filter(|s| s.visible && !s.data.interrupted())
                {
                    // Rex's initial focus follows the session's active block.
                    // Owning a grid does not change it. The first Out on a
                    // different block would be dropped as a duplicate. Once
                    // established, let Rex coalesce with session transitions.
                    if !gained
                        && !s.focus_known
                        && !focused(&self.model.borrow(), &s.sid, &id.local)
                    {
                        c.write(&s.sid, &id.local, "\x1b[O").await?;
                    } else {
                        let action = if gained {
                            api::Focus::In
                        } else {
                            api::Focus::Out
                        };
                        c.input(&s.sid, &id.local, api::Input::Focus { action })
                            .await?;
                    }
                    s.focus_known = true;
                }
            }
            Paste(id, text) => {
                self.claim(&id, false).await?;
                let stream = self
                    .streams
                    .get(&id)
                    .filter(|s| s.visible)
                    .context("Pane unavailable, paste not sent")?;
                ensure!(!stream.data.interrupted(), "Stale pane, paste not sent");
                ensure!(
                    active_block(&self.model.borrow(), &id),
                    "Block hidden, paste not sent"
                );
                requests.pasting = true;
                match self
                    .client
                    .input(&stream.sid, &id.local, api::Input::Paste { text: &text })
                    .await
                {
                    Err(e @ (api::Error::Timeout | api::Error::Disconnected)) => {
                        return Err(e.into());
                    }
                    result => {
                        requests.pasting = false;
                        if matches!(result, Err(api::Error::TooLarge)) {
                            anyhow::bail!("Paste exceeds Rex message limit · nothing pasted");
                        }
                        result?;
                    }
                }
            }
            Input(id, data) | Pointer(id, data) => {
                if typed {
                    self.claim(&id, false).await?;
                }
                let Some(stream) = self.streams.get(&id).filter(|s| s.visible) else {
                    anyhow::bail!("Pane unavailable, input not sent");
                };
                ensure!(!stream.data.interrupted(), "Stale pane, input not sent");
                ensure!(
                    active_block(&self.model.borrow(), &id),
                    "Block hidden, input not sent"
                );
                let sid = &stream.sid;
                if !typed && let Some(mouse) = legacy_mouse(&data) {
                    return Ok(self.client.input(sid, &id.local, mouse).await?);
                }
                let text = std::str::from_utf8(&data).context("Rex requires UTF-8 input")?;
                if typed {
                    requests.writing(&id, &data);
                }
                self.client.write(sid, &id.local, text).await?;
            }
            Create(..) => unreachable!("handled by serve"),
            Close {
                target,
                expected,
                closing_session,
                ..
            } => {
                use api::CloseTarget as Close;
                let (id, what) = match &target {
                    Target::Session(id) => (id, Close::Session),
                    Target::Tab(id) => (id, Close::Window(&id.local)),
                    Target::Pane(id) => (id, Close::Block(&id.local)),
                };
                ensure!(
                    id.backend == self.name && expected.iter().all(|p| p.backend == self.name),
                    "Selection changed, review and try again"
                );
                let sid = if matches!(what, Close::Session) {
                    id.local.clone()
                } else {
                    self.session(id)?
                };
                let blocks = expected.iter().map(|id| id.local.as_str()).collect();
                let result = if let Some(confirmed) = closing_session {
                    ensure!(
                        confirmed == Id::new(&self.name, &sid),
                        "Session changed, review and try again"
                    );
                    c.close_last(&sid, what, &blocks).await
                } else {
                    c.close_checked(&sid, what, &blocks).await
                };
                if !matches!(
                    result,
                    Ok(())
                        | Err(api::Error::BlocksKept
                            | api::Error::SessionShared
                            | api::Error::SessionUncertain)
                ) {
                    return Ok(result?);
                }
                for id in &expected {
                    if let Some(s) = self.streams.get_mut(id) {
                        s.closing = true;
                    }
                }
                if result.is_err() {
                    // Publish the surviving selection before the notice.
                    // An intermediate split would otherwise replace the
                    // notice with a warning about the displaced focus.
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(3),
                        self.model.wait_for(|m| {
                            expected.iter().all(|id| m.find_block(&id.local).is_none())
                        }),
                    )
                    .await;
                    self.publish(tx).await?;
                }
                result?;
            }
            RenameTab(id, label, _) | Rename(Target::Tab(id), label) => {
                c.set_window_label(&self.session(&id)?, &id.local, &label)
                    .await?
            }
            Rename(Target::Session(id), label) => c.set_label(&id.local, &label).await?,
            Rename(Target::Pane(id), label) => {
                c.set_block_label(&self.session(&id)?, &id.local, &label)
                    .await?
            }
            Divider(id, ratio) => {
                let d = self.dividers.get(&id).context("Divider disappeared")?;
                let view = c.view(&d.sid).await?;
                ensure!(
                    view.windows
                        .iter()
                        .flat_map(|w| &w.layers)
                        .filter(|l| l.state.as_deref() != Some("minimized"))
                        .filter_map(|l| l.layout.as_ref())
                        .any(|root| has_split(root, &d.split, &id.local)),
                    "Divider changed, review and try again"
                );
                c.resize_pane(
                    &d.sid,
                    &d.before,
                    &d.after,
                    d.direction,
                    f64::from(ratio) / 1000.,
                )
                .await?;
            }
        }
        Ok(())
    }
}
async fn read(streams: &mut HashMap<Id, Stream>) -> (Id, Option<api::Result<api::TerminalEvent>>) {
    futures_util::future::select_all(
        streams
            .iter_mut()
            .map(|(id, s)| Box::pin(async move { (id.clone(), s.data.recv().await) })),
    )
    .await
    .0
}
async fn final_status(mut data: api::Terminal) -> Option<i32> {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(Ok(event)) = data.recv().await {
            if let api::TerminalEvent::ChildExited(code) = event {
                return data.early_close().then_some(code);
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}
async fn warn_early_exit(tx: &Sender<Event>, code: i32) -> Result<()> {
    tx.send(Event::Error(format!(
        "Rex closed a pane early (exit {code}). Its last output may be missing."
    )))
    .await?;
    Ok(())
}
#[async_trait]
impl Live for Control {
    async fn serve(
        mut self: Box<Self>,
        rx: &inbox::Inbox,
        tx: &Sender<Event>,
        requests: &mut server::Requests,
    ) -> Result<()> {
        self.publish(tx).await?;
        loop {
            rx.discard(tx, |id| {
                self.streams.get(id).is_some_and(|s| !s.data.interrupted())
                    && active_block(&self.model.borrow(), id)
            })
            .await?;
            tokio::select! {
                r=requests.recv(rx)=>{
                    let Some(req)=r else{return Ok(())};
                    if matches!(req,Request::Reconnect){return Ok(())}
                    let input = inbox::input(&req).is_some();
                    requests.start(&req);
                    if let Request::Create(_, kind) = req {
                        requests.created(tx, self.create(kind, tx).await).await?;
                        requests.progress(tx).await?;
                        continue;
                    }
                    let reveal=matches!(req, Request::Attach(..)|Request::Visibility(_,Some(_)));
                    let result = self.request(req,tx,requests).await;
                    requests.finish(tx,result).await?;
                    if input {rx.complete(tx).await?;}
                    requests.progress(tx).await?;
                    if reveal {self.publish_turns(tx).await?;}
                }
                _=async { if let Some((_, _, expires)) = &self.prepared {
                    tokio::time::sleep_until(*expires).await;
                } }, if self.prepared.is_some() => self.prepared = None,
                _=self.colors.changed()=>{
                    self.prepared = None;
                    for (id, stream) in &self.streams {
                        self.theme(&stream.sid,id,tx).await?;
                    }
                }
                _=self.state.changed()=>anyhow::bail!("Rex connection lost"),
                Some(Ok(exit))=self.retiring.join_next(), if !self.retiring.is_empty()=>{
                    if let Some(code)=exit {
                        self.publish(tx).await?;
                        warn_early_exit(tx,code).await?;
                    }
                }
                result=self.model.changed()=>{
                    result?;
                    self.publish(tx).await?;
                }
                (id,event)=read(&mut self.streams), if !self.streams.is_empty()=>{
                    use api::TerminalEvent::*;
                    let size=self.streams[&id].desired;
                    match event.transpose(){
                        Ok(Some(Snapshot(snapshot)))=>{
                            let actual=Size{cols:snapshot.columns,rows:snapshot.rows,..size};
                            tx.send(Event::Terminal(id.clone(),super::Output::Reset(actual))).await?;
                            server::bytes(tx,&id,snapshot.vt,true).await?;
                            if !self.streams[&id].data.interrupted() {
                                requests.resume(tx,&id).await?;
                            }
                        }
                        Ok(Some(Output(data)))=>server::bytes(tx,&id,data,false).await?,
                        Ok(Some(Resize(s)))=>{
                            tx.send(Event::Size(id.clone(),Size{cols:s.columns,rows:s.rows,..size})).await?;
                        }
                        Ok(Some(Reconnecting))=>{
                            requests.freeze(tx,&id,"Rex stream reconnecting".into()).await?;
                        }
                        Ok(Some(Resumed{..}))=>{
                            // Rex accepted our exact byte offset, so every
                            // byte before the break has already been painted.
                            if !self.streams[&id].data.interrupted() {
                                requests.resume(tx,&id).await?;
                            }
                        }
                        Ok(Some(Theme(_)))=>{}
                        ended=>{
                            let s=self.streams.remove(&id).expect("active stream");
                            if let Ok(Some(ChildExited(code)))=&ended && !s.closing && s.data.early_close() {
                                // The tree change moves focus and can replace
                                // a warning in the same UI frame. Deliver the
                                // warning after that tree, without blocking IO.
                                let mut model = self.model.clone();
                                let (block, code) = (id.local.clone(), *code);
                                self.retiring.spawn(async move {
                                    let _ = tokio::time::timeout(std::time::Duration::from_secs(3),
                                        model.wait_for(|m| m.find_block(&block).is_none())).await;
                                    Some(code)
                                });
                            }
                            let reason=match ended {
                                Err(e)=>format!("Rex stream stopped · {e} · reconnect to retry"),
                                Ok(Some(ChildExited(code)))=>format!("Program exited ({code})"),
                                _=>"Rex stream closed".into(),
                            };
                            requests.freeze(tx,&id,reason).await?;
                        }
                    }
                    if self.streams.get(&id).is_some_and(|s|s.pending_turn && s.data.caught_up()) {
                        self.publish_turns(tx).await?;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::placeholder;

    #[test]
    fn only_generated_labels_are_placeholders() {
        let id = "window:01a2a0bd-92ef-7b8c-b9b5-b3f389abcdef";
        assert!(placeholder("Window ", "Window 89abcdef", id));
        assert!(!placeholder("Session ", "Session cafebabe", id));
        for label in [
            "Window deadbeef",
            "Window 1",
            "Window 89abcdefg",
            "Window notahexa",
            "build",
            "",
        ] {
            assert!(!placeholder("Window ", label, id), "{label}");
        }
    }
}
