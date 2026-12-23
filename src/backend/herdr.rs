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
            title: self.name.clone(),
            capabilities: Capabilities::all(),
        }
    }
    async fn run(self: Box<Self>, rx: Receiver<Request>, tx: Sender<Event>) -> Result<()> {
        server::run(&*self, rx, tx).await
    }
}

#[async_trait]
impl Driver for Herdr {
    async fn connect(&self) -> Result<Box<dyn Live>> {
        let mut tunnel = None;
        let endpoint = match &self.address {
            Address::Local => hc::Endpoint::local()?,
            Address::Socket(p) => hc::Endpoint::Unix(p.clone()),
            Address::Ssh { host, socket } => {
                let forward = corral_rex::Transport::ssh(host, socket)?;
                let path = forward.local_path().await?.to_owned();
                tunnel = Some(forward);
                hc::Endpoint::Unix(path)
            }
        };
        let (client, model, changes) = tokio::time::timeout(Duration::from_secs(12), async {
            let client = endpoint.connect().await?;
            let (model, changes) = client.model().await?;
            Ok::<_, hc::Error>((client, model, changes))
        })
        .await
        .context("Core stopped responding")??;
        Ok(Box::new(Core {
            name: self.name.clone(),
            client,
            model,
            changes,
            streams: HashMap::new(),
            desired: HashMap::new(),
            focus: HashMap::new(),
            hidden: HashSet::new(),
            documents: VecDeque::new(),
            closing: HashSet::new(),
            cleanup: FuturesUnordered::new(),
            projection: Projection::default(),
            _tunnel: tunnel,
        }))
    }
}

type Cleanup = tokio::task::JoinHandle<(HashSet<String>, hc::Result<u64>)>;

struct Core {
    name: String,
    client: hc::Client,
    model: hc::Model,
    changes: hc::Events,
    streams: HashMap<Id, Stream>,
    // A kept terminal can lose its stream before the restart event arrives.
    desired: HashMap<Id, Size>,
    focus: HashMap<String, Id>,
    hidden: HashSet<Id>,
    documents: VecDeque<Arc<hc::Document>>,
    closing: HashSet<String>,
    cleanup: FuturesUnordered<Cleanup>,
    projection: Projection,
    _tunnel: Option<corral_rex::Transport>,
}
struct Stream {
    io: hc::Attachment,
    legacy: Option<LegacyGrid>,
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
        if server::usable(size) {
            self.io.resize(size.cols, size.rows).await?;
            if let Some(grid) = self.legacy.as_mut() {
                grid.submitted(size);
                self.report().await?;
            }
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
fn pane(id: Id, label: &str, t: &hc::Terminal) -> Pane {
    use hc::AgentState::*;
    let status = match t.agent() {
        Some(Working) => Agent::Working,
        Some(NeedsAttention) => Agent::Blocked,
        Some(Done) => Agent::Done,
        Some(UnknownSeen) if t.status.as_ref().is_some_and(|s| s.state == "done") => Agent::Done,
        Some(Idle | UnknownSeen) => Agent::Idle,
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

fn pane_id(name: &str, node: &hc::Node, addr: &str) -> Id {
    Id::new(name, format!("{}:{}{}", node.id.len(), node.id, addr))
}

fn extent(layout: &Layout, desired: &HashMap<Id, Size>, row: bool) -> Option<f64> {
    match layout {
        Layout::Leaf(p) => {
            let s = desired.get(&p.id)?;
            let (cells, cell) = if row {
                (s.cols, s.cell_width)
            } else {
                (s.rows, s.cell_height)
            };
            Some((f64::from(cells) + 2.) * f64::from(cell.max(1)))
        }
        Layout::Split {
            axis,
            first,
            second,
            ..
        } => {
            let (a, b) = (extent(first, desired, row)?, extent(second, desired, row)?);
            Some(if row == (*axis == Axis::Columns) {
                a + b
            } else {
                a.max(b)
            })
        }
    }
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
        let id = Id::new(name, format!("split:{binding}:{}", rest[0].0));
        let ids = |v: &[Child]| v.iter().map(|(id, _, _)| id.clone()).collect();
        if !matches!(parent.kind, hc::Kind::Stack { .. }) {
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
            let id = pane_id(&core.name, node, addr);
            self.panes
                .insert(id.clone(), (addr.into(), Some(node.id.clone()), tab.into()));
            let label = node.title.as_deref().unwrap_or_default();
            if let Some(t) = core.model.terminals.get(addr).filter(|t| t.state == "live") {
                return Some(Layout::Leaf(pane(id, label, t)));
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
        // Once the UI has sent actual viewports, their outer rectangles
        // reconstruct the available pixel span including the pane borders.
        let available = projected
            .iter()
            .map(|(_, l)| extent(l, &core.desired, row))
            .sum::<Option<f64>>()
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
        self.group(&core.name, node, binding.finish(), children)
    }
}

impl Core {
    async fn publish(&mut self, tx: &Sender<Event>) -> Result<()> {
        let mut projection = Projection::default();
        let id = |s: &str| Id::new(&self.name, s);
        let mut sessions = vec![];
        let mut desktop = HashMap::new();
        for s in &self.model.layout.spaces {
            let mut tabs = vec![];
            for t in &s.tabs {
                let mut count = 0;
                t.root.visit(&mut |n| {
                    if n.is_block() && n.terminal().is_none() {
                        count += 1;
                    }
                });
                if count > 0 {
                    desktop.insert(id(&t.id), count);
                    *desktop.entry(id(&s.id)).or_default() += count;
                }
                if let Some(root) = projection.node(self, &t.id, &t.root) {
                    let mut stack = false;
                    t.root
                        .visit(&mut |n| stack |= matches!(n.kind, hc::Kind::Stack { .. }));
                    if stack {
                        for p in root.panes() {
                            projection
                                .limits
                                .entry(p.id.clone())
                                .or_insert(Capabilities::all())
                                .remove(Capabilities::DIVIDER);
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
            sessions.push(Session {
                id: id(&s.id),
                title: title(&[&s.name, &s.folder, "space"]),
                tabs,
            });
        }
        let mut tabs = vec![];
        for addr in &self.model.unplaced {
            if self.closing.contains(addr) {
                continue;
            }
            if let Some(t) = self.model.terminals.get(addr).filter(|t| t.state == "live") {
                let key = id(&format!("unplaced:{addr}"));
                projection
                    .panes
                    .insert(key.clone(), (addr.clone(), None, String::new()));
                use Capabilities as C;
                projection.limits.insert(
                    key.clone(),
                    C::INPUT
                        | C::RESIZE
                        | C::FOCUS
                        | C::CLOSE_PANE
                        | C::CREATE_SESSION
                        | C::RECONNECT,
                );
                tabs.push(Tab {
                    id: key.clone(),
                    title: addr.clone(),
                    root: Layout::Leaf(pane(key, "", t)),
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
        self.desired
            .retain(|key, _| projection.panes.contains_key(key));
        self.streams
            .retain(|key, _| projection.panes.contains_key(key));
        tx.send(Event::Limits(std::mem::take(&mut projection.limits)))
            .await?;
        self.projection = projection;
        self.hidden.retain(|key| self.desired.contains_key(key));
        tx.send(Event::TreeProblem(self.model.layout_error.clone()))
            .await?;
        tx.send(Event::DesktopContent(desktop)).await?;
        if let Some(doc) = &self.model.document {
            if self
                .documents
                .back()
                .is_none_or(|d| d.version != doc.version)
            {
                if self.documents.len() == 12 {
                    self.documents.pop_front();
                }
                self.documents.push_back(doc.clone());
            }
            tx.send(Event::TreeVersion(doc.version)).await?;
        }
        tx.send(Event::Tree(sessions)).await?;
        Ok(())
    }
    async fn attach(&mut self, id: Id, size: Size, tx: &Sender<Event>) -> Result<()> {
        let Some((addr, _, _)) = self.projection.panes.get(&id) else {
            return Ok(());
        };
        self.desired.insert(id.clone(), size);
        if self.hidden.contains(&id) {
            return Ok(());
        }
        let Some(record) = self.model.terminals.get(addr).filter(|t| t.state == "live") else {
            tx.send(Event::Terminal(id.clone(), Output::Reset(size)))
                .await?;
            tx.send(Event::Terminal(
                id,
                Output::Replay(b"Terminal exited".to_vec()),
            ))
            .await?;
            return Ok(());
        };
        let (cols, rows) = if server::usable(size) {
            (size.cols, size.rows)
        } else {
            (record.cols, record.rows)
        };
        let mut params = hc::Attach::new(addr, cols, rows);
        params.history = 5000;
        params.resumed = true;
        params.display.cell = Some([size.cell_width.into(), size.cell_height.into()]);
        let attachment = self.client.attach(&params).await?;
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
        self.streams.insert(
            id,
            Stream {
                io: attachment,
                legacy,
            },
        );
        Ok(())
    }
    fn binding(&self, key: &Id) -> Result<&(String, Option<String>, String)> {
        self.projection.panes.get(key).context("Pane disappeared")
    }
    // Check against the document last sent to the UI. The server
    // may already have rebound the same block by the time a request arrives.
    async fn editor(&self, target: hc::Target<'_>) -> Result<hc::Editor> {
        let edit = self.client.edit().await?;
        edit.verify(self.documents.back().context("Layout unavailable")?, target)?;
        Ok(edit)
    }
    async fn close(
        &self,
        target: Target,
        expected: HashSet<Id>,
        version: Option<u64>,
    ) -> Result<hc::Removal> {
        const REVIEW: &str = "Selection changed, review and try again";
        let (Target::Session(id) | Target::Tab(id) | Target::Pane(id)) = &target;
        ensure!(id.backend == self.name, REVIEW);
        let shown = self
            .documents
            .iter()
            .find(|d| Some(d.version) == version)
            .context(REVIEW)?;
        let edit = self.client.edit().await?;
        let layout = hc::Layout::project(&edit.base().value)?;
        let mut actual = HashSet::new();
        match &target {
            Target::Session(_) | Target::Tab(_) => {
                let group = match &target {
                    Target::Session(id) => hc::Target::Space(&id.local),
                    Target::Tab(id) => hc::Target::Tab(&id.local),
                    _ => unreachable!(),
                };
                edit.verify(shown, group).context(REVIEW)?;
                for space in &layout.spaces {
                    for tab in &space.tabs {
                        if group == hc::Target::Space(&space.id)
                            || group == hc::Target::Tab(&tab.id)
                        {
                            tab.root.visit(&mut |n| {
                                if let Some(addr) = n.terminal() {
                                    actual.insert(pane_id(&self.name, n, addr));
                                }
                            });
                        }
                    }
                }
            }
            Target::Pane(id) => {
                let (_, block, _) = self.binding(id).context(REVIEW)?;
                if let Some(block) = block {
                    edit.verify(shown, hc::Target::Pane(block))
                        .context(REVIEW)?;
                    layout.visit(|n| {
                        if &n.id == block
                            && let Some(addr) = n.terminal()
                        {
                            actual.insert(pane_id(&self.name, n, addr));
                        }
                    });
                } else {
                    actual.insert(id.clone());
                }
            }
        }
        ensure!(actual == expected, REVIEW);
        let removal = match target {
            Target::Session(id) => edit.remove_group(hc::Target::Space(&id.local)).await?,
            Target::Tab(id) => edit.remove_group(hc::Target::Tab(&id.local)).await?,
            Target::Pane(id) => {
                let (address, block, tab) = self.binding(&id)?;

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
                        edit.verify(shown, hc::Target::Tab(tab)).context(REVIEW)?;
                        edit.remove_group(hc::Target::Tab(tab)).await?
                    } else {
                        edit.remove(block).await?
                    }
                } else {
                    edit.unplaced(address)?
                }
            }
        };
        Ok(removal)
    }

    async fn resize(&mut self, id: &Id, size: Size) -> Result<()> {
        if self.hidden.contains(id) {
            return Ok(());
        }
        if let Some(desired) = self.desired.get_mut(id) {
            *desired = size;
        }
        if server::usable(size)
            && let Some(s) = self.streams.get_mut(id)
        {
            if s.io.size_control() {
                s.io.prefer_size(hc::Size {
                    cols: size.cols,
                    rows: size.rows,
                })
                .await?;
            } else if s.legacy.as_ref().is_some_and(|g| g.local) {
                s.claim(size).await?;
            }
        }
        Ok(())
    }
    async fn update(&mut self, event: hc::Event, tx: &Sender<Event>) -> Result<bool> {
        let resized = match &event {
            hc::Event::Change(e) if e.kind == "size" => e.terminal.clone(),
            _ => None,
        };
        let missed = matches!(event, hc::Event::Missed(_));
        let restart = match &event {
            hc::Event::Change(e) if e.kind == "restarted" => e.terminal.clone(),
            _ => None,
        };
        if !self.model.apply_event(&self.client, event).await? {
            return Ok(false);
        }
        if let Some(addr) = restart {
            let keys: Vec<_> = self
                .desired
                .iter()
                .filter(|(id, _)| {
                    self.projection
                        .panes
                        .get(*id)
                        .is_some_and(|(a, _, _)| a == &addr)
                })
                .map(|(id, size)| (id.clone(), *size))
                .collect();
            for (id, size) in keys {
                self.attach(id, size, tx).await?;
            }
        }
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
    async fn request(&mut self, req: Request, tx: &Sender<Event>) -> Result<()> {
        use Request::*;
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
                        self.attach(id, size, tx).await?;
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
                let tab = self.binding(&id)?.2.clone();
                self.focus.insert(tab, id.clone());
                // Core's FOCUS frame both claims the grid and writes ESC[I.
                // Claim via RESIZE here. Only FocusReport sends application
                // focus bytes, including the corresponding ESC[O on hide.
                if let Some(s) = self.streams.get_mut(&id) {
                    s.claim(self.desired[&id]).await?;
                }
            }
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
            Input(id, data) | Pointer(id, data) => {
                ensure!(!self.hidden.contains(&id), "Pane hidden, input not sent");
                let s = self
                    .streams
                    .get_mut(&id)
                    .context("Pane disconnected, input not sent")?;
                if s.legacy.as_ref().is_some_and(|g| !g.local) {
                    s.claim(self.desired[&id]).await?;
                }
                for part in data.chunks(65536) {
                    s.io.input(part).await?;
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
            CreateSession => {
                let name = format!("space {}", self.model.layout.spaces.len() + 1);
                self.client
                    .edit()
                    .await?
                    .create_space_with_tab(&name, hc::Run::default())
                    .await?;
            }
            CreateTab(id) => {
                let space = self
                    .model
                    .layout
                    .spaces
                    .iter()
                    .find(|s| s.id == id.local)
                    .context("Space disappeared")?;
                let run = hc::Run {
                    cwd: Some(space.folder.clone()).filter(|s| !s.is_empty()),
                    ..Default::default()
                };
                self.editor(hc::Target::Space(&id.local))
                    .await?
                    .create_tab(&space.id, "shell", run)
                    .await?;
            }
            Split(id, axis) => {
                let (addr, block, _) = self.binding(&id)?;
                let block = block.as_deref().context("No layout block")?;
                let cwd = self
                    .model
                    .terminals
                    .get(addr)
                    .and_then(|t| t.foreground.as_ref()?.cwd.clone());
                let axis = match axis {
                    Axis::Columns => hc::Axis::Row,
                    Axis::Rows => hc::Axis::Column,
                };
                self.editor(hc::Target::Pane(block))
                    .await?
                    .split(
                        block,
                        axis,
                        hc::Run {
                            cwd,
                            ..Default::default()
                        },
                    )
                    .await?;
            }
            Rename(target, label) => {
                let target = match &target {
                    Target::Session(id) => hc::Target::Space(&id.local),
                    Target::Tab(id) => hc::Target::Tab(&id.local),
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
            } => {
                let removal = self.close(target, expected, version).await?;
                let addresses = removal.addresses().clone();
                self.closing.extend(addresses.iter().cloned());
                // A shell can take seconds to handle HUP. Keep serving edits
                // and hide pending stops from the synthetic Unplaced group.
                self.cleanup.push(tokio::spawn(
                    async move { (addresses, removal.finish().await) },
                ));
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

async fn read(streams: &mut HashMap<Id, Stream>) -> (Id, hc::Result<hc::Output>) {
    futures_util::future::select_all(
        streams
            .iter_mut()
            .map(|(id, s)| Box::pin(async move { (id.clone(), s.io.recv().await) })),
    )
    .await
    .0
}
#[async_trait]
impl Live for Core {
    async fn serve(
        mut self: Box<Self>,
        rx: &mut Receiver<Request>,
        tx: &Sender<Event>,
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
            result=self.process(rx,tx)=>result,
        }
    }
}
impl Core {
    async fn process(&mut self, rx: &mut Receiver<Request>, tx: &Sender<Event>) -> Result<()> {
        self.publish(tx).await?;
        let mut publish = None;
        let mut requests = server::Requests::default();
        loop {
            tokio::select! {
                r=requests.recv(rx)=>{
                    let Some(req)=r else{
                        // main bounds shutdown. Keep our event sender alive
                        // until pending stop RPCs have had a chance to run.
                        while self.cleanup.next().await.is_some() {}
                        return Ok(())
                    };
                    if matches!(req,Request::Reconnect){return Ok(())}
                    if matches!(req,Request::Attach(..)|Request::Resize(..)|Request::Visibility(_,Some(_))){
                        publish.get_or_insert(Instant::now()+Duration::from_millis(30));
                    }
                    let edit=matches!(req, Request::CreateSession | Request::CreateTab(_)
                        | Request::Split(..) | Request::Close{..} | Request::Rename(..)
                        | Request::Divider(..));
                    if let Err(e)=self.request(req,tx).await {
                        tx.send(Event::Error(e.to_string())).await?;
                    } else if edit {
                        self.model.reload(&self.client).await?;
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
                event = self.changes.recv() => {
                    if self.update(event?,tx).await? {
                        // Coalesce terminal.run and the following document CAS.
                        publish.get_or_insert(Instant::now()+Duration::from_millis(30));
                    }
                }
                (id,item)=read(&mut self.streams), if !self.streams.is_empty()=>{
                    match item?{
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
                            tx.send(Event::Size(id,actual)).await?;
                        }
                        hc::Output::Closed(_)=>{self.streams.remove(&id);}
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
