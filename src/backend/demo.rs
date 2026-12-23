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

type Written = (Id, usize, Option<bool>, bool);
type WriteJob = (Vec<u8>, Sender<Written>);

struct Shell {
    child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    input: mpsc::Sender<WriteJob>,
    pending: usize,
    bytes: usize,
    blocked: bool,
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
        let owner = id.clone();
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
        let (input, mut rx) = mpsc::channel::<WriteJob>(INPUT_REQUESTS);
        thread::spawn(move || {
            while let Some((bytes, tx)) = rx.blocking_recv() {
                let boundary = match bytes.as_slice() {
                    b"\x1b[200~" => Some(true),
                    b"\x1b[201~" => Some(false),
                    _ => None,
                };
                let ok = writer.write_all(&bytes).is_ok();
                if tx
                    .blocking_send((owner.clone(), bytes.len(), boundary, ok))
                    .is_err()
                    || !ok
                {
                    break;
                }
            }
        });
        Ok(Self {
            master: pair.master,
            child,
            input,
            pending: 0,
            bytes: 0,
            blocked: false,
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
            Creation::Tab(id, _) => {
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
            Paste(..) => anyhow::bail!("Native paste unavailable"),
            FocusReport(..) | Input(..) | Pointer(..) | AutomaticInput(..) => {
                unreachable!("handled asynchronously")
            }
            Visibility(_, None) | DividerSpans(_) => return Ok(vec![]),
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
            RenameTab(id, title, _) => return self.request(Rename(Target::Tab(id), title), output),
            Rename(target, title) => match target {
                Target::Session(id) => {
                    if let Some((n, s)) = self
                        .sessions
                        .iter_mut()
                        .enumerate()
                        .find(|(_, s)| s.id == id)
                    {
                        s.title = if title.is_empty() {
                            format!("local {}", n + 1)
                        } else {
                            title
                        }
                    }
                }
                Target::Tab(id) => {
                    if let Some(t) = self.tabs().find(|t| t.id == id) {
                        t.title = if title.is_empty() {
                            "shell".into()
                        } else {
                            title
                        }
                    }
                }
                Target::Pane(id) => {
                    for t in self.tabs() {
                        if let Some(Layout::Leaf(p)) = find(&mut t.root, &id) {
                            p.title = if title.is_empty() {
                                "bash".into()
                            } else {
                                title
                            };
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
        let (written, mut completed) = mpsc::channel::<Written>(256);
        let mut draining = false;
        loop {
            if draining && self.shells.values().all(|s| s.pending == 0) {
                break;
            }
            tokio::select! {
                Some((id,n,boundary,ok))=completed.recv()=>{
                    let Some(shell)=self.shells.get_mut(&id) else {continue};
                    shell.pending-=1;
                    shell.bytes-=n;
                    if !ok {
                        events.send(Event::InputRejected(id.clone(),"Shell input closed".into())).await?;
                    }else if let Some(open)=boundary {
                        events.send(Event::PasteBoundary(id.clone(),open)).await?;
                    }else if draining {
                        events.send(Event::DeliveryProgress).await?;
                    }
                    if shell.blocked && shell.pending<INPUT_REQUESTS/4 && shell.bytes<INPUT_BYTES/4 {
                        shell.blocked=false;
                        events.send(Event::InputBlocked(id,false)).await?;
                    }
                }
                req=requests.recv(),if !draining=>{
                    let Some(req)=req else{draining=true;continue};
                    use Request::*;
                    let req=match req {
                        FocusReport(id,on)=>Input(id,if on {b"\x1b[I"}else{b"\x1b[O"}.to_vec()),
                        other=>other,
                    };
                    if let Input(id,bytes)|Pointer(id,bytes)|AutomaticInput(id,bytes)=req {
                        let Some(shell)=self.shells.get_mut(&id) else {
                            events.send(Event::Error("Program has ended".into())).await?;
                            continue;
                        };
                        let n=bytes.len();
                        if shell.pending == INPUT_REQUESTS || n > INPUT_BYTES-shell.bytes ||
                            shell.input.try_send((bytes,written.clone())).is_err(){
                            events.send(Event::InputRejected(id,"Shell input full or closed".into())).await?;
                            continue;
                        }
                        shell.pending+=1;
                        shell.bytes+=n;
                        if !shell.blocked && (shell.pending>=INPUT_REQUESTS/2 || shell.bytes>=INPUT_BYTES/2) {
                            shell.blocked=true;
                            events.send(Event::InputBlocked(id,true)).await?;
                        }
                        continue;
                    }
                    let opening=match &req {
                        Attach(id,_)|Visibility(id,Some(_))=>Some(id.clone()),
                        _=>None,
                    };
                    let closing=match &req {Close{token,..}=>Some(*token),_=>None};
                    let result=self.request(req,&tx);
                    let status=result.as_ref().map(|_|()).map_err(|e|e.to_string());
                    for event in result.unwrap_or_default() {events.send(event).await?}
                    if let Some(token)=closing {
                        events.send(Event::Closed(token,status)).await?;
                    } else if let Some(id)=opening {
                        events.send(Event::Attached(id,status)).await?;
                    } else if let Err(reason)=status {events.send(Event::Error(reason)).await?}
                }
                Some((id,bytes))=rx.recv()=>{
                    let Some(shell)=self.shells.get_mut(&id) else{continue};
                    if bytes.is_empty(){
                        if shell.child.try_wait().is_ok_and(|s| s.is_some_and(|s| s.signal().is_none())) {
                            events.send(Event::ProgramExited(id.clone())).await?;
                        }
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
