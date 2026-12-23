use crate::{
    Client, Error, Result,
    wire::{self, Stream},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub type Labels = BTreeMap<String, String>;

#[derive(Debug, Deserialize)]
pub struct Hello {
    pub generation: u32,
    pub framed: bool,
    pub version: String,
    pub core: Value,
    #[serde(default)]
    pub methods: Vec<String>,
    #[serde(default)]
    pub features: Vec<String>,
}
impl Hello {
    pub fn supports(&self, feature: &str) -> bool {
        self.features.iter().any(|s| s == feature)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Status {
    pub state: String,
    pub title: String,
    pub msg: String,
    pub app: String,
    pub progress: Option<u8>,
    pub kind: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Foreground {
    pub pid: Option<u32>,
    pub name: String,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Terminal {
    pub address: String,
    pub state: String,
    pub cols: u16,
    pub rows: u16,
    pub name: Option<String>,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub reason: Option<String>,
    pub finished_ms: Option<u64>,
    pub foreground: Option<Foreground>,
    pub status: Option<Status>,
    pub status_ms: Option<u64>,
    #[serde(default)]
    pub records: BTreeMap<String, Status>,
    #[serde(default)]
    pub reported: bool,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub turn: u64,
    #[serde(default)]
    pub labels: Labels,
    #[serde(default)]
    pub keep: bool,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub created_ms: u64,
}

/// A kept terminal keeps created_ms across loss. Its child PID changes on
/// restart. During the grace period the record is live but has no child.
pub type Incarnation = (u64, Option<u32>);
impl Terminal {
    pub fn incarnation(&self) -> Option<Incarnation> {
        (self.state == "live" && self.pid.is_some()).then_some((self.created_ms, self.pid))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    Working,
    NeedsAttention,
    Done,
    Idle,
    UnknownSeen,
}

impl Terminal {
    pub fn agent(&self) -> Option<AgentState> {
        let mut agent = None;
        for status in self.status.iter().chain(self.records.values()) {
            match status.state.as_str() {
                "blocked" | "error" => return Some(AgentState::NeedsAttention),
                "working" => agent = Some(AgentState::Working),
                _ if agent.is_none() => {
                    agent = Some(
                        match self
                            .labels
                            .get("herdr.seen")
                            .and_then(|s| s.parse::<u64>().ok())
                        {
                            Some(n) if self.turn > n => AgentState::Done,
                            None if self.turn > 0 => AgentState::UnknownSeen,
                            _ => AgentState::Idle,
                        },
                    );
                }
                _ => {}
            }
        }
        agent
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Machine {
    pub name: String,
    pub state: String,
    pub host: String,
    pub id: String,
    pub version: String,
    pub target: String,
    pub why: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct List {
    pub terminals: Vec<Terminal>,
    #[serde(default)]
    pub hidden_finished: usize,
    #[serde(default)]
    pub machines: Vec<Machine>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Document {
    pub version: u64,
    pub value: Value,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Display {
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub cursor: Option<String>,
    pub cell: Option<[u32; 2]>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Run {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub name: Option<String>,
    pub on: Option<String>,
    pub size: Option<Size>,
    pub display: Option<Display>,
    pub keep: bool,
    pub labels: Labels,
}

#[derive(Clone, Debug, Serialize)]
pub struct Attach {
    pub terminal: String,
    pub cols: u16,
    pub rows: u16,
    pub history: usize,
    pub display: Display,
    pub observe: bool,
    pub resumed: bool,
}
impl Attach {
    pub fn new(terminal: impl Into<String>, cols: u16, rows: u16) -> Self {
        Self {
            terminal: terminal.into(),
            cols,
            rows,
            history: 0,
            display: Display::default(),
            observe: false,
            resumed: false,
        }
    }
}

impl Client {
    async fn rpc<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T> {
        Ok(serde_json::from_value(
            self.request(method, params, false).await?.value,
        )?)
    }
    async fn open<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<(T, Stream)> {
        let reply = self.request(method, params, true).await?;
        Ok((
            serde_json::from_value(reply.value)?,
            reply.stream.ok_or(Error::Protocol("missing channel"))?,
        ))
    }
    pub async fn get(&self, terminal: &str) -> Result<Terminal> {
        self.rpc("terminal.get", json!({"terminal":terminal})).await
    }
    pub async fn list(&self, all: bool) -> Result<List> {
        self.rpc("terminal.list", json!({"all":all})).await
    }
    pub async fn machines(&self) -> Result<Vec<Machine>> {
        #[derive(Deserialize)]
        struct Machines {
            machines: Vec<Machine>,
        }
        Ok(self
            .rpc::<Machines>("machine.list", json!({}))
            .await?
            .machines)
    }
    pub async fn run(&self, params: &Run) -> Result<Terminal> {
        self.rpc("terminal.run", serde_json::to_value(params)?)
            .await
    }
    pub async fn kill(&self, terminal: &str) -> Result<Terminal> {
        self.rpc("terminal.kill", json!({"terminal":terminal}))
            .await
    }
    /// Empty values remove labels.
    pub async fn labels(&self, terminal: &str, labels: &Labels) -> Result<Terminal> {
        self.rpc(
            "terminal.label",
            json!({"terminal":terminal,"labels":labels}),
        )
        .await
    }
    pub async fn doc_get(&self, name: &str) -> Result<Document> {
        self.rpc("doc.get", json!({"name":name})).await
    }
    /// Low-level opaque document CAS. Use the layout operations for herdr-app.
    pub async fn doc_set(&self, name: &str, value: &Value, version: u64) -> Result<u64> {
        if name == crate::LAYOUT {
            crate::Layout::project(value)?;
        }
        #[derive(Deserialize)]
        struct Written {
            version: u64,
        }
        Ok(self
            .rpc::<Written>(
                "doc.set",
                json!({"name":name,"value":value,"version":version}),
            )
            .await?
            .version)
    }
    pub async fn subscribe(&self) -> Result<(Snapshot, Events)> {
        let (snapshot, stream) = self.open("events.subscribe", json!({})).await?;
        Ok((
            snapshot,
            Events {
                client: self.clone(),
                stream,
                line: vec![],
                chunk: vec![],
                offset: 0,
            },
        ))
    }
    pub async fn attach(&self, params: &Attach) -> Result<Attachment> {
        #[derive(Deserialize)]
        struct Attached {
            terminal: Terminal,
            #[serde(default)]
            automatic_input: bool,
            #[serde(default)]
            size_control: bool,
            #[serde(default)]
            resize_notifications: bool,
        }
        let mut args = serde_json::to_value(params)?;
        let control = self.hello().supports("size_control");
        let resize = !control && params.observe && self.hello().supports("resize_notifications");
        if control {
            args["size_control"] = true.into();
        }
        if resize {
            args["resize_notifications"] = true.into();
        }
        let (info, stream) = self.open::<Attached>("terminal.attach", args).await?;
        Ok(Attachment {
            paint: Default::default(),
            stream,
            client: self.clone(),
            observer: params.observe,
            terminal: info.terminal,
            automatic_input: info.automatic_input && self.hello().supports("automatic_input"),
            size_control: info.size_control && control,
            resize_notifications: info.resize_notifications && resize,
        })
    }
}

#[derive(Debug, Deserialize)]
pub struct Snapshot {
    pub seq: u64,
    pub terminals: Vec<Terminal>,
}

#[derive(Debug, Deserialize)]
pub struct Change {
    pub seq: u64,
    #[serde(rename = "type")]
    pub kind: String,
    pub terminal: Option<String>,
    pub machine: Option<String>,
    #[serde(default)]
    pub data: Value,
}

#[derive(Debug)]
pub enum Event {
    Change(Change),
    Heartbeat(u64),
    Missed(Snapshot),
    Unknown(Value),
}

/// A complete event or terminal output from a shared framed connection.
pub enum Delivery<K> {
    Event(Event),
    Terminal(K, Output),
}

pub struct Events {
    stream: Stream,
    client: Client,
    line: Vec<u8>,
    chunk: Vec<u8>,
    offset: usize,
}
impl Events {
    /// Cancel-safe, including partial lines and multiple events in one frame.
    pub async fn recv(&mut self) -> Result<Event> {
        loop {
            if let Some(event) = self.recv_one().await? {
                return Ok(event);
            }
        }
    }

    /// Merge the subscription and attached terminals in connection arrival
    /// order. On older cores only the subscription carries size changes for
    /// a typing viewer. Events are ordered by the frame ending their line.
    /// Cancel-safe. Finish initial paints before switching to this reader.
    pub async fn recv_ordered<K>(
        &mut self,
        mut terminals: Vec<(K, &mut Attachment)>,
    ) -> Result<Delivery<K>> {
        if terminals
            .iter()
            .any(|(_, a)| !a.client.same_connection(&self.client))
        {
            return Err(Error::Protocol("unrelated subscription and attachment"));
        }
        loop {
            // A frame may contain several events. Consume its remaining
            // lines before looking at later frames on any channel.
            if self.offset == self.chunk.len() {
                let mut streams = Vec::with_capacity(1 + terminals.len());
                streams.push(&mut self.stream);
                streams.extend(terminals.iter_mut().map(|(_, a)| &mut a.stream));
                let i = Stream::earliest(&self.client, &mut streams).await?;
                if i > 0 {
                    if let Some(output) = terminals[i - 1].1.recv_one().await? {
                        return Ok(Delivery::Terminal(terminals.swap_remove(i - 1).0, output));
                    }
                    continue;
                }
            }
            if let Some(event) = self.recv_one().await? {
                return Ok(Delivery::Event(event));
            }
        }
    }

    async fn recv_one(&mut self) -> Result<Option<Event>> {
        if self.offset == self.chunk.len() {
            let (kind, data) = self.stream.recv(&self.client).await?;
            match kind {
                wire::CLOSE => return Err(Error::Disconnected),
                wire::DATA => {
                    self.chunk = data;
                    self.offset = 0;
                }
                _ => return Ok(None),
            }
        }
        let rest = &self.chunk[self.offset..];
        let newline = rest.iter().position(|&b| b == b'\n');
        let n = newline.unwrap_or(rest.len());
        if self.line.len() + n > wire::MAX {
            return Err(Error::Protocol("oversized event"));
        }
        self.line.extend_from_slice(&rest[..n]);
        self.offset += n;
        if newline.is_none() {
            return Ok(None);
        }
        self.offset += 1;
        let parsed = serde_json::from_slice::<Value>(&self.line);
        self.line.clear();
        let mut msg = parsed?;
        let params = msg.get_mut("params").map(Value::take).unwrap_or_default();
        Ok(Some(match msg["method"].as_str() {
            Some("event") => Event::Change(serde_json::from_value(params)?),
            Some("heartbeat") => Event::Heartbeat(serde_json::from_value(params["seq"].clone())?),
            Some("missed") => Event::Missed(serde_json::from_value(params)?),
            _ => {
                if msg.is_object() {
                    msg["params"] = params;
                }
                Event::Unknown(msg)
            }
        }))
    }
    pub async fn detach(self) -> Result<()> {
        self.stream.detach(&self.client).await
    }
}

#[derive(Debug, Deserialize)]
pub struct Exit {
    pub reason: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Debug)]
pub enum Output {
    Data(Vec<u8>),
    Resize(Size),
    SizeControl { size: Size, leader: bool },
    Closed(Option<Exit>),
}

pub struct Attachment {
    paint: crate::paint::Paint,
    stream: Stream,
    client: Client,
    observer: bool,
    pub terminal: Terminal,
    automatic_input: bool,
    size_control: bool,
    resize_notifications: bool,
}
impl Attachment {
    /// A CLOSE frame can be queued behind the terminal's final output.
    pub fn is_closed(&self) -> bool {
        self.stream.is_closed()
    }

    /// True when the channel is live and all received frames have been read.
    pub fn caught_up(&self) -> bool {
        self.stream.caught_up()
    }

    /// Best-effort initial batch for cores that don't preserve soft wraps.
    /// Consume this before recv_paint(). Size-control cores already include
    /// reflow information. Skip the extra request for observers.
    pub async fn initial_batch(&mut self) -> Result<Vec<Output>> {
        if self.size_control || self.observer || self.paint.done {
            return Ok(vec![]);
        }
        #[derive(Deserialize)]
        struct Screen {
            text: String,
            how: String,
            complete: bool,
        }
        let client = self.client.clone();
        let addr = self.terminal.address.clone();
        // Keep lines fixed at zero. Asking for history makes core send scroll
        // input to full-screen applications. A switch can occur between
        // attach and read, even when the original paint is on primary.
        let read = client.rpc::<Screen>("terminal.read", json!({"terminal":addr,"lines":0}));
        let mut bytes = Vec::new();
        let mut tail = None;
        let batch = async {
            while !self.paint.done && bytes.len() < 2 * 1024 * 1024 {
                match self.recv().await? {
                    Output::Data(data) => bytes.extend(data),
                    other => {
                        tail = Some(other);
                        break;
                    }
                }
            }
            Ok::<_, Error>(())
        };
        let result = tokio::time::timeout(std::time::Duration::from_millis(100), async {
            tokio::join!(batch, read)
        })
        .await;
        if let Ok((received, screen)) = result {
            received?;
            if self.paint.done
                && let Ok(s) = screen
                && s.how == "screen"
                && s.complete
            {
                crate::reflow::restore(&mut bytes, &s.text, self.terminal.cols, self.terminal.rows);
            }
        }
        let mut events = vec![];
        if !bytes.is_empty() {
            events.push(Output::Data(bytes));
        }
        events.extend(tail);
        Ok(events)
    }

    /// Read through core's initial mode restoration. Current versions finish
    /// with mode 9001. It is not a protocol delimiter, so return promptly on
    /// idle too. recv() still owns flow control for the original frame sizes.
    pub async fn recv_paint(&mut self) -> Result<Option<Output>> {
        if self.paint.done {
            return Ok(None);
        }
        match tokio::time::timeout(std::time::Duration::from_millis(180), self.recv()).await {
            Ok(result) => result.map(Some),
            Err(_) => {
                let tail = self.paint.finish(self.terminal.rows);
                Ok((!tail.is_empty()).then_some(Output::Data(tail)))
            }
        }
    }

    pub fn automatic_supported(&self) -> bool {
        self.automatic_input
    }
    pub fn size_control(&self) -> bool {
        self.size_control
    }
    pub fn resize_notifications(&self) -> bool {
        self.resize_notifications
    }
    /// Credit is returned on the next recv. Finish consuming the previous
    /// delivery first. Cancel-safe in tokio::select!.
    pub async fn recv(&mut self) -> Result<Output> {
        loop {
            if let Some(output) = self.recv_one().await? {
                return Ok(output);
            }
        }
    }

    async fn recv_one(&mut self) -> Result<Option<Output>> {
        let (kind, data) = self.stream.recv(&self.client).await?;
        match (kind, data.as_slice()) {
            (wire::DATA, _) => {
                let data = self.paint.filter(data, self.terminal.rows);
                if !data.is_empty() {
                    return Ok(Some(Output::Data(data)));
                }
            }
            (wire::CLOSE, []) => return Ok(Some(Output::Closed(None))),
            (wire::CLOSE, _) => {
                return Ok(Some(Output::Closed(Some(serde_json::from_slice(&data)?))));
            }
            (_, [a, b, c, d, tail @ ..]) => {
                let size = Size {
                    cols: u16::from_le_bytes([*a, *b]),
                    rows: u16::from_le_bytes([*c, *d]),
                };
                match (kind, tail) {
                    (wire::RESIZE, []) if self.resize_notifications => {
                        return Ok(Some(Output::Resize(size)));
                    }
                    (wire::CONTROL, [flags]) if self.size_control => {
                        return Ok(Some(Output::SizeControl {
                            size,
                            leader: flags & 1 != 0,
                        }));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(None)
    }
    async fn send(&self, kind: u8, data: Vec<u8>) -> Result<()> {
        if self.observer {
            return Err(Error::Protocol("read-only attachment"));
        }
        self.stream.send(&self.client, kind, data).await
    }
    pub async fn input(&self, bytes: &[u8]) -> Result<()> {
        self.send(wire::DATA, bytes.to_vec()).await
    }
    /// Terminal-generated replies use kind 6 when negotiated. Legacy
    /// paths require DATA and count this as human activity.
    pub async fn automatic_input(&self, bytes: &[u8]) -> Result<()> {
        self.send(
            if self.automatic_input {
                wire::AUTOMATIC
            } else {
                wire::DATA
            },
            bytes.to_vec(),
        )
        .await
    }
    pub async fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        if cols == 0 || rows == 0 {
            return Err(Error::Protocol("empty grid"));
        }
        self.send(
            wire::RESIZE,
            [cols.to_le_bytes(), rows.to_le_bytes()].concat(),
        )
        .await
    }
    pub async fn focus(&self, gained: bool) -> Result<()> {
        self.send(wire::FOCUS, vec![gained as u8]).await
    }
    /// Set the desired grid without taking control from another viewer.
    /// On a negotiated stream only the current leader's grid is applied.
    pub async fn prefer_size(&self, size: Size) -> Result<()> {
        if !self.size_control {
            return Err(Error::Protocol("size control unavailable"));
        }
        self.send(wire::FACTS, serde_json::to_vec(&json!({"size":size}))?)
            .await
    }
    pub async fn facts(&self, display: &Display) -> Result<()> {
        self.send(wire::FACTS, serde_json::to_vec(display)?).await
    }
    pub async fn detach(self) -> Result<()> {
        self.stream.detach(&self.client).await
    }
}
