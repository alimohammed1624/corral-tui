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
            title: self.name.clone(),
            capabilities: Capabilities::all(),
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
#[async_trait]
impl Driver for Rex {
    async fn connect(&self, colors: server::Colors) -> Result<Box<dyn Live>> {
        let transport = match &self.address {
            Address::Local => api::Transport::discover()?,
            Address::Socket(path) => api::Transport::unix(path),
            Address::Ssh { host, socket } => api::Transport::ssh(host, socket)?,
        };
        let client = api::Client::connect_once(transport).await?;
        Ok(Box::new(Control {
            colors,
            name: self.name.clone(),
            model: client.model(),
            state: client.connection(),
            client,
            streams: HashMap::new(),
            dividers: HashMap::new(),
        }))
    }
}

struct Control {
    colors: server::Colors,
    name: String,
    client: api::Client,
    model: watch::Receiver<Arc<api::Model>>,
    state: watch::Receiver<api::Connection>,
    streams: HashMap<Id, Stream>,
    dividers: HashMap<Id, Divider>,
}
struct Stream {
    data: api::Terminal,
    sid: String,
    desired: Size,
    claimed: bool,
    visible: bool,
}
struct Divider {
    sid: String,
    split: String,
    before: String,
    after: String,
    direction: api::Direction,
}
fn direction(axis: Axis) -> api::Direction {
    match axis {
        Axis::Columns => api::Direction::Horizontal,
        Axis::Rows => api::Direction::Vertical,
    }
}

fn pane(name: &str, b: &api::Block) -> Layout {
    use api::ProgramState::*;
    let status = b
        .programs
        .iter()
        .map(|p| match p.state {
            Blocked | Error => Agent::Blocked,
            Working => Agent::Working,
            Idle => Agent::Idle,
            Done => Agent::Done,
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
fn placeholder(prefix: &str, label: &str) -> bool {
    label
        .strip_prefix(prefix)
        .is_some_and(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))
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
            .map(|b| pane(&self.name, b))
    }
    async fn publish(&mut self, tx: &Sender<Event>) -> Result<()> {
        let model = self.model.borrow_and_update().clone();
        let mut sessions = vec![];
        let mut limits = HashMap::new();
        self.dividers.clear();
        for (i, s) in model.sessions.iter().enumerate() {
            let mut tabs = vec![];
            for w in &s.windows {
                let mut roots = w
                    .layers
                    .iter()
                    .filter_map(|l| self.project(&s.session_id, l, l.layout.as_ref()?));
                let Some(mut root) = roots.next() else {
                    continue;
                };
                let extra: Vec<_> = roots.collect();
                let layered = !extra.is_empty();
                for other in extra {
                    root = Layout::Split {
                        id: Id::new(&self.name, &w.window_id),
                        axis: Axis::Columns,
                        ratio: 500,
                        first: Box::new(root),
                        second: Box::new(other),
                    };
                }
                if layered {
                    for pane in root.panes() {
                        limits.insert(pane.id.clone(), Capabilities::all() - Capabilities::DIVIDER);
                    }
                }
                let focused = w.focused_block_id.as_ref().map(|b| Id::new(&self.name, b));
                let label = if placeholder("Window ", &w.label) {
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
            sessions.push(Session {
                id: Id::new(&self.name, &s.session_id),
                title: if placeholder("Session ", &s.label) {
                    format!("session {}", i + 1)
                } else {
                    title(&[&s.label, &format!("session {}", i + 1)])
                },
                tabs,
            });
        }
        tx.send(Event::Limits(limits)).await?;
        tx.send(Event::Tree(sessions)).await?;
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
    async fn claim(&mut self, id: &Id) -> Result<()> {
        let s = self.streams.get_mut(id).context("Block not attached")?;
        if !s.visible || !server::usable(s.desired) {
            return Ok(());
        }
        let sid = &s.sid;
        let bid = &id.local;
        if !s.claimed {
            let size = s.desired;
            self.client
                .resize(
                    sid,
                    bid,
                    size.cols,
                    size.rows,
                    Some((size.cell_width, size.cell_height)),
                )
                .await?;
        }
        // Another client may have taken ownership since our last keystroke.
        self.client
            .own_block(sid, bid, api::Ownership::Take)
            .await?;
        s.claimed = true;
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

    async fn request(&mut self, req: Request, tx: &Sender<Event>) -> Result<()> {
        use Request::*;
        let c = &self.client;
        let typed = matches!(req, Input(..));
        let reveal = matches!(req, Visibility(_, Some(_)));
        match req {
            List | Subscribe => self.publish(tx).await?,
            Reconnect | AutomaticInput(..) => {}
            Attach(id, desired) => {
                let sid = self.session(&id)?;
                let mut data = c.terminal(&sid, &id.local).await?;
                self.theme(&sid, &id, tx).await?;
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
                        desired,
                        claimed: false,
                        visible: true,
                    },
                );
            }
            Visibility(id, None) => {
                if let Some(s) = self.streams.get_mut(&id) {
                    s.visible = false;
                    if std::mem::take(&mut s.claimed) {
                        c.disown_block(&s.sid, &id.local).await?;
                    }
                }
            }
            Detach(id) => {
                if let Some(s) = self.streams.remove(&id) {
                    let sid = s.sid;
                    drop(s.data);
                    if s.claimed {
                        c.disown_block(&sid, &id.local).await?;
                    }
                    if !self.streams.values().any(|s| s.sid == sid) {
                        c.detach(&sid).await?;
                    }
                }
            }
            Visibility(id, Some(size)) | Resize(id, size) => {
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
                s.desired = size;
                if s.claimed && server::usable(size) {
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
                if !self.streams.get(&id).is_some_and(|s| s.visible) {
                    return Ok(());
                }
                let sid = self.session(&id)?;
                c.focus_block(&sid, &id.local).await?;
                self.claim(&id).await?;
            }
            FocusReport(id, gained) => {
                if let Some(s) = self.streams.get(&id).filter(|s| s.visible) {
                    let action = if gained {
                        api::Focus::In
                    } else {
                        api::Focus::Out
                    };
                    c.input(&s.sid, &id.local, api::Input::Focus { action })
                        .await?;
                }
            }
            Input(id, data) | Pointer(id, data) => {
                if typed {
                    self.claim(&id).await?;
                }
                let Some(stream) = self.streams.get(&id).filter(|s| s.visible) else {
                    anyhow::bail!("Pane unavailable, input not sent");
                };
                let sid = &stream.sid;
                if !typed && let Some(mouse) = legacy_mouse(&data) {
                    return Ok(self.client.input(sid, &id.local, mouse).await?);
                }
                let mut text = std::str::from_utf8(&data).context("Rex requires UTF-8 input")?;
                while !text.is_empty() {
                    let mut n = text.len().min(8192);
                    while !text.is_char_boundary(n) {
                        n -= 1
                    }
                    self.client.write(sid, &id.local, &text[..n]).await?;
                    text = &text[n..];
                }
            }
            CreateSession => {
                let model = self.model.borrow().clone();
                let mut n = model.sessions.len() + 1;
                while model
                    .sessions
                    .iter()
                    .any(|s| s.label == format!("session {n}"))
                {
                    n += 1;
                }
                c.create(&format!("session {n}")).await?;
            }
            CreateTab(id) => {
                c.new_window(&id.local, "", true).await?;
            }
            Split(id, axis) => {
                c.new_split(
                    &self.session(&id)?,
                    &id.local,
                    direction(axis),
                    api::Side::After,
                    true,
                )
                .await?;
            }
            Close {
                target, expected, ..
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
                c.close_checked(&sid, what, &blocks).await?;
            }
            Rename(target, label) => match target {
                Target::Session(id) => c.set_label(&id.local, &label).await?,
                Target::Tab(id) => {
                    c.set_window_label(&self.session(&id)?, &id.local, &label)
                        .await?
                }
                Target::Pane(id) => {
                    c.set_block_label(&self.session(&id)?, &id.local, &label)
                        .await?
                }
            },
            Divider(id, ratio) => {
                let d = self.dividers.get(&id).context("Divider disappeared")?;
                let view = c.view(&d.sid).await?;
                ensure!(
                    view.windows
                        .iter()
                        .flat_map(|w| &w.layers)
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
#[async_trait]
impl Live for Control {
    async fn serve(
        mut self: Box<Self>,
        rx: &mut Receiver<Request>,
        tx: &Sender<Event>,
        requests: &mut server::Requests,
    ) -> Result<()> {
        self.publish(tx).await?;
        loop {
            tokio::select! {
                r=requests.recv(rx)=>{
                    let Some(req)=r else{return Ok(())};
                    if matches!(req,Request::Reconnect){return Ok(())}
                    requests.start(&req);
                    requests.finish(tx,self.request(req,tx).await).await?;
                }
                _=self.colors.changed()=>{
                    for (id, stream) in &self.streams {
                        self.theme(&stream.sid,id,tx).await?;
                    }
                }
                _=self.state.changed()=>anyhow::bail!("Rex connection lost"),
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
                        }
                        Ok(Some(Output(data)))=>server::bytes(tx,&id,data,false).await?,
                        Ok(Some(Resize(s)))=>{
                            tx.send(Event::Size(id,Size{cols:s.columns,rows:s.rows,..size})).await?;
                        }
                        Ok(None|Some(ChildExited(_)))=>{self.streams.remove(&id);}
                        Ok(Some(_))=>{}
                        Err(e)=>{self.streams.remove(&id);tx.send(Event::Error(e.to_string())).await?;}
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
        assert!(placeholder("Window ", "Window 89abcdef"));
        for label in [
            "Window 1",
            "Window 89abcdefg",
            "Window notahexa",
            "build",
            "",
        ] {
            assert!(!placeholder("Window ", label), "{label}");
        }
    }
}
