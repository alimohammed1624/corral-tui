//! Project the desktop document without writing the projection back.
use super::{
    server::{self, Driver, Live, title},
    *,
};
use alacritty_terminal::vte;
use anyhow::{Context, Result, ensure};
use corral_herdr as hc;
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
    time::Duration,
};
use tokio::time::{Instant, sleep_until};

pub struct Herdr {
    pub name: String,
    pub address: Address,
}

#[async_trait]
impl Backend for Herdr {
    fn host(&self) -> Host {
        Host {
            id: self.name.clone(),
            title: crate::config::Kind::Herdr.title(&self.name),
            capabilities: Capabilities::all(),
        }
    }
    fn divider_mode(&self) -> DividerMode {
        DividerMode::Pixels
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

async fn open(
    address: Address,
) -> Result<(
    hc::Client,
    hc::Model,
    hc::Events,
    Option<corral_rex::Transport>,
)> {
    let mut tunnel = None;
    let mut remote = None;
    let endpoint = match address {
        Address::Local => hc::Endpoint::local()?,
        Address::Socket(p) => hc::Endpoint::Unix(p),
        Address::Ssh { host, socket } => {
            let socket = socket.context("Missing remote socket")?;
            let forward = corral_rex::Transport::ssh(&host, &socket)?;
            let path = forward.local_path().await?.to_owned();
            tunnel = Some(forward);
            remote = Some(socket);
            hc::Endpoint::Unix(path)
        }
    };
    let (client, model, changes) = tokio::time::timeout(Duration::from_secs(12), async {
        let client = endpoint.connect().await?;
        let (model, changes) = client.model().await?;
        Ok::<_, hc::Error>((client, model, changes))
    })
    .await
    .context("Core stopped responding")?
    .map_err(|e| match (&remote, &endpoint) {
        (Some(socket), _) => server::connect_error(e.into(), socket.as_ref()),
        (_, hc::Endpoint::Unix(path)) => server::connect_error(e.into(), path),
        _ => e.into(),
    })?;
    Ok((client, model, changes, tunnel))
}

#[async_trait]
impl Driver for Herdr {
    async fn connect(&self, colors: server::Colors) -> Result<Box<dyn Live>> {
        let (client, model, changes, tunnel) =
            super::remote::connect(&self.address, crate::config::Kind::Herdr, open).await?;
        Ok(Box::new(Core {
            colors,
            name: self.name.clone(),
            client,
            model,
            changes,
            streams: HashMap::new(),
            desired: HashMap::new(),
            spans: HashMap::new(),
            launched: HashMap::new(),
            fresh: None,
            focus: HashMap::new(),
            hidden: HashSet::new(),
            document: None,
            history: hc::CloseHistory::default(),
            closing: HashSet::new(),
            cleanup: FuturesUnordered::new(),
            exits: tokio::task::JoinSet::new(),
            exit_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            failures: HashMap::new(),
            ended: HashSet::new(),
            projection: Projection::default(),
            completions: server::Completions::default(),
            _tunnel: tunnel,
        }))
    }
}

type Cleanup = tokio::task::JoinHandle<(HashSet<String>, hc::Result<u64>)>;

type ExitCheck = (String, hc::Result<Option<(u64, Option<i32>)>>);

struct Core {
    colors: server::Colors,
    name: String,
    client: hc::Client,
    model: hc::Model,
    changes: hc::Events,
    streams: HashMap<Id, Stream>,
    // A kept terminal can lose its stream before the restart event arrives.
    desired: HashMap<Id, Size>,
    spans: HashMap<Id, u32>,
    launched: HashMap<Id, String>,
    fresh: Option<Id>,
    focus: HashMap<String, Id>,
    hidden: HashSet<Id>,
    document: Option<Arc<hc::Document>>,
    history: hc::CloseHistory,
    closing: HashSet<String>,
    cleanup: FuturesUnordered<Cleanup>,
    exits: tokio::task::JoinSet<ExitCheck>,
    exit_slots: Arc<tokio::sync::Semaphore>,
    failures: HashMap<String, i32>,
    ended: HashSet<Id>,
    projection: Projection,
    completions: server::Completions,
    _tunnel: Option<corral_rex::Transport>,
}
fn display(colors: &server::Colors) -> hc::Display {
    hc::Display {
        fg: colors.hex(256),
        bg: colors.hex(257),
        cursor: colors.hex(258),
        cell: None,
    }
}
struct Stream {
    io: hc::Attachment,
    paste_open: bool,
    legacy: Option<LegacyGrid>,
    pending_turn: bool,
}

// Older cores answer DECRQM for 2048 but delegate the corresponding
// notifications to the viewer. Programs enabling it may ignore SIGWINCH.
// Track the mode in the PTY byte stream, including fragmented first paints.
#[derive(Default)]
struct InBand {
    enabled: bool,
    reported: Option<Size>,
}
impl vte::Perform for InBand {
    fn csi_dispatch(&mut self, params: &vte::Params, intermediate: &[u8], ignore: bool, c: char) {
        if !ignore
            && intermediate == b"?"
            && matches!(c, 'h' | 'l')
            && params.iter().any(|p| p == [2048])
        {
            self.enabled = c == 'h';
            self.reported = None;
        }
    }
    fn esc_dispatch(&mut self, intermediate: &[u8], ignore: bool, c: u8) {
        if !ignore && intermediate.is_empty() && c == b'c' {
            *self = Self::default();
        }
    }
}

struct LegacyGrid {
    parser: vte::Parser,
    mode: InBand,
    actual: Size,
    local: bool,
    pending: VecDeque<(u16, u16)>,
}
impl LegacyGrid {
    fn new(actual: Size, local: bool) -> Self {
        Self {
            parser: vte::Parser::new(),
            mode: InBand::default(),
            actual,
            local,
            pending: VecDeque::new(),
        }
    }
    fn submitted(&mut self, size: Size) {
        self.local = true;
        let last = self
            .pending
            .back()
            .copied()
            .unwrap_or((self.actual.cols, self.actual.rows));
        if (size.cols, size.rows) != last {
            // A stalled subscription must not cause unbounded drag history.
            if self.pending.len() >= 128 {
                self.pending.pop_front();
            }
            self.pending.push_back((size.cols, size.rows));
        }
        self.actual.cell_width = size.cell_width;
        self.actual.cell_height = size.cell_height;
    }
    fn confirmed(&mut self, cols: u16, rows: u16) {
        // A foreign grid means another viewer took control. Do not steal it
        // back on a local window resize. Allow echoes from a rapid drag to
        // arrive after later requests, or to be coalesced by the server.
        if let Some(i) = self.pending.iter().position(|&g| g == (cols, rows)) {
            self.pending.drain(..=i);
            self.local = true;
        } else if (cols, rows) != (self.actual.cols, self.actual.rows) {
            self.local = false;
            self.pending.clear();
            self.mode.reported = None;
        }
        self.actual.cols = cols;
        self.actual.rows = rows;
    }
    fn report(&mut self) -> Option<String> {
        let size = self.actual;
        if !self.local
            || !self.pending.is_empty()
            || !self.mode.enabled
            || self.mode.reported == Some(size)
        {
            return None;
        }
        self.mode.reported = Some(size);
        let Size {
            cols,
            rows,
            cell_width,
            cell_height,
        } = size;
        let h = u32::from(rows) * u32::from(cell_height);
        let w = u32::from(cols) * u32::from(cell_width);
        Some(format!("\x1b[48;{rows};{cols};{h};{w}t"))
    }
}
impl Stream {
    async fn report(&mut self) -> Result<()> {
        if self.io.automatic_supported()
            && let Some(reply) = self.legacy.as_mut().and_then(LegacyGrid::report)
        {
            self.io.automatic_input(reply.as_bytes()).await?;
        }
        Ok(())
    }
    async fn claim(&mut self, size: Size) -> Result<()> {
        let size = server::grid(size);
        self.io.resize(size.cols, size.rows).await?;
        if let Some(grid) = self.legacy.as_mut() {
            grid.submitted(size);
            self.report().await?;
        }
        Ok(())
    }
}

struct Divider {
    parent: String,
    left: Vec<String>,
    right: Vec<String>,
    pixels: f64,
}

#[derive(Default)]
struct Projection {
    // Pane identity includes its layout binding, so replacing a terminal
    // always detaches the old stream, even if the desktop reused the block.
    panes: HashMap<Id, (String, Option<String>, String)>,
    dividers: HashMap<Id, Divider>,
    limits: HashMap<Id, Capabilities>,
}
// Core increments turn only when the root agent leaves working. Returning
// to a shell can clear status before our next frame, but the turn survives.
// A named agent alone never creates a shared turn, even at turn zero.
fn shared_turn(t: &hc::Terminal) -> Option<u64> {
    (t.status.is_some() || t.turn > 0).then_some(t.turn)
}

fn pane(id: Id, label: &str, t: &hc::Terminal, unread: bool) -> Pane {
    use hc::AgentState::*;
    let status = match t.agent() {
        Some(Working) => Agent::Working,
        Some(NeedsAttention) => Agent::Blocked,
        Some(_) if unread => Agent::Done,
        Some(Done) if t.status.is_some() => Agent::Done,
        Some(UnknownSeen) if t.status.as_ref().is_some_and(|s| s.state == "done") => Agent::Done,
        Some(Idle | Done | UnknownSeen) => Agent::Idle,
        None => Agent::Unknown,
    };
    let fg = t.foreground.as_ref();
    Pane {
        id,
        title: title(&[
            label,
            t.name.as_deref().unwrap_or_default(),
            &t.title,
            fg.map_or("", |f| &f.name),
        ]),
        cwd: fg
            .and_then(|f| f.cwd.clone())
            .or_else(|| Some(t.cwd.clone()).filter(|s| !s.is_empty())),
        status,
        attention: matches!(status, Agent::Blocked | Agent::Done),
    }
}

fn pane_id(core: &Core, node: &hc::Node, addr: &str) -> Id {
    let local = format!("{}:{}{}", node.id.len(), node.id, addr);
    core.terminal_id(local, addr)
}

fn split_id(name: &str, binding: u64, right: &str) -> Id {
    Id::new(name, format!("split:{binding}:{right}"))
}

type Child = (String, f64, Layout);
impl Projection {
    // Balanced grouping avoids a deep right spine on very wide desktop rows.
    fn group(
        &mut self,
        name: &str,
        parent: &hc::Node,
        binding: u64,
        mut children: Vec<Child>,
    ) -> Option<Layout> {
        if children.len() <= 1 {
            return children.pop().map(|(_, _, l)| l);
        }
        let rest = children.split_off(children.len() / 2);
        let sum = |v: &[Child]| v.iter().map(|(_, w, _)| *w).sum::<f64>();
        let ratio = (1000. * sum(&children) / (sum(&children) + sum(&rest))).round() as u16;
        let id = split_id(name, binding, &rest[0].0);
        let ids = |v: &[Child]| v.iter().map(|(id, _, _)| id.clone()).collect();
        if matches!(parent.kind, hc::Kind::Stack { .. }) {
            self.limits
                .insert(id.clone(), Capabilities::all() - Capabilities::DIVIDER);
        } else {
            self.dividers.insert(
                id.clone(),
                Divider {
                    parent: parent.id.clone(),
                    left: ids(&children),
                    right: ids(&rest),
                    pixels: sum(&children) + sum(&rest),
                },
            );
        }
        let axis = if matches!(parent.kind, hc::Kind::Column { .. }) {
            Axis::Rows
        } else {
            Axis::Columns
        };
        Some(Layout::Split {
            id,
            axis,
            ratio,
            first: Box::new(self.group(name, parent, binding, children)?),
            second: Box::new(self.group(name, parent, binding, rest)?),
        })
    }
    fn node(&mut self, core: &Core, tab: &str, node: &hc::Node) -> Option<Layout> {
        if let Some(addr) = node.terminal() {
            let id = pane_id(core, node, addr);
            self.panes
                .insert(id.clone(), (addr.into(), Some(node.id.clone()), tab.into()));
            let label = node.title.as_deref().unwrap_or_default();
            if let Some(t) = core
                .model
                .terminals
                .get(addr)
                .filter(|t| t.incarnation().is_some())
            {
                return Some(Layout::Leaf(pane(
                    id,
                    label,
                    t,
                    core.completions.unread(addr),
                )));
            }
            use Capabilities as C;
            self.limits
                .insert(id.clone(), C::all() - (C::INPUT | C::RESIZE | C::FOCUS));
            return Some(Layout::Leaf(Pane {
                id,
                title: format!("{} (exited)", title(&[label, addr])),
                cwd: None,
                status: Agent::Unknown,
                attention: false,
            }));
        }
        let projected: Vec<_> = node
            .children()
            .iter()
            .filter_map(|n| self.node(core, tab, n).map(|l| (n, l)))
            .collect();
        let row = !matches!(node.kind, hc::Kind::Column { .. });
        if projected.len() < 2 {
            return projected.into_iter().next().map(|(_, l)| l);
        }
        // A drag may be debounced across a desktop edit. Include identity
        // and topology in the ID, ignoring presentation and size changes.
        // Compute this once for all dividers in a wide row.
        let mut binding = DefaultHasher::new();
        tab.hash(&mut binding);
        node.visit(&mut |n| {
            (
                &n.id,
                std::mem::discriminant(&n.kind),
                n.children().len(),
                n.terminal(),
            )
                .hash(&mut binding);
        });
        let binding = binding.finish();
        // Resize and attach replies can straddle several frames. Adding
        // sibling sizes from those requests would make a fixed divider
        // move when only one resize has completed. Use the measured outer
        // span of this split, including borders, from a single UI frame.
        let id = split_id(&core.name, binding, &projected[projected.len() / 2].0.id);
        let available = core
            .spans
            .get(&id)
            .copied()
            .map(f64::from)
            .unwrap_or(if row { 960. } else { 576. });
        let spans = hc::spans(
            &projected.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            available,
        );
        let mut children: Vec<_> = projected
            .into_iter()
            .zip(spans)
            .map(|((n, l), px)| (n.id.clone(), px.max(1.), l))
            .collect();
        // Show stack siblings side by side so all are reachable, active first.
        if let hc::Kind::Stack {
            active: Some(active),
            ..
        } = &node.kind
        {
            children.sort_by_key(|(id, _, _)| id != active);
        }
        self.group(&core.name, node, binding, children)
    }
}

impl Core {
    fn terminal_id(&self, local: String, addr: &str) -> Id {
        let mut id = Id::new(&self.name, local);
        id.incarnation = self.model.terminals.get(addr).and_then(|t| t.incarnation());
        id.exited = id.incarnation.is_none();
        id
    }

    async fn verify_live(&self, id: &Id) -> Result<hc::Terminal> {
        let (addr, _, _) = self.binding(id)?;
        let current = self.client.get(addr).await?;
        ensure!(
            !id.exited && current.address == *addr && current.incarnation() == id.incarnation,
            "Terminal replaced, request not sent"
        );
        Ok(current)
    }

    async fn verify_stream(&self, id: &Id) -> Result<()> {
        let stream = self.streams.get(id).context("Pane disconnected")?;
        // Non-kept children cannot restart. Input and focus are addressed
        // to the verified attachment channel, never by reusable address.
        // Check a kept child's identity before opening a paste. Subsequent
        // chunks use the same attachment, which dies with that child even
        // on restart. A separate RPC between chunks can time out zsh's ZLE.
        if stream.io.terminal.keep && !stream.paste_open {
            self.verify_live(id).await?;
        }
        ensure!(!stream.io.is_closed(), "Terminal closed, request not sent");
        Ok(())
    }

    // Lifecycle notifications and terminal data use separate wire channels.
    // On loss core ends the old attachment, even for kept shells. Drain it
    // before publishing its replacement so the UI can freeze the final frame.
    async fn drain_ended(&mut self, tx: &Sender<Event>) -> Result<()> {
        let ended: Vec<_> = self
            .streams
            .iter()
            .filter(|(id, s)| {
                self.model
                    .terminals
                    .get(&s.io.terminal.address)
                    .and_then(|t| t.incarnation())
                    != id.incarnation
            })
            .map(|(id, _)| id.clone())
            .collect();
        // A missing CLOSE on one ended channel must not stall the others.
        // This deadline never applies to a quiet live terminal.
        let deadline = Instant::now() + Duration::from_secs(1);
        for id in ended {
            let mut s = self.streams.remove(&id).expect("attached stream");
            loop {
                let Ok(frame) = tokio::time::timeout_at(deadline, s.io.recv()).await else {
                    break;
                };
                match frame? {
                    hc::Output::Closed(exit) => {
                        if let Some(exit) = exit {
                            self.record_exit(&id, &s.io.terminal.address, &exit);
                        }
                        break;
                    }
                    hc::Output::Data(data) => server::bytes(tx, &id, data, false).await?,
                    hc::Output::Resize(size) | hc::Output::SizeControl { size, .. } => {
                        let actual = Size {
                            cols: size.cols,
                            rows: size.rows,
                            ..self.desired[&id]
                        };
                        tx.send(Event::Size(id.clone(), actual)).await?;
                    }
                }
            }
            tx.send(Event::Stale(id, Some("Terminal exited".into())))
                .await?;
        }
        Ok(())
    }

    fn observe_agents(&mut self) {
        self.completions
            .retain(|key| self.model.terminals.contains_key(key));
        for t in self.model.terminals.values() {
            let done = t
                .records
                .iter()
                .filter(|(_, r)| r.state == "done")
                .map(|(id, r)| (id.clone(), Some(r.app.clone())))
                .collect();
            self.completions
                .observe(&t.address, t.incarnation(), shared_turn(t), done);
        }
    }

    fn preferred(&self, sessions: &[Session]) -> Option<Id> {
        if self.model.layout_error.is_some() {
            return None;
        }
        let doc = &self.model.document.as_ref()?.value;
        let active = doc["active"].as_str()?;
        let space = doc["spaces"]
            .as_array()?
            .iter()
            .find(|s| s["id"] == active)?;
        // Like herdr-app, fall back in layout order when a selection is
        // absent or stale. The projection omits desktop-only tabs.
        let session = sessions.iter().find(|s| s.id.local == active)?;
        let tab = session
            .tabs
            .iter()
            .find(|t| space["active"] == t.id.local)
            .or_else(|| session.tabs.first())?;
        let block = space["tabs"]
            .as_array()?
            .iter()
            .find(|t| t["id"] == tab.id.local)?["focused"]
            .as_str();
        let mut live = tab.root.panes().into_iter().filter(|p| !p.id.exited);
        let first = live.next()?;
        let selected = block.and_then(|focused| {
            std::iter::once(first).chain(live).find(|p| {
                self.projection
                    .panes
                    .get(&p.id)
                    .is_some_and(|(_, node, _)| node.as_deref() == Some(focused))
            })
        });
        Some(selected.unwrap_or(first).id.clone())
    }

    fn record_exit(&mut self, id: &Id, address: &str, exit: &hc::Exit) -> bool {
        // CLOSE belongs to this precise attachment, even through a model
        // resync or a kept shell restarting at the same terminal address.
        if exit.reason == "exited" && exit.signal.is_none() && exit.exit_code.is_some() {
            self.ended.insert(id.clone());
        }
        if !matches!(exit.reason.as_str(), "exited" | "killed" | "finished") {
            return false;
        }
        if let Some(code) = exit.exit_code.filter(|c| *c != 0) {
            self.failures.insert(address.into(), code);
        }
        true
    }

    // Check a newly missing binding once, including at startup and for
    // hidden tabs. Keep the lookups on this connection and out of the
    // actor's input path. Dropping the actor cancels outstanding checks.
    fn reconcile_exits(&mut self, next: &Projection) {
        if self.model.layout_error.is_some() {
            return;
        }
        for (id, (address, block, tab)) in &next.panes {
            let Some(block) = block else { continue };
            if !id.exited
                || self.projection.panes.contains_key(id)
                || self.model.terminals.get(address).is_some_and(|t| {
                    t.state == "live" || !matches!(t.reason.as_deref(), Some("exited" | "killed"))
                })
            {
                // A kept shell awaiting restart has no PID but is live.
                // A shutdown or host loss is inconclusive even if the
                // record is subsequently forgotten.
                continue;
            }
            let child = self
                .projection
                .panes
                .iter()
                .find(|(key, (_, _, old_tab))| key.local == id.local && old_tab == tab)
                .and_then(|(key, _)| key.incarnation);
            let ended = hc::EndedPane {
                tab: tab.clone(),
                pane: block.clone(),
                address: address.clone(),
                child,
                exit_code: self.failures.get(address).copied(),
            };
            let client = self.client.clone();
            let slots = self.exit_slots.clone();
            let addr = address.clone();
            self.exits.spawn(async move {
                let _permit = slots.acquire().await.expect("exit semaphore never closed");
                (addr, client.prune_ended(ended).await)
            });
        }
    }

    async fn publish(&mut self, tx: &Sender<Event>) -> Result<()> {
        self.drain_ended(tx).await?;
        self.observe_agents();
        let mut projection = Projection::default();
        let id = |s: &str| Id::new(&self.name, s);
        let mut sessions = vec![];
        let mut desktop = HashMap::new();
        let mut closing_sessions = HashMap::new();
        for s in &self.model.layout.spaces {
            let mut tabs = vec![];
            let mut protected = false;
            for t in &s.tabs {
                let mut opaque = false;
                let mut count = 0;
                t.root.visit(&mut |n| {
                    opaque |= n.opaque();
                    if n.is_block() && n.terminal().is_none() {
                        count += 1;
                    }
                });
                protected |= opaque;
                if count > 0 {
                    desktop.insert(id(&t.id), count);
                    *desktop.entry(id(&s.id)).or_default() += count;
                }
                if let Some(root) = projection.node(self, &t.id, &t.root) {
                    if !opaque
                        && s.tabs.len() == 1
                        && self.model.document.as_ref().is_some_and(|doc| {
                            self.model.layout.closing_space(&doc.value, &t.id).is_some()
                        })
                    {
                        closing_sessions.insert(id(&t.id), id(&s.id));
                        if count == 0
                            && let Layout::Leaf(pane) = &root
                        {
                            closing_sessions.insert(pane.id.clone(), id(&s.id));
                        }
                    }
                    if opaque {
                        for p in root.panes() {
                            projection
                                .limits
                                .entry(p.id.clone())
                                .or_insert(Capabilities::all())
                                .remove(Capabilities::CLOSE_TAB);
                        }
                    }
                    tabs.push(Tab {
                        id: id(&t.id),
                        title: title(&[&t.name, "terminal"]),
                        root,
                        focused: self.focus.get(&t.id).cloned(),
                    });
                }
            }
            if protected {
                for key in std::iter::once(id(&s.id)).chain(
                    tabs.iter()
                        .flat_map(|t| t.root.panes())
                        .map(|p| p.id.clone()),
                ) {
                    projection
                        .limits
                        .entry(key)
                        .or_insert(Capabilities::all())
                        .remove(Capabilities::CLOSE_SESSION);
                }
            }
            sessions.push(Session {
                id: id(&s.id),
                title: title(&[&s.name, &s.folder, "space"]),
                tabs,
            });
        }
        let mut tabs = vec![];
        let protected = self
            .model
            .document
            .as_ref()
            .map(|doc| self.model.layout.opaque_terminals(&doc.value))
            .unwrap_or_default();
        for addr in &self.model.unplaced {
            if self.closing.contains(addr) {
                continue;
            }
            if let Some(t) = self
                .model
                .terminals
                .get(addr)
                .filter(|t| t.incarnation().is_some())
            {
                let key = self.terminal_id(format!("unplaced:{addr}"), addr);
                projection
                    .panes
                    .insert(key.clone(), (addr.clone(), None, String::new()));
                use Capabilities as C;
                projection.limits.insert(
                    key.clone(),
                    C::INPUT
                        | C::RESIZE
                        | C::FOCUS
                        | if protected.contains(addr) {
                            C::empty()
                        } else {
                            C::CLOSE_PANE
                        }
                        | C::CREATE_SESSION
                        | C::RECONNECT,
                );
                tabs.push(Tab {
                    id: key.clone(),
                    title: addr.clone(),
                    root: Layout::Leaf(pane(key, "", t, self.completions.unread(&t.address))),
                    focused: None,
                });
            }
        }
        if !tabs.is_empty() {
            sessions.push(Session {
                id: id("unplaced:"),
                title: "Unplaced".into(),
                tabs,
            })
        }
        self.launched
            .retain(|id, _| projection.panes.contains_key(id));
        self.desired
            .retain(|key, _| projection.panes.contains_key(key));
        self.streams
            .retain(|key, _| projection.panes.contains_key(key));
        tx.send(Event::Limits(std::mem::take(&mut projection.limits)))
            .await?;
        self.reconcile_exits(&projection);
        self.spans
            .retain(|id, _| projection.dividers.contains_key(id));
        self.ended.retain(|id| {
            self.projection.panes.contains_key(id) && !projection.panes.contains_key(id)
        });
        self.projection = projection;
        self.hidden.retain(|key| self.desired.contains_key(key));
        tx.send(Event::TreeProblem(self.model.layout_error.clone()))
            .await?;
        tx.send(Event::Preferred(self.preferred(&sessions))).await?;
        tx.send(Event::DesktopContent(desktop)).await?;
        tx.send(Event::ClosingSessions(closing_sessions)).await?;
        if let Some(doc) = &self.model.document {
            self.history.observe(doc, &self.model.layout)?;
            self.document = Some(doc.clone());
            tx.send(Event::TreeVersion(doc.version)).await?;
        }
        for id in self.ended.drain() {
            tx.send(Event::ProgramExited(id)).await?;
        }
        tx.send(Event::Tree(sessions)).await?;
        // Report after the focus transition, including when another
        // desktop or Corral won the CAS and removed this pane first.
        for (address, code) in std::mem::take(&mut self.failures) {
            if self
                .projection
                .panes
                .values()
                .any(|(addr, _, _)| addr == &address)
            {
                if !self
                    .model
                    .terminals
                    .get(&address)
                    .is_some_and(|t| t.incarnation().is_some())
                {
                    self.failures.insert(address, code);
                }
            } else {
                tx.send(Event::Error(format!("Pane {address} closed · exit {code}")))
                    .await?;
            }
        }
        self.publish_turns(tx).await
    }

    // Core multiplexes metadata and PTY output. Delay the turn marker
    // until already queued bytes for that pane have reached the UI.
    async fn publish_turns(&mut self, tx: &Sender<Event>) -> Result<()> {
        let mut turns = HashMap::new();
        for (id, stream) in &mut self.streams {
            stream.pending_turn = false;
            if self.hidden.contains(id) {
                continue;
            }
            if let Some(t) = self.model.terminals.get(&stream.io.terminal.address)
                && t.incarnation() == id.incarnation
                && let Some(token) = self.completions.token(&t.address)
            {
                if stream.io.caught_up() {
                    turns.insert(id.clone(), token);
                } else {
                    stream.pending_turn = true;
                }
            }
        }
        tx.send(Event::AgentTurns(turns)).await?;
        Ok(())
    }

    async fn seen(&mut self, id: &Id, token: u64, tx: &Sender<Event>) -> Result<()> {
        let Some(stream) = self.streams.get(id) else {
            return Ok(());
        };
        if self.hidden.contains(id) || id.exited || stream.io.is_closed() {
            return Ok(());
        }
        // Labels are last-writer-wins. Recheck the process, current turn and
        // latest shared watermark before patching only our label.
        let addr = &stream.io.terminal.address;
        let Some((changed, shared)) = self.completions.seen(addr, token) else {
            return Ok(());
        };
        let Some(turn) = shared else {
            if changed {
                self.publish(tx).await?;
            }
            return Ok(());
        };
        let t = self.client.get(addr).await?;
        if !stream.io.is_closed()
            && t.address == *addr
            && t.incarnation() == id.incarnation
            && shared_turn(&t) == Some(turn)
            && t.labels
                .get("herdr.seen")
                .and_then(|s| s.parse::<u64>().ok())
                .is_none_or(|n| n < turn)
        {
            self.client
                .labels(
                    addr,
                    &hc::Labels::from([("herdr.seen".into(), turn.to_string())]),
                )
                .await?;
        }
        if changed {
            self.publish(tx).await?;
        }
        Ok(())
    }
    async fn attach(&mut self, id: Id, size: Size, tx: &Sender<Event>) -> Result<()> {
        let (addr, _, _) = self.projection.panes.get(&id).context("Pane disappeared")?;
        self.desired.insert(id.clone(), size);
        ensure!(!self.hidden.contains(&id), "Pane hidden");
        if id.exited {
            tx.send(Event::Terminal(id.clone(), Output::Reset(size)))
                .await?;
            tx.send(Event::Terminal(
                id,
                Output::Replay(b"Terminal exited".to_vec()),
            ))
            .await?;
            return Ok(());
        }
        // The post-CAS reload already verified the new process. Recheck
        // the exact identity in the attach reply before publishing anything.
        let fresh = self.fresh.as_ref() == Some(&id);
        let record = if fresh {
            self.fresh = None;
            self.model
                .terminals
                .get(addr)
                .context("Created terminal disappeared")?
                .clone()
        } else {
            Arc::new(self.verify_live(&id).await?)
        };
        let size = server::grid(size);
        let mut params = hc::Attach::new(addr, size.cols, size.rows);
        params.history = 5000;
        params.resumed = true;
        params.display = display(&self.colors);
        params.display.cell = Some([size.cell_width.into(), size.cell_height.into()]);
        let started = Instant::now();
        let attachment = self.client.attach(&params).await?;
        let slow_initial_read = fresh && started.elapsed() >= Duration::from_millis(100);
        ensure!(
            attachment.terminal.address == *addr
                && attachment.terminal.incarnation() == id.incarnation,
            "Terminal replaced during attach"
        );
        let actual = Size {
            cols: attachment.terminal.cols,
            rows: attachment.terminal.rows,
            ..size
        };
        tx.send(Event::Terminal(id.clone(), Output::Reset(actual)))
            .await?;
        // With no leader flag, matching the requested grid is not proof of
        // ownership. An equal-sized second viewer must remain passive too.
        let changed = (record.cols, record.rows) != (actual.cols, actual.rows);
        let legacy = (!attachment.size_control())
            .then(|| LegacyGrid::new(actual, changed && actual == size));
        let mut stream = Stream {
            io: attachment,
            paste_open: false,
            pending_turn: false,
            legacy,
        };
        tokio::time::timeout(Duration::from_secs(20), async {
            // Legacy wrap recovery has a 100ms deadline. A second read
            // cannot normally fit over a slower link. For a new shell,
            // consume its original paint directly in that case.
            let mut batch = if slow_initial_read {
                vec![]
            } else {
                stream.io.initial_batch().await?
            }
            .into_iter();
            loop {
                let item = match batch.next() {
                    Some(item) => item,
                    None => match stream.io.recv_paint().await? {
                        Some(item) => item,
                        None => break,
                    },
                };
                match item {
                    hc::Output::Closed(_) => anyhow::bail!("Terminal exited during attach"),
                    hc::Output::Data(data) => {
                        if let Some(grid) = stream.legacy.as_mut() {
                            grid.parser.advance(&mut grid.mode, &data);
                            stream.report().await?;
                        }
                        server::bytes(tx, &id, data, true).await?;
                    }
                    hc::Output::Resize(grid) | hc::Output::SizeControl { size: grid, .. } => {
                        tx.send(Event::Size(
                            id.clone(),
                            Size {
                                cols: grid.cols,
                                rows: grid.rows,
                                ..size
                            },
                        ))
                        .await?;
                    }
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("Core paint timed out")??;
        self.streams.insert(id, stream);
        Ok(())
    }
    fn binding(&self, key: &Id) -> Result<&(String, Option<String>, String)> {
        self.projection.panes.get(key).context("Pane disappeared")
    }
    // Check against the document last sent to the UI. The server
    // may already have rebound the same block by the time a request arrives.
    async fn editor(&self, target: hc::Target<'_>) -> Result<hc::Editor> {
        let mut edit = self.client.edit().await?;
        if let hc::Target::Pane(block) = target {
            for (id, (addr, key, _)) in &self.projection.panes {
                if key.as_deref() == Some(block) {
                    edit.expect_terminal(addr, id.incarnation);
                }
            }
        }
        edit.verify(
            self.document.as_deref().context("Layout unavailable")?,
            target,
        )?;
        Ok(edit)
    }
    async fn close(
        &self,
        target: Target,
        expected: &HashSet<Id>,
        version: Option<u64>,
    ) -> Result<hc::Removal> {
        const REVIEW: &str = "Selection changed, review and try again";
        let (Target::Session(id) | Target::Tab(id) | Target::Pane(id)) = &target;
        ensure!(id.backend == self.name, REVIEW);
        let version = version.context(REVIEW)?;
        let shown = self.document.as_deref().context(REVIEW)?;
        ensure!(version <= shown.version, REVIEW);
        let verify = |edit: &hc::Editor, target| -> Result<()> {
            ensure!(self.history.unchanged(target, version), REVIEW);
            edit.verify(shown, target).context(REVIEW)
        };
        let mut edit = self.client.edit().await?;
        for pane in expected {
            let (addr, _, _) = self.binding(pane).context(REVIEW)?;
            edit.expect_terminal(addr, pane.incarnation);
        }
        let layout = hc::Layout::project(&edit.base().value)?;
        let mut actual = HashSet::new();
        match &target {
            Target::Session(_) | Target::Tab(_) => {
                let group = match &target {
                    Target::Session(id) => hc::Target::Space(&id.local),
                    Target::Tab(id) => hc::Target::Tab(&id.local),
                    _ => unreachable!(),
                };
                verify(&edit, group)?;
                for space in &layout.spaces {
                    for tab in &space.tabs {
                        if group == hc::Target::Space(&space.id)
                            || group == hc::Target::Tab(&tab.id)
                        {
                            tab.root.visit(&mut |n| {
                                if let Some(addr) = n.terminal() {
                                    actual.insert(pane_id(self, n, addr));
                                }
                            });
                        }
                    }
                }
            }
            Target::Pane(id) => {
                let (_, block, _) = self.binding(id).context(REVIEW)?;
                if let Some(block) = block {
                    verify(&edit, hc::Target::Pane(block))?;
                    layout.visit(|n| {
                        if &n.id == block
                            && let Some(addr) = n.terminal()
                        {
                            actual.insert(pane_id(self, n, addr));
                        }
                    });
                } else {
                    actual.insert(id.clone());
                }
            }
        }
        ensure!(&actual == expected, REVIEW);
        let tab_target = |tab: &str| -> Result<Option<String>> {
            let space = layout.closing_space(&edit.base().value, tab);
            ensure!(
                space == hc::Layout::project(&shown.value)?.closing_space(&shown.value, tab),
                REVIEW
            );
            if let Some(space) = space {
                verify(&edit, hc::Target::Space(space))?;
            }
            Ok(space.map(str::to_owned))
        };
        let removal = match &target {
            Target::Session(id) => edit.remove_group(hc::Target::Space(&id.local)).await?,
            Target::Tab(id) => {
                let space = tab_target(&id.local)?;
                edit.remove_group(
                    space
                        .as_deref()
                        .map(hc::Target::Space)
                        .unwrap_or(hc::Target::Tab(&id.local)),
                )
                .await?
            }
            Target::Pane(id) => {
                let (address, block, tab) = self.binding(id)?;

                if let Some(block) = block {
                    let t = layout
                        .spaces
                        .iter()
                        .flat_map(|s| &s.tabs)
                        .find(|t| &t.id == tab)
                        .context("Tab disappeared")?;
                    let (mut count, mut found) = (0, false);
                    t.root.visit(&mut |n| {
                        if n.is_block() {
                            count += 1
                        }
                        found |= n.id == *block && n.terminal() == Some(address);
                    });
                    ensure!(found, "Pane replaced");
                    if count == 1 {
                        verify(&edit, hc::Target::Tab(tab))?;
                        let space = tab_target(tab)?;
                        edit.remove_group(
                            space
                                .as_deref()
                                .map(hc::Target::Space)
                                .unwrap_or(hc::Target::Tab(tab)),
                        )
                        .await?
                    } else {
                        edit.remove(block).await?
                    }
                } else {
                    self.verify_live(id).await?;
                    edit.unplaced(address)?
                }
            }
        };
        Ok(removal)
    }

    async fn resize(&mut self, id: &Id, size: Size) -> Result<()> {
        ensure!(!self.hidden.contains(id), "Pane hidden, resize not sent");
        ensure!(
            self.streams.get(id).is_some_and(|s| !s.io.is_closed()),
            "Pane disconnected, resize not sent"
        );
        let previous = self.desired.insert(id.clone(), size);
        let size = server::grid(size);
        if previous.map(server::grid) == Some(size) {
            return Ok(());
        }
        let current = self.verify_live(id).await?;
        if let Some(s) = self.streams.get_mut(id) {
            if s.io.size_control() {
                s.io.prefer_size(hc::Size {
                    cols: size.cols,
                    rows: size.rows,
                })
                .await?;
            } else if let Some(g) = s.legacy.as_mut() {
                // A size event can still be queued while we process the
                // resize request. A foreign grid revokes our claim.
                if !g.pending.contains(&(current.cols, current.rows))
                    && (current.cols, current.rows) != (g.actual.cols, g.actual.rows)
                {
                    g.local = false;
                    g.pending.clear();
                }
                if g.local {
                    s.claim(size).await?;
                }
            }
        }
        Ok(())
    }
    async fn update(&mut self, event: hc::Event, tx: &Sender<Event>) -> Result<bool> {
        let resized = match &event {
            hc::Event::Change(e) if e.kind == "size" => e.terminal.clone(),
            _ => None,
        };
        if let hc::Event::Change(e) = &event
            && e.kind == "finished"
            && e.seq > self.model.seq
            && e.data["reason"] == "exited"
            && e.data["signal"].is_null()
            && e.data["exit_code"].is_i64()
            && let Some(addr) = &e.terminal
            && let Some(stamp) = self.model.terminals.get(addr).and_then(|t| t.incarnation())
        {
            for (id, (a, _, _)) in &self.projection.panes {
                if a == addr && id.incarnation == Some(stamp) {
                    self.ended.insert(id.clone());
                }
            }
        }
        if let hc::Event::Change(e) = &event
            && e.kind == "finished"
            && e.seq > self.model.seq
            && matches!(e.data["reason"].as_str(), Some("exited" | "killed"))
            && let Some(address) = &e.terminal
            && let Some(code) = e.data["exit_code"].as_i64().filter(|c| *c != 0)
            && self.projection.panes.values().any(|(a, _, _)| a == address)
        {
            self.failures.insert(address.clone(), code as i32);
        }
        let missed = matches!(event, hc::Event::Missed(_));
        if !self.model.apply_event(&self.client, event).await? {
            return Ok(false);
        }
        // A working -> done cycle can fit inside one tree debounce.
        self.observe_agents();
        if !missed && resized.is_none() {
            return Ok(true);
        }
        for (id, stream) in &mut self.streams {
            let addr = &stream.io.terminal.address;
            if (missed || resized.as_ref() == Some(addr))
                && let Some(grid) = stream.legacy.as_mut()
                && let Some(t) = self.model.terminals.get(addr)
            {
                if missed {
                    // A recovery snapshot supersedes any intermediate echoes.
                    if let Some(final_size) = grid.pending.pop_back() {
                        grid.pending.clear();
                        grid.pending.push_back(final_size);
                    }
                }
                grid.confirmed(t.cols, t.rows);
                tx.send(Event::Size(id.clone(), grid.actual)).await?;
                if !self.hidden.contains(id) {
                    stream.report().await?;
                }
            }
        }
        Ok(true)
    }
    fn directory(&self, id: &Id, current: hc::Terminal) -> Option<String> {
        current
            .foreground
            .and_then(|fg| fg.cwd)
            .filter(|d| !d.is_empty())
            .or_else(|| self.launched.get(id).cloned())
            .or_else(|| Some(current.cwd).filter(|d| !d.is_empty()))
    }

    async fn create(&mut self, kind: Creation, tx: &Sender<Event>) -> Result<Id> {
        let created = match kind {
            Creation::Session => {
                self.client
                    .edit()
                    .await?
                    .create_numbered_space(hc::Run::default())
                    .await?
            }
            Creation::Tab(id, source) => {
                ensure!(id.backend == self.name, "Space disappeared");
                let space = self
                    .model
                    .layout
                    .spaces
                    .iter()
                    .find(|s| s.id == id.local)
                    .context("Space disappeared")?;
                let source = source
                    .as_ref()
                    .filter(|p| !p.exited && p.backend == self.name);
                let (edit, cwd) = tokio::join!(self.client.edit(), async {
                    let id = source?;
                    self.directory(id, self.verify_live(id).await.ok()?)
                });
                let run = hc::Run {
                    cwd: cwd.or_else(|| Some(space.folder.clone()).filter(|s| !s.is_empty())),
                    ..Default::default()
                };
                edit?.append_tab(&space.id, "shell", run).await?
            }
            Creation::Split(id, axis) => {
                let (addr, block, tab) = self.binding(&id)?;
                let block = block.as_deref().context("No layout block")?;
                let axis = match axis {
                    Axis::Columns => hc::Axis::Row,
                    Axis::Rows => hc::Axis::Column,
                };
                self.client
                    .split_from(
                        block,
                        tab,
                        addr,
                        id.incarnation.context("Terminal exited")?,
                        axis,
                        |current| hc::Run {
                            cwd: self.directory(&id, current),
                            ..Default::default()
                        },
                    )
                    .await?
            }
        };
        self.model.reload(&self.client).await?;
        self.publish(tx).await?;
        // A concurrent desktop edit or a fast exit must never redirect held
        // input to another child, even if its terminal address was reused.
        let id = self
            .projection
            .panes
            .iter()
            .find(|(id, (addr, block, tab))| {
                addr == &created.terminal
                    && block.as_ref() == Some(&created.pane)
                    && tab == &created.tab
                    && !id.exited
                    && id.incarnation == created.incarnation
            })
            .map(|(id, _)| id.clone())
            .context("Created terminal disappeared or was replaced")?;
        if let Some(cwd) = created.cwd {
            self.launched.insert(id.clone(), cwd);
        }
        self.fresh = Some(id.clone());
        Ok(id)
    }

    async fn request(
        &mut self,
        req: Request,
        tx: &Sender<Event>,
        requests: &mut server::Requests,
    ) -> Result<()> {
        use Request::*;
        let typed = matches!(req, Input(..));
        match req {
            List | Subscribe => self.publish(tx).await?,
            Reconnect => {}
            Attach(id, size) => self.attach(id, size, tx).await?,
            Visibility(id, size) => {
                if let Some(size) = size {
                    self.hidden.remove(&id);
                    if self.streams.contains_key(&id) {
                        self.resize(&id, size).await?;
                    } else {
                        self.attach(id.clone(), size, tx).await?;
                        requests.resume(tx, &id).await?;
                    }
                } else {
                    self.hidden.insert(id);
                }
            }
            Detach(id) => {
                self.hidden.remove(&id);
                self.desired.remove(&id);
                self.streams.remove(&id);
            }
            Focus(id) => {
                if self.hidden.contains(&id) {
                    return Ok(());
                }
                self.verify_stream(&id).await?;
                let tab = self.binding(&id)?.2.clone();
                self.focus.insert(tab, id.clone());
                // Core's FOCUS frame both claims the grid and writes ESC[I.
                // Claim via RESIZE here. Only FocusReport sends application
                // focus bytes, including the corresponding ESC[O on hide.
                if let Some(s) = self.streams.get_mut(&id) {
                    s.claim(self.desired[&id]).await?;
                }
            }
            Seen(id, turn) => self.seen(&id, turn, tx).await?,
            FocusReport(id, on) => {
                if self.hidden.contains(&id) {
                    return Ok(());
                }
                if let Some(s) = self.streams.get(&id)
                    && (!on || s.legacy.as_ref().is_none_or(|g| g.local))
                {
                    s.io.focus(on).await?;
                }
            }
            Paste(..) => anyhow::bail!("Native paste unavailable"),
            Input(id, data) | Pointer(id, data) => {
                ensure!(!self.hidden.contains(&id), "Pane hidden, input not sent");
                self.verify_stream(&id).await?;
                let s = self
                    .streams
                    .get_mut(&id)
                    .context("Pane disconnected, input not sent")?;
                if s.legacy.as_ref().is_some_and(|g| !g.local) {
                    s.claim(self.desired[&id]).await?;
                }
                if typed {
                    requests.writing(&id, &data);
                }
                // The UI batches complete key reports and UTF-8 chunks.
                // Await only the local stream write, never an RPC per chunk.
                s.io.input(&data).await?;
                if typed {
                    match data.as_slice() {
                        b"\x1b[200~" => s.paste_open = true,
                        b"\x1b[201~" => s.paste_open = false,
                        _ => {}
                    }
                }
            }
            AutomaticInput(id, data) => {
                if let Some(s) = self.streams.get(&id)
                    && s.io.automatic_supported()
                {
                    s.io.automatic_input(&data).await?;
                }
            }
            Resize(id, size) => self.resize(&id, size).await?,
            Create(..) => unreachable!("handled by process"),
            RenameTab(id, label, original) => {
                let target = hc::Target::Tab(&id.local);
                let mut edit = self.editor(target).await?;
                // The projection may already be newer than the prompt. Bind
                // one surviving block, address and child from the prompt.
                // Editor::rename rechecks membership and the child on every CAS.
                let (pane, (addr, _, _)) = self
                    .projection
                    .panes
                    .iter()
                    .find(|(pane, (_, _, tab))| tab == &id.local && original.contains(*pane))
                    .context("Tab replaced, rename not sent")?;
                edit.expect_terminal(addr, pane.incarnation);
                edit.rename(target, &label).await?;
            }
            Rename(target, label) => {
                let target = match &target {
                    Target::Session(id) => hc::Target::Space(&id.local),
                    Target::Tab(_) => anyhow::bail!("Tab rename requires the original selection"),
                    Target::Pane(id) => {
                        hc::Target::Pane(self.binding(id)?.1.as_deref().context("No layout block")?)
                    }
                };
                self.editor(target).await?.rename(target, &label).await?;
            }
            Close {
                target,
                expected,
                version,
                ..
            } => {
                let removal = self.close(target, &expected, version).await?;
                // On older cores detaching the final viewer resizes the PTY
                // to its default. Keep our attachments until the last check
                // so that resize cannot look like another user's activity.
                let held: Vec<_> = expected
                    .iter()
                    .filter_map(|id| self.streams.remove(id))
                    .collect();
                let addresses = removal.addresses().clone();
                self.closing.extend(addresses.iter().cloned());
                // A shell can take seconds to handle HUP. Keep serving edits
                // and hide pending stops from the synthetic Unplaced group.
                self.cleanup.push(tokio::spawn(async move {
                    let result = removal.finish().await;
                    drop(held);
                    (addresses, result)
                }));
            }
            DividerSpans(spans) => {
                self.spans.extend(spans);
                self.publish(tx).await?;
            }
            Divider(id, ratio) => {
                let d = self
                    .projection
                    .dividers
                    .get(&id)
                    .context("Divider disappeared")?;
                self.editor(hc::Target::Pane(&d.parent))
                    .await?
                    .resize_pixels(&d.parent, &d.left, &d.right, ratio, d.pixels)
                    .await?;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Live for Core {
    async fn serve(
        mut self: Box<Self>,
        rx: &inbox::Inbox,
        tx: &Sender<Event>,
        requests: &mut server::Requests,
    ) -> Result<()> {
        let client = self.client.clone();
        // Probe in parallel with the whole actor, including blocked RPCs.
        // A healthy idle core otherwise has a 15-second heartbeat interval.
        let watchdog = async {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                tokio::time::timeout(Duration::from_secs(7), client.machines())
                    .await
                    .context("Core stopped responding")??;
            }
        };
        tokio::select! {
            result=watchdog=>result,
            result=self.process(rx,tx,requests)=>result,
        }
    }
}
impl Core {
    async fn process(
        &mut self,
        rx: &inbox::Inbox,
        tx: &Sender<Event>,
        requests: &mut server::Requests,
    ) -> Result<()> {
        self.publish(tx).await?;
        let mut publish = None;
        loop {
            rx.discard(tx, |id| {
                self.streams.get(id).is_some_and(|s| {
                    !s.io.is_closed()
                        && self
                            .model
                            .terminals
                            .get(&s.io.terminal.address)
                            .and_then(|t| t.incarnation())
                            == id.incarnation
                })
            })
            .await?;
            tokio::select! {
                r=requests.recv(rx)=>{
                    let Some(req)=r else{
                        // main bounds shutdown. Keep our event sender alive
                        // until pending stop RPCs have had a chance to run.
                        while let Some(done) = self.cleanup.next().await {
                            let (_, result) = done?;
                            result?;
                            requests.progress(tx).await?;
                        }
                        // Core input frames have no reply. Its reader handles
                        // them synchronously before dispatching the next RPC.
                        // A reply fences the final write, including over SSH.
                        self.client.machines().await?;
                        return Ok(())
                    };
                    if matches!(req,Request::Reconnect){return Ok(())}
                    if matches!(req,Request::Attach(..)|Request::Resize(..)|Request::Visibility(_,Some(_))){
                        publish.get_or_insert(Instant::now()+Duration::from_millis(30));
                    }
                    let input = inbox::input(&req).is_some();
                    requests.start(&req);
                    if let Request::Create(_, kind) = req {
                        requests.created(tx, self.create(kind, tx).await).await?;
                        requests.progress(tx).await?;
                        continue;
                    }
                    let edit=matches!(req, Request::Close{..} | Request::Rename(..) | Request::RenameTab(..) | Request::Divider(..));
                    let result=self.request(req,tx,requests).await;
                    let edited=edit && result.is_ok();
                    requests.finish(tx,result).await?;
                    if input {rx.complete(tx).await?;}
                    requests.progress(tx).await?;
                    if edited {
                        self.model.reload(&self.client).await?;
                        self.publish(tx).await?;
                        publish=None;
                    }
                }
                Some(done)=self.exits.join_next(), if !self.exits.is_empty()=>{
                    let (address, result) = done?;
                    // A failed lookup (including transport errors) is not
                    // evidence of an exit. Keep the manual-close placeholder.
                    if let Ok(Some((version, code))) = result
                        && self.document.as_ref().is_none_or(|d| version > d.version)
                    {
                        // The document event can arrive before the RPC reply.
                        // Queue the notice until we publish that revision.
                        if let Some(code) = code.filter(|c| *c != 0) {
                            self.failures.insert(address, code);
                        }
                        if version > self.model.version {
                            self.model.reload(&self.client).await?;
                        }
                        self.publish(tx).await?;
                        publish=None;
                    }
                }
                Some(done)=self.cleanup.next(), if !self.cleanup.is_empty()=>{
                    let (addresses,result)=done?;
                    self.closing.retain(|a|!addresses.contains(a));
                    if let Err(e)=result {tx.send(Event::Error(e.to_string())).await?;}
                    self.model.reload(&self.client).await?;
                    self.publish(tx).await?;
                    publish=None;
                }
                _=sleep_until(publish.unwrap_or_else(Instant::now)), if publish.is_some()=>{
                    self.publish(tx).await?;
                    publish=None;
                }
                _=self.colors.changed()=>{
                    let facts=display(&self.colors);
                    for s in self.streams.values(){
                        s.io.facts(&facts).await?;
                    }
                }
                frame = self.changes.recv_ordered(
                    self.streams.iter_mut().map(|(id,s)| (id.clone(),&mut s.io)).collect()
                ) => {
                    let (id, item) = match frame? {
                        hc::Delivery::Event(event) => {
                            if self.update(event,tx).await? {
                                // Coalesce terminal.run and the following document CAS.
                                publish.get_or_insert(Instant::now()+Duration::from_millis(30));
                            }
                            continue;
                        }
                        hc::Delivery::Terminal(id, item) => (id, item),
                    };
                    match item {
                        hc::Output::Data(data)=>{
                            let stream=self.streams.get_mut(&id).expect("read from attached stream");
                            if let Some(grid)=stream.legacy.as_mut(){
                                grid.parser.advance(&mut grid.mode,&data);
                                if !self.hidden.contains(&id){stream.report().await?;}
                            }
                            server::bytes(tx,&id,data,false).await?;
                        }
                        hc::Output::Resize(size)|hc::Output::SizeControl{size,..}=>{
                            let actual=Size{cols:size.cols,rows:size.rows,..self.desired[&id]};
                            tx.send(Event::Size(id.clone(),actual)).await?;
                        }
                        hc::Output::Closed(exit)=>{
                            let stream=self.streams.remove(&id).expect("attached stream");
                            let address = stream.io.terminal.address;
                            if let Some(exit) = exit && self.record_exit(&id,&address, &exit) {
                                // The lifecycle event normally precedes CLOSE.
                                // A resync can skip it, so refresh if needed.
                                if self.model.terminals.get(&address).is_some_and(|t| t.incarnation() == id.incarnation) {
                                    self.model.reload(&self.client).await?;
                                }
                                publish.get_or_insert(Instant::now()+Duration::from_millis(30));
                            }
                            requests.freeze(tx,&id,"Terminal stream closed".into()).await?;
                        }
                    }
                    if self.streams.get(&id).is_some_and(|s| s.pending_turn && s.io.caught_up()) {
                        self.publish_turns(tx).await?;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_mode_reports_only_confirmed_geometry_and_resets() {
        let mut g = LegacyGrid::new(Size::new(104, 34), true);
        for chunk in [b"\x1b[?2048$p".as_slice(), b"\x1b[?1004;20", b"48h"] {
            assert!(g.report().is_none());
            g.parser.advance(&mut g.mode, chunk);
        }
        assert_eq!(g.report().as_deref(), Some("\x1b[48;34;104;544;832t"));
        assert!(g.report().is_none());
        g.submitted(Size::new(83, 25));
        g.submitted(Size::new(73, 20));
        g.confirmed(83, 25);
        assert!(g.report().is_none());
        g.confirmed(73, 20);
        assert_eq!(g.report().as_deref(), Some("\x1b[48;20;73;320;584t"));
        g.parser.advance(&mut g.mode, b"\x1b[?2048l");
        g.submitted(Size::new(99, 33));
        g.confirmed(99, 33);
        assert!(g.report().is_none());
        g.parser.advance(&mut g.mode, b"\x1b[?2048h\x1bc");
        assert!(g.report().is_none());
    }

    #[test]
    fn passive_viewers_do_not_answer_for_the_owner() {
        let mut g = LegacyGrid::new(Size::new(104, 34), false);
        g.parser.advance(&mut g.mode, b"\x1b[?2048h");
        assert!(g.report().is_none());
        g.submitted(Size::new(104, 34));
        assert!(g.report().is_some());
        g.confirmed(73, 20);
        assert!(!g.local);
        assert!(g.report().is_none());
    }
}
