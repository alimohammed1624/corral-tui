use crate::{Error, Hello, Result};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::Child,
    sync::{Mutex, broadcast, mpsc, oneshot},
    task::AbortHandle,
    time::timeout,
};

pub(crate) const MAX: usize = 16 << 20;
const WINDOW: usize = 256 << 10;
pub(crate) const DATA: u8 = 0;
const CREDIT: u8 = 1;
pub(crate) const CLOSE: u8 = 2;
pub(crate) const RESIZE: u8 = 3;
pub(crate) const FOCUS: u8 = 4;
pub(crate) const FACTS: u8 = 5;
pub(crate) const AUTOMATIC: u8 = 6;
pub(crate) const CONTROL: u8 = 7;

struct Frame {
    channel: u32,
    kind: u8,
    data: Vec<u8>,
}

impl Frame {
    async fn read(r: &mut (impl AsyncRead + Unpin)) -> Result<Self> {
        let channel = r.read_u32_le().await?;
        let kind = r.read_u8().await?;
        let len = r.read_u32_le().await? as usize;
        if len > MAX {
            return Err(Error::Protocol("oversized frame"));
        }
        let mut data = vec![0; len];
        r.read_exact(&mut data).await?;
        Ok(Self {
            channel,
            kind,
            data,
        })
    }

    async fn write(self, w: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        w.write_u32_le(self.channel).await?;
        w.write_u8(self.kind).await?;
        w.write_u32_le(self.data.len() as u32).await?;
        w.write_all(&self.data).await?;
        w.flush().await?;
        Ok(())
    }
}

fn response(mut msg: Value) -> Result<Value> {
    if let Some(err) = msg.get("error") {
        let data = &err["data"];
        return Err(Error::Rpc {
            code: err["code"].as_i64().unwrap_or_default(),
            kind: data["kind"].as_str().unwrap_or_default().into(),
            message: err["message"].as_str().unwrap_or_default().into(),
            hint: data["hint"].as_str().unwrap_or_default().into(),
        });
    }
    msg.get_mut("result")
        .map(Value::take)
        .ok_or(Error::Protocol("missing result"))
}

pub(crate) struct Response {
    pub value: Value,
    pub stream: Option<Stream>,
}

// Mirror only evidence relevant to a pending removal. The UI may be
// behind the RPC replies or waiting on an edit, so observe at ingress
// and check again in the writer, after any outbound queue delay.
#[derive(Clone)]
enum Activity {
    Layout(u64),
    Terminal(String),
    Missed,
}

impl Activity {
    fn parse(line: &[u8]) -> Option<Self> {
        let Ok(msg) = serde_json::from_slice::<Value>(line) else {
            return Some(Self::Missed);
        };
        let p = &msg["params"];
        match (msg["method"].as_str(), p["type"].as_str()) {
            (Some("event"), Some("doc"))
                if p["machine"].is_null() && p["data"]["name"] == crate::LAYOUT =>
            {
                Some(Self::Layout(
                    p["data"]["version"].as_u64().unwrap_or(u64::MAX),
                ))
            }
            (Some("event"), Some("size" | "restarted" | "created" | "lost" | "removed")) => {
                Some(Self::Terminal(p["terminal"].as_str()?.into()))
            }
            (Some("missed"), _) => Some(Self::Missed),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Watch(Arc<StdMutex<Observations>>);
struct Observations {
    events: broadcast::Receiver<Activity>,
    active: HashSet<String>,
    version: u64,
    missed: bool,
}
struct Stop {
    watch: Watch,
    address: String,
    version: u64,
}
impl Stop {
    fn check(&self) -> Result<()> {
        use broadcast::error::TryRecvError;
        let mut seen = self.watch.0.lock().map_err(|_| Error::Disconnected)?;
        loop {
            match seen.events.try_recv() {
                Ok(Activity::Layout(v)) => seen.version = seen.version.max(v),
                Ok(Activity::Terminal(address)) => {
                    seen.active.insert(address);
                }
                Err(TryRecvError::Empty) => break,
                _ => {
                    seen.missed = true;
                    break;
                }
            }
        }
        if seen.missed || seen.version > self.version || seen.active.contains(&self.address) {
            return Err(Error::Kept(self.address.clone()));
        }
        Ok(())
    }
}

struct Pending {
    subscription: bool,
    stop: Option<Stop>,
    reply: oneshot::Sender<Result<Response>>,
    close: Option<mpsc::OwnedPermit<u32>>,
}

// One position per uninterrupted run on a channel. In particular a size
// event on the subscription must split old-grid and new-grid PTY data.
type Inbox = Arc<StdMutex<VecDeque<(u64, Frame)>>>;

struct Route {
    subscription: bool,
    address: Option<String>,
    inbox: Inbox,
    ready: mpsc::Sender<()>,
    credit: usize,
}

impl Route {
    fn enqueue(&self, position: u64, frame: Frame) -> Result<()> {
        let mut queue = self.inbox.lock().map_err(|_| Error::Disconnected)?;
        // A full window may be fragmented into 262144 one-byte frames.
        // Coalesce only adjacent DATA so display markers stay in order.
        if frame.kind == DATA
            && let Some((at, last)) = queue.back_mut()
            && *at == position
            && last.kind == DATA
        {
            last.data.extend(frame.data);
        } else {
            if queue.len() >= 4096 {
                return Err(Error::Protocol("excessive display markers"));
            }
            queue.push_back((position, frame));
        }
        // A single wake covers all queued frames.
        let _ = self.ready.try_send(());
        Ok(())
    }
}

struct Routes {
    activity: broadcast::Sender<Activity>,
    position: u64,
    last_channel: u32,
    calls: HashMap<u64, Pending>,
    streams: HashMap<u32, Route>,
}

impl Routes {
    fn receive(&mut self, frame: Frame) -> Result<()> {
        let id = frame.channel;
        if id == 0 {
            if frame.kind != DATA {
                return Ok(());
            }
            let msg: Value = serde_json::from_slice(&frame.data)?;
            let Some(pending) = msg["id"].as_u64().and_then(|i| self.calls.remove(&i)) else {
                return Ok(());
            };
            let result = response(msg).and_then(|value| {
                // Install the channel before reading another byte. The first
                // paint can be in the same socket read as the attach result.
                let stream = if let Some(close) = pending.close {
                    let channel = value["channel"]
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|&n| n != 0)
                        .ok_or(Error::Protocol("invalid stream channel"))?;
                    if self.streams.contains_key(&channel) {
                        return Err(Error::Protocol("duplicate channel"));
                    }
                    let (ready, rx) = mpsc::channel(1);
                    let inbox = Inbox::default();
                    self.streams.insert(
                        channel,
                        Route {
                            subscription: pending.subscription,
                            address: value["terminal"]["address"].as_str().map(str::to_owned),
                            inbox: inbox.clone(),
                            ready,
                            credit: WINDOW,
                        },
                    );
                    Some(Stream {
                        channel,
                        inbox,
                        rx,
                        close: Some(close),
                        consumed: 0,
                    })
                } else {
                    None
                };
                Ok(Response { value, stream })
            });
            // A cancelled caller drops the stream here, scheduling CLOSE.
            let _ = pending.reply.send(result);
            return Ok(());
        }
        let Some(route) = self.streams.get_mut(&id) else {
            return Ok(());
        };
        match frame.kind {
            DATA if !frame.data.is_empty() => {
                route.credit = route
                    .credit
                    .checked_sub(frame.data.len())
                    .ok_or(Error::Protocol("stream exceeded credit"))?;
            }
            RESIZE if frame.data.len() == 4 => {}
            CONTROL if frame.data.len() == 5 => {}
            CLOSE if frame.data.len() <= 65536 => {}
            RESIZE | CONTROL | CLOSE => return Err(Error::Protocol("invalid control payload")),
            _ => return Ok(()),
        }
        if self.activity.receiver_count() > 0 {
            if route.subscription && frame.kind == DATA {
                // Partial lines, malformed events and lost subscription
                // credit are inconclusive. Err on the side of keeping it.
                for line in frame.data.split_inclusive(|b| *b == b'\n') {
                    if let Some(signal) = Activity::parse(line) {
                        let _ = self.activity.send(signal);
                    }
                }
            } else if route.subscription && frame.kind == CLOSE {
                let _ = self.activity.send(Activity::Missed);
            } else if matches!(frame.kind, RESIZE | CONTROL)
                && let Some(addr) = &route.address
            {
                // A change of leader can arrive even at the same size.
                let _ = self.activity.send(Activity::Terminal(addr.clone()));
            }
        }
        let closed = frame.kind == CLOSE;
        if id != self.last_channel {
            self.position += 1;
            self.last_channel = id;
        }
        route.enqueue(self.position, frame)?;
        if closed || route.ready.is_closed() {
            self.streams.remove(&id);
        }
        Ok(())
    }
}

struct Message {
    frame: Frame,
    call: Option<(u64, Pending)>,
    written: Option<oneshot::Sender<()>>,
}

async fn writer(
    mut w: impl AsyncWrite + Unpin,
    routes: &Mutex<Routes>,
    mut messages: mpsc::Receiver<Message>,
    mut closes: mpsc::Receiver<u32>,
) -> Result<()> {
    loop {
        let msg = tokio::select! {
            Some(id) = closes.recv() => Message {
                frame: Frame {channel:id,kind:CLOSE,data:vec![]}, call:None,written:None,
            },
            msg = messages.recv() => msg.ok_or(Error::Disconnected)?,
        };
        {
            let mut routes = routes.lock().await;
            if let Some((id, pending)) = msg.call {
                if let Some(stop) = &pending.stop
                    && let Err(error) = stop.check()
                {
                    let _ = pending.reply.send(Err(error));
                    continue;
                }
                if routes.calls.len() >= 64 {
                    let _ = pending
                        .reply
                        .send(Err(Error::Protocol("too many pending calls")));
                    continue;
                }
                routes.calls.insert(id, pending);
            }
            let channel = msg.frame.channel;
            if msg.frame.kind == CLOSE {
                routes.streams.remove(&channel);
            } else if msg.frame.kind == CREDIT
                && let Some(route) = routes.streams.get_mut(&channel)
            {
                let bytes = msg
                    .frame
                    .data
                    .as_slice()
                    .try_into()
                    .map_err(|_| Error::Protocol("invalid credit"))?;
                route.credit += u32::from_le_bytes(bytes) as usize;
            }
        }
        msg.frame.write(&mut w).await?;
        if let Some(ack) = msg.written {
            let _ = ack.send(());
        }
    }
}

async fn reader(mut r: impl AsyncRead + Unpin, routes: &Mutex<Routes>) -> Result<()> {
    loop {
        let frame = Frame::read(&mut r).await?;
        routes.lock().await.receive(frame)?;
    }
}

struct Connection {
    activity: broadcast::Sender<Activity>,
    _stderr: Option<crate::transport::Diagnostic>,
    hello: Hello,
    messages: mpsc::Sender<Message>,
    closes: mpsc::Sender<u32>,
    next: std::sync::atomic::AtomicU64,
    task: AbortHandle,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A cloneable connection. No background reconnect or replay of mutations.
#[derive(Clone)]
pub struct Client(Arc<Connection>);

impl Client {
    pub(crate) async fn start(
        r: impl AsyncRead + Unpin + Send + 'static,
        mut w: impl AsyncWrite + Unpin + Send + 'static,
        child: Option<Child>,
    ) -> Result<Self> {
        let mut r = BufReader::new(r);
        let hello = json!({"jsonrpc":"2.0","method":"hello","id":0,
            "params":{"generation":1,"framed":true}});
        w.write_all(&serde_json::to_vec(&hello)?).await?;
        w.write_all(b"\n").await?;
        w.flush().await?;
        let mut line = vec![];
        (&mut r)
            .take(MAX as u64 + 1)
            .read_until(b'\n', &mut line)
            .await?;
        if !line.ends_with(b"\n") {
            return Err(Error::Protocol("truncated or oversized hello"));
        }
        let answer: Value = serde_json::from_slice(&line)?;
        if answer["id"] != 0 {
            return Err(Error::Protocol("unexpected hello reply"));
        }
        let hello: Hello = serde_json::from_value(response(answer)?)?;
        if hello.generation != 1 || !hello.framed {
            return Err(Error::Protocol("incompatible core"));
        }
        let (messages, rx) = mpsc::channel(32);
        let (closes, close_rx) = mpsc::channel(128);
        let activity = broadcast::channel(256).0;
        let routes = Mutex::new(Routes {
            activity: activity.clone(),
            position: 0,
            last_channel: 0,
            calls: HashMap::new(),
            streams: HashMap::new(),
        });
        let task = tokio::spawn(async move {
            let _child = child;
            tokio::select! {
                _ = reader(r,&routes) => {},
                _ = writer(w,&routes,rx,close_rx) => {},
            }
        })
        .abort_handle();
        Ok(Self(Arc::new(Connection {
            activity,
            _stderr: None,
            hello,
            messages,
            closes,
            task,
            next: 1.into(),
        })))
    }

    pub(crate) fn keep_stderr(&mut self, stderr: crate::transport::Diagnostic) {
        Arc::get_mut(&mut self.0).expect("new client")._stderr = Some(stderr);
    }

    pub(crate) fn same_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn hello(&self) -> &Hello {
        &self.0.hello
    }

    pub(crate) fn watch_removal(&self) -> Watch {
        Watch(Arc::new(StdMutex::new(Observations {
            events: self.0.activity.subscribe(),
            active: HashSet::new(),
            version: 0,
            missed: false,
        })))
    }

    pub(crate) async fn stop_unplaced(
        &self,
        address: &str,
        version: u64,
        watch: Watch,
    ) -> Result<()> {
        let stop = Stop {
            address: address.into(),
            version,
            watch,
        };
        self.issue(
            "terminal.kill",
            json!({"terminal":address}),
            false,
            Some(stop),
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
        stream: bool,
    ) -> Result<Response> {
        self.issue(method, params, stream, None).await
    }

    async fn issue(
        &self,
        method: &str,
        params: Value,
        stream: bool,
        stop: Option<Stop>,
    ) -> Result<Response> {
        let id = self
            .0
            .next
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let data =
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        if data.len() > MAX {
            return Err(Error::Protocol("request too large"));
        }
        // Guarantee even a dropped/cancelled stream can enqueue CLOSE without
        // blocking, regardless of the outbound data queue.
        let close = if stream {
            Some(
                self.0
                    .closes
                    .clone()
                    .try_reserve_owned()
                    .map_err(|e| match e {
                        mpsc::error::TrySendError::Full(_) => {
                            Error::Protocol("stream limit reached")
                        }
                        mpsc::error::TrySendError::Closed(_) => Error::Disconnected,
                    })?,
            )
        } else {
            None
        };
        let (reply, rx) = oneshot::channel();
        let msg = Message {
            frame: Frame {
                channel: 0,
                kind: DATA,
                data,
            },
            call: Some((
                id,
                Pending {
                    reply,
                    close,
                    subscription: method == "events.subscribe",
                    stop,
                },
            )),
            written: None,
        };
        timeout(Duration::from_secs(30), async {
            self.0
                .messages
                .send(msg)
                .await
                .map_err(|_| Error::Disconnected)?;
            rx.await.map_err(|_| Error::Disconnected)?
        })
        .await
        .map_err(|_| Error::Timeout)?
    }

    async fn send(&self, channel: u32, kind: u8, data: Vec<u8>) -> Result<()> {
        if data.len() > MAX {
            return Err(Error::Protocol("payload too large"));
        }
        let (tx, rx) = oneshot::channel();
        self.0
            .messages
            .send(Message {
                frame: Frame {
                    channel,
                    kind,
                    data,
                },
                call: None,
                written: Some(tx),
            })
            .await
            .map_err(|_| Error::Disconnected)?;
        rx.await.map_err(|_| Error::Disconnected)
    }
}

pub(crate) struct Stream {
    channel: u32,
    inbox: Inbox,
    rx: mpsc::Receiver<()>,
    close: Option<mpsc::OwnedPermit<u32>>,
    consumed: u32,
}

impl Stream {
    pub fn is_closed(&self) -> bool {
        self.rx.is_closed()
    }

    pub fn caught_up(&self) -> bool {
        !self.is_closed() && self.inbox.lock().is_ok_and(|q| q.is_empty())
    }

    // Credit the previous delivery on the next poll. No await between taking
    // a frame and handing it to the caller, so select! cannot lose output.
    async fn credit(&mut self, client: &Client) {
        if self.consumed != 0 {
            let frame = Frame {
                channel: self.channel,
                kind: CREDIT,
                data: self.consumed.to_le_bytes().to_vec(),
            };
            let _ = client
                .0
                .messages
                .send(Message {
                    frame,
                    call: None,
                    written: None,
                })
                .await;
            self.consumed = 0;
        }
    }

    /// Wait for any queue, then find the earliest frame. The single reader
    /// has already enqueued every earlier arrival before waking that queue.
    /// Checking again after wake avoids races with the first scan.
    pub async fn earliest(client: &Client, streams: &mut [&mut Self]) -> Result<usize> {
        use std::task::Poll;
        for stream in streams.iter_mut() {
            stream.credit(client).await;
        }
        std::future::poll_fn(|cx| {
            for stream in streams.iter_mut() {
                loop {
                    if !stream
                        .inbox
                        .lock()
                        .map_err(|_| Error::Disconnected)?
                        .is_empty()
                    {
                        return Poll::Ready(Ok(()));
                    }
                    match stream.rx.poll_recv(cx) {
                        Poll::Ready(Some(())) => continue,
                        Poll::Ready(None) => return Poll::Ready(Err(Error::Disconnected)),
                        Poll::Pending => break,
                    }
                }
            }
            Poll::Pending
        })
        .await?;
        let mut first = None;
        for (i, stream) in streams.iter().enumerate() {
            let queue = stream.inbox.lock().map_err(|_| Error::Disconnected)?;
            if let Some(&(position, _)) = queue.front() {
                first = Some(first.map_or((position, i), |p| std::cmp::min(p, (position, i))));
            }
        }
        Ok(first.expect("only the receiver removes frames").1)
    }

    pub async fn recv(&mut self, client: &Client) -> Result<(u8, Vec<u8>)> {
        self.credit(client).await;
        let f = loop {
            if let Some((_, frame)) = self
                .inbox
                .lock()
                .map_err(|_| Error::Disconnected)?
                .pop_front()
            {
                break frame;
            }
            self.rx.recv().await.ok_or(Error::Disconnected)?;
        };
        if f.kind == DATA {
            self.consumed = f.data.len() as u32;
        }
        if f.kind == CLOSE {
            self.close = None;
        }
        Ok((f.kind, f.data))
    }

    pub async fn send(&self, client: &Client, kind: u8, data: Vec<u8>) -> Result<()> {
        // CLOSE can be behind the last paint in the inbox. The route has
        // already gone away, so do not report a successful input write.
        if matches!(kind, DATA | FOCUS) && self.rx.is_closed() {
            return Err(Error::Protocol("terminal stream closed"));
        }
        if self.close.is_none() {
            return Err(Error::Disconnected);
        }
        client.send(self.channel, kind, data).await
    }

    pub async fn detach(mut self, client: &Client) -> Result<()> {
        if self.close.is_some() {
            self.send(client, CLOSE, vec![]).await?;
            self.close = None;
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(permit) = self.close.take() {
            permit.send(self.channel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Attach, Event, Output, Size};
    use tokio::io::{DuplexStream, duplex, split};

    async fn mock(features: Value) -> (Client, DuplexStream) {
        let (client, mut peer) = duplex(4096);
        let (r, w) = split(client);
        let reply = json!({"id":0,"result":{"framed":true,"generation":1,"version":"0.1.23","features":features,"core":{},"future":true}});
        peer.write_all(format!("{reply}\n").as_bytes())
            .await
            .unwrap();
        let c = Client::start(r, w, None).await.unwrap();
        while peer.read_u8().await.unwrap() != b'\n' {}
        (c, peer)
    }
    async fn send(peer: &mut DuplexStream, channel: u32, kind: u8, data: &[u8]) {
        Frame {
            channel,
            kind,
            data: data.into(),
        }
        .write(peer)
        .await
        .unwrap();
    }
    async fn reply(peer: &mut DuplexStream, id: u64, result: Value) {
        send(
            peer,
            0,
            DATA,
            json!({"id":id,"result":result}).to_string().as_bytes(),
        )
        .await;
    }

    #[tokio::test]
    async fn append_reuses_its_child_and_only_rolls_back_unplaced_incarnations() {
        for case in ["success", "exhausted", "shared", "replaced"] {
            let (c, mut peer) = mock(json!([])).await;
            let edit = async {
                c.edit()
                    .await?
                    .create_tab("s", "mine", crate::Run::default())
                    .await
            };
            tokio::pin!(edit);
            let (mut runs, mut writes, mut kills) = (0, 0, 0);
            let mut tab = None;
            let child = json!({"address":"t1","state":"live","pid":123,"created_ms":456,"cols":80,"rows":24});
            let result = loop {
                let frame = tokio::select! {
                    result = &mut edit => break result,
                    frame = Frame::read(&mut peer) => frame.unwrap(),
                };
                let call: Value = serde_json::from_slice(&frame.data).unwrap();
                let id = call["id"].as_u64().unwrap();
                let response = match call["method"].as_str().unwrap() {
                    "doc.get" => {
                        let addr = if writes == 8 && case == "shared" {
                            "t1"
                        } else {
                            "t99"
                        };
                        json!({"version":writes,"value":{"spaces":[{"id":"s","name":format!("rev{writes}"),
                            "tabs":[{"id":"guest","root":{"id":"other","type":"block","content":{"terminal":addr},"extra":writes}}]}]}})
                    }
                    "terminal.run" => {
                        runs += 1;
                        child.clone()
                    }
                    "doc.set" => {
                        let params = &call["params"];
                        assert_eq!(params["version"], writes);
                        let space = &params["value"]["spaces"][0];
                        assert_eq!(space["name"], format!("rev{writes}"));
                        let tabs = &space["tabs"];
                        assert_eq!(tabs[0]["root"]["extra"], writes);
                        assert_eq!(tabs[1]["root"]["children"][0]["content"]["terminal"], "t1");
                        assert_eq!(tab.get_or_insert(tabs[1].clone()), &tabs[1]);
                        writes += 1;
                        if case == "success" && writes == 6 {
                            json!({"version":writes})
                        } else {
                            let err = json!({"id":id, "error":{"data":{"kind":"conflict"}}});
                            send(&mut peer, 0, DATA, err.to_string().as_bytes()).await;
                            continue;
                        }
                    }
                    "terminal.list" => json!({"terminals":[child]}),
                    "terminal.get" => {
                        let mut current = child.clone();
                        if case == "replaced" {
                            current["pid"] = 789.into();
                        }
                        current
                    }
                    "terminal.kill" => {
                        assert_eq!(call["params"]["terminal"], "t1");
                        kills += 1;
                        child.clone()
                    }
                    method => panic!("unexpected {method}"),
                };
                reply(&mut peer, id, response).await;
            };
            assert_eq!(runs, 1);
            assert_eq!(writes, if case == "success" { 6 } else { 8 });
            assert_eq!(kills, i32::from(case == "exhausted"));
            assert_eq!(result.is_ok(), case == "success", "{result:?}");
        }
    }

    // Simulate even the same address and channel being recycled on the
    // same connection. CLOSE invalidates the old sender before the UI can
    // drain its last paint. Only the new attachment can write to the peer.
    #[tokio::test]
    async fn reused_address_and_channel_do_not_revive_an_old_attachment() {
        let (client, mut peer) = mock(json!([])).await;
        let opts = Attach::new("t1", 80, 24);
        let mut panes = vec![];
        for id in 1..=2 {
            let (a, ()) = tokio::join!(client.attach(&opts), async {
                Frame::read(&mut peer).await.unwrap();
                reply(
                    &mut peer,
                    id,
                    json!({"channel":9,"terminal":{
                        "address":"t1","state":"live","pid":id,"keep":false,"cols":80,"rows":24
                    }}),
                )
                .await;
            });
            panes.push(a.unwrap());
            if id == 1 {
                send(&mut peer, 9, DATA, b"last paint").await;
                send(&mut peer, 9, CLOSE, b"").await;
            }
        }
        assert!(panes[0].is_closed());
        assert!(panes[0].input(b"old").await.is_err());
        assert!(panes[0].focus(true).await.is_err());
        panes[1].input(b"new").await.unwrap();
        let frame = Frame::read(&mut peer).await.unwrap();
        assert_eq!(
            (frame.channel, frame.kind, frame.data),
            (9, DATA, b"new".to_vec())
        );
    }

    #[tokio::test]
    async fn queued_layout_change_vetoes_a_stop_after_a_stale_read() {
        let (c, mut peer) = mock(json!([])).await;
        let (result, ()) = tokio::join!(c.subscribe(), async {
            Frame::read(&mut peer).await.unwrap();
            reply(&mut peer, 1, json!({"channel":4,"seq":0,"terminals":[]})).await;
        });
        let (_, _events) = result.unwrap();
        let watch = c.watch_removal();
        // A concurrent edit was committed after doc.get ran but before
        // its response arrived. The main subscription is still unread.
        let (doc, ()) = tokio::join!(c.doc_get(crate::LAYOUT), async {
            Frame::read(&mut peer).await.unwrap();
            let change = json!({"method":"event","params":{"seq":1,"type":"doc",
                "data":{"name":crate::LAYOUT,"version":6}}});
            send(&mut peer, 4, DATA, format!("{change}\n").as_bytes()).await;
            reply(&mut peer, 2, json!({"version":5,"value":null})).await;
        });
        let version = doc.unwrap().version;
        tokio::select! {
            result = c.stop_unplaced("t1", version, watch) => assert!(matches!(result, Err(Error::Kept(_)))),
            _ = Frame::read(&mut peer) => panic!("a stale stop reached the wire"),
        }
    }

    #[tokio::test]
    async fn legacy_size_events_split_queued_terminal_bytes_in_wire_order() {
        use crate::Delivery;
        let (c, mut peer) = mock(json!([])).await;
        let (result, ()) = tokio::join!(c.subscribe(), async {
            Frame::read(&mut peer).await.unwrap();
            reply(&mut peer, 1, json!({"channel":4,"seq":0,"terminals":[]})).await;
        });
        let (_, mut events) = result.unwrap();
        let opts = Attach::new("t1", 80, 24);
        let (attachment, ()) = tokio::join!(c.attach(&opts), async {
            Frame::read(&mut peer).await.unwrap();
            reply(
                &mut peer,
                2,
                json!({"channel":9,"terminal":{"address":"t1","state":"live","cols":80,"rows":24}}),
            )
            .await;
        });
        let mut a = attachment.unwrap();
        // A cancelled partial event must not hold up the next PTY frame.
        send(&mut peer, 4, DATA, b"{\"meth").await;
        assert!(
            timeout(
                Duration::from_millis(10),
                events.recv_ordered(vec![(1, &mut a)])
            )
            .await
            .is_err()
        );
        send(&mut peer, 9, DATA, b"old").await;
        send(&mut peer, 4, DATA, b"od\":\"heartbeat\",\"params\":{\"seq\":0}}\n{\"method\":\"event\",\"params\":{\"seq\":1,\"type\":\"size\",\"terminal\":\"t1\",\"data\":{\"cols\":42,\"rows\":11}}}\n").await;
        send(&mut peer, 9, DATA, b"new").await;
        send(
            &mut peer,
            4,
            DATA,
            b"{\"method\":\"event\",\"params\":{\"seq\":2,\"type\":\"size\"}}\n",
        )
        .await;
        send(&mut peer, 9, DATA, b"last").await;
        send(&mut peer, 9, CLOSE, b"").await;
        // Force a backlog so racing two independent recv futures would be wrong.
        timeout(Duration::from_secs(1), async {
            while !a.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut seen = Vec::new();
        loop {
            match events.recv_ordered(vec![(1, &mut a)]).await.unwrap() {
                Delivery::Terminal(1, Output::Data(bytes)) => {
                    seen.push(String::from_utf8(bytes).unwrap())
                }
                Delivery::Terminal(1, Output::Closed(_)) => break,
                Delivery::Event(Event::Heartbeat(0)) => seen.push("heartbeat".into()),
                Delivery::Event(Event::Change(e)) => seen.push(format!("{}{}", e.kind, e.seq)),
                _ => panic!("unexpected delivery"),
            }
        }
        assert_eq!(seen, ["old", "heartbeat", "size1", "new", "size2", "last"]);
    }

    #[tokio::test]
    async fn ordered_notices_and_feature_gates() {
        for (features, confirm) in [
            (json!(["size_control", "automatic_input"]), true),
            (json!(["size_control", "automatic_input"]), false),
            (json!([]), true),
        ] {
            let enabled = confirm && features.as_array().unwrap().len() == 2;
            let (c, mut peer) = mock(features).await;
            let opts = Attach::new("t1", 80, 24);
            let (attachment, ()) = tokio::join!(c.attach(&opts), async {
                let f = Frame::read(&mut peer).await.unwrap();
                let msg: Value = serde_json::from_slice(&f.data).unwrap();
                assert_eq!(
                    msg["params"]["size_control"] == true,
                    c.hello().supports("size_control")
                );
                reply(&mut peer,1,json!({"channel":9,"terminal":{"address":"t1","state":"live","cols":80,"rows":24},"automatic_input":confirm,"size_control":confirm})).await;
                send(&mut peer, 9, 99, b"unknown").await;
                send(&mut peer, 9, CONTROL, &[80, 0, 24, 0, 1]).await;
                send(&mut peer, 9, DATA, b"paint").await;
            });
            let mut a = attachment.unwrap();
            if enabled {
                assert!(matches!(
                    a.recv().await.unwrap(),
                    Output::SizeControl {
                        size: Size { cols: 80, rows: 24 },
                        leader: true
                    }
                ));
            }
            assert!(matches!(a.recv().await.unwrap(),Output::Data(bytes) if bytes==b"paint"));
            a.automatic_input(b"reply").await.unwrap();
            assert_eq!(
                Frame::read(&mut peer).await.unwrap().kind,
                if enabled { AUTOMATIC } else { DATA }
            );
            let (_, ()) = tokio::join!(a.recv(), async {
                let credit = Frame::read(&mut peer).await.unwrap();
                assert_eq!(credit.kind, CREDIT);
                assert_eq!(credit.data, 5_u32.to_le_bytes());
                send(&mut peer, 9, CLOSE, b"").await;
            });
        }
    }

    #[tokio::test]
    async fn initial_paint_without_end_marker_returns_on_idle_and_credits_wire_bytes() {
        let (c, mut peer) = mock(json!([])).await;
        let opts = Attach::new("t1", 80, 3);
        let bytes=b"\x18\x1b[!p\x1b[?2026l\x1b[?9l\x1b[?1000l\x1b[?9001lfoo\x1b[0m\r\n\n\n\n\x1b[H\x1b[2J\x1b[3g\x1b[?2004h";
        let (attachment, ()) = tokio::join!(c.attach(&opts), async {
            Frame::read(&mut peer).await.unwrap();
            reply(
                &mut peer,
                1,
                json!({"channel":9,"terminal":{"address":"t1","state":"live","cols":80,"rows":3}}),
            )
            .await;
            send(&mut peer, 9, DATA, bytes).await;
        });
        let mut a = attachment.unwrap();
        assert!(
            matches!(a.recv_paint().await.unwrap(),Some(Output::Data(v)) if v.len()==bytes.len()-1 && v.ends_with(b"\x1b[?2004h"))
        );
        assert!(
            timeout(Duration::from_secs(1), a.recv_paint())
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        let credit = Frame::read(&mut peer).await.unwrap();
        assert_eq!(credit.kind, CREDIT);
        assert_eq!(credit.data, (bytes.len() as u32).to_le_bytes());
        send(&mut peer, 9, DATA, bytes).await;
        assert!(matches!(a.recv().await.unwrap(),Output::Data(v) if v==bytes));
    }

    #[tokio::test]
    async fn fragmented_reflow_uses_zero_history_and_original_credit() {
        for action in ["match", "timeout", "changed", "error"] {
            let (c, mut peer) = mock(json!([])).await;
            let params = Attach::new("t1", 4, 2);
            let (stream, ()) = tokio::join!(c.attach(&params), async {
                Frame::read(&mut peer).await.unwrap();
                reply(&mut peer,1,json!({"channel":9,"terminal":{"address":"t1","state":"live","cols":4,"rows":2}})).await;
            });
            let mut stream = stream.unwrap();
            let parts = [
                b"\x18\x1b[!p\x1b[?2026l\x1b[?9l\x1b[?1000l\x1b[H\x1b[2J\x1b[3g\x1b[Habcd\r"
                    .as_slice(),
                b"\ne\x1b[2;2H\x1b[?9001",
                b"lLIVE\r\nTAIL",
            ];
            let (batch, ()) = tokio::join!(stream.initial_batch(), async {
                let request = Frame::read(&mut peer).await.unwrap();
                let call: Value = serde_json::from_slice(&request.data).unwrap();
                assert_eq!(call["method"], "terminal.read");
                assert_eq!(call["params"], json!({"terminal":"t1","lines":0}));
                match action {
                    "timeout"=>{},
                    "error"=>send(&mut peer,0,DATA,br#"{"id":2,"error":{"message":"unsupported"}}"#).await,
                    _=>reply(&mut peer,2,json!({"text":if action=="match" {"abcde"} else {"abcdX"},"how":"screen","complete":true})).await,
                }
                for (i, part) in parts.iter().enumerate() {
                    send(&mut peer, 9, DATA, part).await;
                    if i < 2 {
                        let credit = Frame::read(&mut peer).await.unwrap();
                        assert_eq!(credit.kind, CREDIT);
                        assert_eq!(credit.data, (part.len() as u32).to_le_bytes());
                    }
                }
            });
            let mut original = String::from_utf8(parts.concat()).unwrap();
            if action == "match" {
                original = original.replace("abcd\r\ne", "abcde");
            }
            assert!(
                matches!(batch.unwrap().as_slice(),[Output::Data(data)] if data==original.as_bytes())
            );
            assert!(stream.recv_paint().await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn cancelled_open_closes_late_channel() {
        let (c, mut peer) = mock(json!([])).await;
        tokio::select! {
            _=c.subscribe()=>panic!("premature reply"),
            _=Frame::read(&mut peer)=>{}
        }
        reply(&mut peer, 1, json!({"channel":3,"seq":0,"terminals":[]})).await;
        let close = Frame::read(&mut peer).await.unwrap();
        assert_eq!((close.channel, close.kind), (3, CLOSE));
    }

    #[tokio::test]
    async fn unknown_events_and_partial_lines() {
        let (c, mut peer) = mock(json!([])).await;
        let (result, ()) = tokio::join!(c.subscribe(), async {
            Frame::read(&mut peer).await.unwrap();
            reply(&mut peer, 1, json!({"channel":4,"seq":0,"terminals":[]})).await;
            send(&mut peer, 4, DATA, b"{\"meth").await;
            send(&mut peer,4,DATA,b"od\":\"future\"}\n{\"method\":\"event\",\"params\":{\"seq\":1,\"type\":\"future\"}}\nmalformed\n").await;
        });
        let (_, mut events) = result.unwrap();
        assert!(matches!(events.recv().await.unwrap(), Event::Unknown(_)));
        assert!(matches!(events.recv().await.unwrap(),Event::Change(e) if e.kind=="future"));
        assert!(events.recv().await.is_err());
    }

    #[tokio::test]
    async fn malformed_and_oversized_frames_fail_closed() {
        let (c, mut peer) = mock(json!([])).await;
        let (result, ()) = tokio::join!(c.list(false), async {
            Frame::read(&mut peer).await.unwrap();
            peer.write_all(&[0, 0, 0, 0, 0, 255, 255, 255, 255])
                .await
                .unwrap();
        });
        assert!(result.is_err());
        let (c, mut peer) = mock(json!([])).await;
        let (result, ()) = tokio::join!(c.subscribe(), async {
            Frame::read(&mut peer).await.unwrap();
            reply(&mut peer, 1, json!({"channel":0,"seq":0,"terminals":[]})).await;
        });
        assert!(result.is_err());
    }
}
