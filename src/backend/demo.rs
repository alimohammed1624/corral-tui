//! A private local shell per pane. No sockets, server discovery or startup files.
use super::*;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::{
    collections::HashMap,
    io::{Read, Write},
    thread,
};
use tokio::sync::mpsc;

#[derive(Default)]
pub struct Demo {
    serial: u64,
    sessions: Vec<Session>,
    shells: HashMap<Id, Shell>,
}

type WriteJob = (Vec<u8>, Option<tokio::sync::oneshot::Sender<()>>);

struct Shell {
    child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    input: mpsc::Sender<WriteJob>,
    replay: Vec<u8>,
    attached: bool,
}

impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn dimensions(size: Size) -> PtySize {
    PtySize {
        rows: size.rows,
        cols: size.cols,
        pixel_width: size.cell_width.saturating_mul(size.cols),
        pixel_height: size.cell_height.saturating_mul(size.rows),
    }
}
type PtyOutput = (Id, Vec<u8>);

impl Shell {
    fn start(id: Id, size: Size, output: Sender<PtyOutput>) -> anyhow::Result<Self> {
        let pair = native_pty_system().openpty(dimensions(size))?;
        let mut reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;
        let mut cmd = CommandBuilder::new("bash");
        cmd.args(["--noprofile", "--norc", "-i"]);
        cmd.cwd(std::env::current_dir()?);
        cmd.env("PS1", "\\u@demo:\\W\\$ ");
        cmd.env("HISTFILE", "/dev/null");
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        for key in [
            "TMUX",
            "TMUX_PANE",
            "STY",
            "PROMPT_COMMAND",
            "BASH_ENV",
            "KITTY_LISTEN_ON",
            "KITTY_WINDOW_ID",
        ] {
            cmd.env_remove(key);
        }
        let child = pair.slave.spawn_command(cmd)?;
        thread::spawn(move || {
            let mut buf = [0; 16384];
            loop {
                let n = match reader.read(&mut buf) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    r => r.unwrap_or_default(),
                };
                if output
                    .blocking_send((id.clone(), buf[..n].to_vec()))
                    .is_err()
                    || n == 0
                {
                    break;
                }
            }
        });
        let (input, mut rx) = mpsc::channel::<WriteJob>(256);
        thread::spawn(move || {
            while let Some((bytes, ack)) = rx.blocking_recv() {
                if writer.write_all(&bytes).is_err() {
                    break;
                }
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
            }
        });
        Ok(Self {
            master: pair.master,
            child,
            input,
            replay: vec![],
            attached: true,
        })
    }
}

fn find<'a>(layout: &'a mut Layout, key: &Id) -> Option<&'a mut Layout> {
    let id = match layout {
        Layout::Leaf(p) => &p.id,
        Layout::Split { id, .. } => id,
    };
    if key == id {
        return Some(layout);
    }
    match layout {
        Layout::Leaf(_) => None,
        Layout::Split { first, second, .. } => find(first, key).or_else(|| find(second, key)),
    }
}

fn prune(layout: &mut Layout, key: &Id) -> bool {
    match layout {
        Layout::Leaf(p) => &p.id == key,
        Layout::Split { first, second, .. } => {
            if prune(first, key) {
                *layout = *second.clone();
            } else if prune(second, key) {
                *layout = *first.clone();
            }
            false
        }
    }
}

impl Demo {
    fn id(&mut self) -> Id {
        self.serial += 1;
        Id::new("demo", self.serial)
    }
    fn pane(&mut self) -> Pane {
        Pane {
            id: self.id(),
            title: "bash".into(),
            cwd: std::env::current_dir()
                .ok()
                .map(|p| p.display().to_string()),
            status: Agent::Idle,
            attention: false,
        }
    }
    fn tab(&mut self) -> Tab {
        let p = self.pane();
        Tab {
            id: self.id(),
            title: "shell".into(),
            focused: Some(p.id.clone()),
            root: Layout::Leaf(p),
        }
    }
    fn session(&mut self) -> Id {
        let id = self.id();
        let tab = self.tab();
        let pane = tab.focused.clone().unwrap();
        self.sessions.push(Session {
            id,
            title: format!("local {}", self.sessions.len() + 1),
            tabs: vec![tab],
        });
        pane
    }
    fn create(&mut self, creation: Creation) -> anyhow::Result<Id> {
        match creation {
            Creation::Session => Ok(self.session()),
            Creation::Tab(id) => {
                let tab = self.tab();
                let pane = tab.focused.clone().unwrap();
                let session = self
                    .sessions
                    .iter_mut()
                    .find(|s| s.id == id)
                    .ok_or_else(|| anyhow::anyhow!("Session disappeared"))?;
                session.tabs.push(tab);
                Ok(pane)
            }
            Creation::Split(key, axis) => {
                let pane = self.pane();
                let created = pane.id.clone();
                let id = self.id();
                for t in self.tabs() {
                    if let Some(node) = find(&mut t.root, &key) {
                        t.focused = Some(created.clone());
                        *node = Layout::Split {
                            id,
                            axis,
                            ratio: 500,
                            first: Box::new(node.clone()),
                            second: Box::new(Layout::Leaf(pane)),
                        };
                        return Ok(created);
                    }
                }
                anyhow::bail!("Pane disappeared");
            }
        }
    }
    fn tabs(&mut self) -> impl Iterator<Item = &mut Tab> {
        self.sessions.iter_mut().flat_map(|s| s.tabs.iter_mut())
    }
    fn close(&mut self, target: &Target) {
        for s in &mut self.sessions {
            if matches!(target,Target::Session(id) if id==&s.id) {
                s.tabs.clear();
                continue;
            }
            s.tabs.retain_mut(|t| match target {
                Target::Tab(id) => &t.id != id,
                Target::Pane(id) => {
                    if prune(&mut t.root, id) {
                        return false;
                    }
                    if t.focused.as_ref() == Some(id) {
                        t.focused = Some(t.root.panes()[0].id.clone())
                    }
                    true
                }
                _ => true,
            });
        }
        self.sessions.retain(|s| !s.tabs.is_empty());
        self.shells.retain(|id, _| {
            self.sessions
                .iter()
                .flat_map(|s| &s.tabs)
                .any(|t| t.root.panes().iter().any(|p| &p.id == id))
        });
    }

    fn request(&mut self, req: Request, output: &Sender<PtyOutput>) -> anyhow::Result<Vec<Event>> {
        use Request::*;
        match req {
            List | Subscribe | Seen(..) => {}
            Reconnect => {
                for shell in self.shells.values_mut() {
                    shell.attached = false;
                }
                return Ok(vec![
                    Event::Connection(Connection::Reconnecting),
                    Event::Connection(Connection::Connected),
                    Event::Tree(self.sessions.clone()),
                ]);
            }
            Create(token, creation) => {
                return Ok(match self.create(creation) {
                    Ok(id) => vec![
                        Event::Tree(self.sessions.clone()),
                        Event::Created(token, Ok(id)),
                    ],
                    Err(e) => vec![Event::Created(token, Err(e.to_string()))],
                });
            }
            Attach(id, size) => {
                if !self.tabs().any(|t| find(&mut t.root, &id).is_some()) {
                    anyhow::bail!("Pane disappeared");
                }
                if !self.shells.contains_key(&id) {
                    self.shells
                        .insert(id.clone(), Shell::start(id.clone(), size, output.clone())?);
                }
                let shell = self.shells.get_mut(&id).unwrap();
                shell.master.resize(dimensions(size))?;
                shell.attached = true;
                return Ok(vec![
                    Event::Terminal(id.clone(), Output::Reset(size)),
                    Event::Terminal(id, Output::Replay(shell.replay.clone())),
                ]);
            }
            Detach(id) => {
                if let Some(s) = self.shells.get_mut(&id) {
                    s.attached = false
                }
                return Ok(vec![]);
            }
            FocusReport(..) | Input(..) | Pointer(..) | AutomaticInput(..) => {
                unreachable!("handled asynchronously")
            }
            Visibility(_, None) => return Ok(vec![]),
            Visibility(id, Some(size)) | Resize(id, size) => {
                if let Some(s) = self.shells.get(&id) {
                    s.master.resize(dimensions(size))?;
                    return Ok(vec![Event::Size(id, size)]);
                }
                anyhow::bail!("Pane disappeared");
            }
            Focus(id) => {
                if let Some(t) = self
                    .tabs()
                    .find(|t| t.root.panes().iter().any(|p| p.id == id))
                {
                    t.focused = Some(id)
                }
                return Ok(vec![]);
            }
            Divider(id, value) => {
                for t in self.tabs() {
                    if let Some(Layout::Split { ratio, .. }) = find(&mut t.root, &id) {
                        *ratio = value.clamp(50, 950)
                    }
                }
            }
            Rename(target, title) => match target {
                Target::Session(id) => {
                    if let Some(s) = self.sessions.iter_mut().find(|s| s.id == id) {
                        s.title = title
                    }
                }
                Target::Tab(id) => {
                    if let Some(t) = self.tabs().find(|t| t.id == id) {
                        t.title = title
                    }
                }
                Target::Pane(id) => {
                    for t in self.tabs() {
                        if let Some(Layout::Leaf(p)) = find(&mut t.root, &id) {
                            p.title = title;
                            break;
                        }
                    }
                }
            },
            Close {
                target, expected, ..
            } => {
                anyhow::ensure!(
                    target.terminals(&self.sessions).as_ref() == Some(&expected),
                    "Close cancelled · target changed"
                );
                self.close(&target);
            }
        }
        Ok(vec![Event::Tree(self.sessions.clone())])
    }
}
#[async_trait]
impl Backend for Demo {
    fn host(&self) -> Host {
        Host {
            id: "demo".into(),
            title: "Demo".into(),
            capabilities: Capabilities::all(),
        }
    }
    async fn run(
        mut self: Box<Self>,
        mut requests: Receiver<Request>,
        events: Sender<Event>,
    ) -> anyhow::Result<()> {
        self.session();
        events
            .send(Event::Connection(Connection::Connected))
            .await?;
        let (tx, mut rx) = mpsc::channel::<PtyOutput>(2);
        let mut pending = None::<(Sender<WriteJob>, Id, Vec<u8>)>;
        let mut boundary = None::<(Id, bool, tokio::sync::oneshot::Receiver<()>)>;
        loop {
            tokio::select! {
                biased;
                // Keep draining the PTY while a large paste is backpressured.
                // The foreground program may need to finish writing first.
                permit=async {pending.as_ref().unwrap().0.clone().reserve_owned().await},if pending.is_some()=>{
                    let (_,id,bytes)=pending.take().unwrap();
                    match permit {
                        Ok(permit)=>{
                            let ack = if matches!(bytes.as_slice(), b"\x1b[200~"|b"\x1b[201~") {
                                let (tx,rx)=tokio::sync::oneshot::channel();
                                boundary=Some((id,bytes==b"\x1b[200~",rx));
                                Some(tx)
                            } else {None};
                            permit.send((bytes,ack));
                        },
                        Err(_)=>events.send(Event::Error("Shell input closed".into())).await?,
                    }
                }
                result=async{(&mut boundary.as_mut().unwrap().2).await},if boundary.is_some()=>{
                    let (id,open,_)=boundary.take().unwrap();
                    if result.is_ok(){ events.send(Event::PasteBoundary(id,open)).await?; }
                    else {events.send(Event::Error("Paste interrupted".into())).await?;}
                }
                req=requests.recv(),if pending.is_none() && boundary.is_none()=>{
                    let Some(req)=req else{break};
                    use Request::*;
                    let req=match req {
                        FocusReport(id,on)=>Input(id,if on {b"\x1b[I"}else{b"\x1b[O"}.to_vec()),
                        other=>other,
                    };
                    if let Input(id,bytes)|Pointer(id,bytes)|AutomaticInput(id,bytes)=req {
                        let Some(shell)=self.shells.get(&id) else {
                            events.send(Event::Error("Program has ended".into())).await?;
                            continue;
                        };
                        pending=Some((shell.input.clone(),id,bytes));
                        continue;
                    }
                    let opening=match &req {
                        Attach(id,_)|Visibility(id,Some(_))=>Some(id.clone()),
                        _=>None,
                    };
                    let result=self.request(req,&tx);
                    let status=result.as_ref().map(|_|()).map_err(|e|e.to_string());
                    for event in result.unwrap_or_default() {events.send(event).await?}
                    if let Some(id)=opening {
                        events.send(Event::Attached(id,status)).await?;
                    } else if let Err(reason)=status {events.send(Event::Error(reason)).await?}
                }
                Some((id,bytes))=rx.recv()=>{
                    let Some(shell)=self.shells.get_mut(&id) else{continue};
                    if bytes.is_empty(){
                        self.close(&Target::Pane(id));
                        events.send(Event::Tree(self.sessions.clone())).await?;
                    }else{
                        const LIMIT:usize=1024*1024;
                        if shell.replay.len()+bytes.len()>LIMIT {shell.replay.drain(..LIMIT/2);}
                        shell.replay.extend_from_slice(&bytes);
                        if shell.attached{events.send(Event::Terminal(id,Output::Live(bytes))).await?}
                    }
                }
            }
        }
        Ok(())
    }
}
