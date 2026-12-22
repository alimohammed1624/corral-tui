//! Project the desktop document without writing the projection back.
use super::{
    server::{self, Driver, Live, title},
    *,
};
use anyhow::{Context, Result, ensure};
use corral_herdr as hc;
use std::{collections::HashMap, time::Duration};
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
        let client = endpoint.connect().await?;
        let (model, changes) = client.model().await?;
        Ok(Box::new(Core {
            name: self.name.clone(),
            client,
            model,
            changes,
            streams: HashMap::new(),
            desired: HashMap::new(),
            focus: HashMap::new(),
            projection: Projection::default(),
            _tunnel: tunnel,
        }))
    }
}

struct Core {
    name: String,
    client: hc::Client,
    model: hc::Model,
    changes: hc::Events,
    streams: HashMap<Id, hc::Attachment>,
    // A kept terminal can lose its stream before the restart event arrives.
    desired: HashMap<Id, Size>,
    focus: HashMap<String, Id>,
    projection: Projection,
    _tunnel: Option<corral_rex::Transport>,
}
struct Divider {
    parent: String,
    left: Vec<String>,
    right: Vec<String>,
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

type Child = (String, f64, Layout);
impl Projection {
    // Balanced grouping avoids a deep right spine on very wide desktop rows.
    fn group(&mut self, name: &str, parent: &hc::Node, mut children: Vec<Child>) -> Option<Layout> {
        if children.len() <= 1 {
            return children.pop().map(|(_, _, l)| l);
        }
        let rest = children.split_off(children.len() / 2);
        let sum = |v: &[Child]| v.iter().map(|(_, w, _)| *w).sum::<f64>();
        let ratio = (1000. * sum(&children) / (sum(&children) + sum(&rest))).round() as u16;
        let id = Id::new(
            name,
            format!("split:{}:{}{}", parent.id.len(), parent.id, rest[0].0),
        );
        let ids = |v: &[Child]| v.iter().map(|(id, _, _)| id.clone()).collect();
        if !matches!(parent.kind, hc::Kind::Stack { .. }) {
            self.dividers.insert(
                id.clone(),
                Divider {
                    parent: parent.id.clone(),
                    left: ids(&children),
                    right: ids(&rest),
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
            first: Box::new(self.group(name, parent, children)?),
            second: Box::new(self.group(name, parent, rest)?),
        })
    }
    fn node(&mut self, core: &Core, tab: &str, node: &hc::Node) -> Option<Layout> {
        if let Some(addr) = node.terminal() {
            let t = core
                .model
                .terminals
                .get(addr)
                .filter(|t| t.state == "live")?;
            let id = Id::new(&core.name, format!("{}:{}{}", node.id.len(), node.id, addr));
            self.panes
                .insert(id.clone(), (addr.into(), Some(node.id.clone()), tab.into()));
            return Some(Layout::Leaf(pane(
                id,
                node.title.as_deref().unwrap_or_default(),
                t,
            )));
        }
        let mut children: Vec<_> = node
            .children()
            .iter()
            .filter_map(|c| {
                let weight = c
                    .size
                    .as_ref()
                    .and_then(|s| s.weight.or(s.px))
                    .filter(|w| *w > 0.)
                    .unwrap_or(1.);
                self.node(core, tab, c).map(|l| (c.id.clone(), weight, l))
            })
            .collect();
        // Show stack siblings side by side so all are reachable, active first.
        if let hc::Kind::Stack {
            active: Some(active),
            ..
        } = &node.kind
        {
            children.sort_by_key(|(id, _, _)| id != active);
        }
        self.group(&core.name, node, children)
    }
}

impl Core {
    async fn publish(&mut self, tx: &Sender<Event>) -> Result<()> {
        let mut projection = Projection::default();
        let id = |s: &str| Id::new(&self.name, s);
        let mut sessions = vec![];
        for s in &self.model.layout.spaces {
            let mut tabs = vec![];
            for t in &s.tabs {
                if let Some(root) = projection.node(self, &t.id, &t.root) {
                    let mut stack = false;
                    t.root
                        .visit(&mut |n| stack |= matches!(n.kind, hc::Kind::Stack { .. }));
                    if stack {
                        for p in root.panes() {
                            projection
                                .limits
                                .insert(p.id.clone(), Capabilities::all() - Capabilities::DIVIDER);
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
        tx.send(Event::Tree(sessions)).await?;
        Ok(())
    }
    async fn attach(&mut self, id: Id, size: Size, tx: &Sender<Event>) -> Result<()> {
        let Some((addr, _, _)) = self.projection.panes.get(&id) else {
            return Ok(());
        };
        let mut params = hc::Attach::new(addr, size.cols, size.rows);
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
        self.desired.insert(id.clone(), size);
        self.streams.insert(id, attachment);
        Ok(())
    }
    fn binding(&self, key: &Id) -> Result<&(String, Option<String>, String)> {
        self.projection.panes.get(key).context("Pane disappeared")
    }
    async fn close(&self, target: Target) -> Result<()> {
        let edit = self.client.edit().await?;
        match target {
            Target::Session(id) => {
                edit.close_group(hc::Target::Space(&id.local)).await?;
            }
            Target::Tab(id) => {
                edit.close_group(hc::Target::Tab(&id.local)).await?;
            }
            Target::Pane(id) => {
                let (address, block, tab) = self.binding(&id)?;
                let layout = hc::Layout::parse(&edit.base().value)?;
                if let Some(block) = block {
                    let t = layout
                        .spaces
                        .iter()
                        .flat_map(|s| &s.tabs)
                        .find(|t| &t.id == tab)
                        .context("Tab disappeared")?;
                    let (mut count, mut found) = (0, false);
                    t.root.visit(&mut |n| {
                        if matches!(n.kind, hc::Kind::Block { .. }) {
                            count += 1
                        }
                        found |= n.id == *block && n.terminal() == Some(address);
                    });
                    ensure!(found, "Pane replaced");
                    if count == 1 {
                        edit.close_group(hc::Target::Tab(tab)).await?;
                    } else {
                        edit.close(block).await?;
                    }
                } else {
                    let mut placed = false;
                    layout.visit(|n| placed |= n.terminal() == Some(address));
                    ensure!(!placed, "Terminal is now in the layout");
                    self.client.kill(address).await?;
                }
            }
        }
        Ok(())
    }
    async fn update(&mut self, event: hc::Event, tx: &Sender<Event>) -> Result<bool> {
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
        for (id, stream) in &self.streams {
            if !stream.size_control()
                && let Some(t) = self.model.terminals.get(&stream.terminal.address)
            {
                tx.send(Event::Size(
                    id.clone(),
                    Size {
                        cols: t.cols,
                        rows: t.rows,
                        ..self.desired[id]
                    },
                ))
                .await?;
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
            Detach(id) => {
                self.desired.remove(&id);
                self.streams.remove(&id);
            }
            Focus(id) => {
                let tab = self.binding(&id)?.2.clone();
                self.focus.insert(tab, id.clone());
                if let Some(s) = self.streams.get(&id) {
                    s.focus(true).await?;
                }
            }
            FocusReport(id, on) => {
                if let Some(s) = self.streams.get(&id) {
                    s.focus(on).await?;
                }
            }
            Input(id, data) | Pointer(id, data) => {
                if let Some(s) = self.streams.get(&id) {
                    for part in data.chunks(65536) {
                        s.input(part).await?;
                    }
                }
            }
            AutomaticInput(id, data) => {
                if let Some(s) = self.streams.get(&id)
                    && s.automatic_supported()
                {
                    s.automatic_input(&data).await?;
                }
            }
            Resize(id, size) => {
                if let Some(desired) = self.desired.get_mut(&id) {
                    *desired = size;
                }
                if let Some(s) = self.streams.get(&id) {
                    s.resize(size.cols, size.rows).await?;
                }
            }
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
                self.client
                    .edit()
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
                self.client
                    .edit()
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
                self.client.edit().await?.rename(target, &label).await?;
            }
            Close(target) => self.close(target).await?,
            Divider(id, ratio) => {
                let d = self
                    .projection
                    .dividers
                    .get(&id)
                    .context("Divider disappeared")?;
                self.client
                    .edit()
                    .await?
                    .resize(&d.parent, &d.left, &d.right, ratio)
                    .await?;
            }
        }
        Ok(())
    }
}

async fn read(streams: &mut HashMap<Id, hc::Attachment>) -> (Id, hc::Result<hc::Output>) {
    futures_util::future::select_all(
        streams
            .iter_mut()
            .map(|(id, s)| Box::pin(async move { (id.clone(), s.recv().await) })),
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
        self.publish(tx).await?;
        if let Some(msg) = &self.model.layout_error {
            tx.send(Event::Error(msg.clone())).await?;
        }
        let mut publish = None;
        let mut heartbeat = Instant::now() + Duration::from_secs(50);
        loop {
            tokio::select! {
                r=rx.recv()=>{
                    let Some(req)=r else{return Ok(())};
                    if matches!(req,Request::Reconnect){return Ok(())}
                    if let Err(e)=self.request(req,tx).await {tx.send(Event::Error(e.to_string())).await?;}
                }
                _=sleep_until(publish.unwrap_or(heartbeat)), if publish.is_some()=>{
                    self.publish(tx).await?;
                    publish=None;
                }
                _=sleep_until(heartbeat)=>anyhow::bail!("Core stopped responding"),
                event = self.changes.recv() => {
                    heartbeat = Instant::now() + Duration::from_secs(50);
                    if self.update(event?,tx).await? {
                        // Coalesce terminal.run and the following document CAS.
                        publish.get_or_insert(Instant::now()+Duration::from_millis(30));
                    }
                }
                (id,item)=read(&mut self.streams), if !self.streams.is_empty()=>{
                    match item?{
                        hc::Output::Data(data)=>server::bytes(tx,&id,data,false).await?,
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
