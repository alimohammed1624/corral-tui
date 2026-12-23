use crate::{Client, Error, Result, Size, Snapshot, snapshot::Framer, transport::*};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::SinkExt;
use memchr::{memchr, memmem};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc},
    time::{Instant, sleep, timeout},
};
use tokio_tungstenite::tungstenite::{
    Message,
    protocol::{CloseFrame, frame::coding::CloseCode},
};

#[derive(Debug, Deserialize, serde::Serialize)]
pub struct Theme {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub foreground: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    #[serde(default, deserialize_with = "crate::model::nullable")]
    pub palette: Vec<String>,
}

#[derive(Debug)]
pub enum TerminalEvent {
    /// Replace the emulator, including scrollback. Also used after a refused resume.
    Snapshot(Snapshot),
    Output(Vec<u8>),
    Resize(Size),
    Theme(Theme),
    ChildExited(i32),
    Reconnecting,
    /// No reset needed. The offset includes snapshot bytes and Rex messages.
    Resumed {
        offset: u64,
    },
}

pub struct Terminal {
    rx: mpsc::Receiver<Result<TerminalEvent>>,
    reconnect: mpsc::Sender<()>,
    interruptions: Arc<AtomicU64>,
    early_close: Arc<AtomicBool>,
    observed: u64,
    recovering: bool,
}
impl Terminal {
    /// Cancellation safe. None means the stream is closed.
    pub async fn recv(&mut self) -> Option<Result<TerminalEvent>> {
        let event = self.rx.recv().await?;
        match &event {
            Ok(TerminalEvent::Reconnecting) => {
                self.observed += 1;
                self.recovering = true;
            }
            Ok(TerminalEvent::Snapshot(_) | TerminalEvent::Resumed { .. }) => {
                self.recovering = false
            }
            _ => {}
        }
        Some(event)
    }
    /// True if ChildExited came from control after Rex closed the data
    /// stream without an exit marker. Its final output may be incomplete.
    pub fn early_close(&self) -> bool {
        self.early_close.load(Ordering::Acquire)
    }

    /// No already received terminal events remain for the consumer to paint.
    pub fn caught_up(&self) -> bool {
        self.rx.is_empty() && !self.interrupted()
    }

    /// The worker can lose a socket while an unrelated control RPC is
    /// in flight. Block writes even before the consumer drains its backlog.
    pub fn interrupted(&self) -> bool {
        self.rx.is_closed()
            || self.recovering
            || self.observed != self.interruptions.load(Ordering::Acquire)
    }
    /// Drop the underlying connection and resume at the next unread byte.
    pub async fn reconnect(&self) -> Result<()> {
        self.reconnect
            .send(())
            .await
            .map_err(|_| Error::Disconnected)
    }
}

impl Client {
    /// Attaches the session without requesting ownership. The first successful
    /// screen update is a Snapshot. The worker stops when Terminal is dropped.
    pub async fn terminal(&self, sid: &str, bid: &str) -> Result<Terminal> {
        self.attach(sid).await?;
        self.terminal_attached(sid, bid).await
    }

    /// Open another block in an already attached session. The session must
    /// remain attached to this same connection throughout the handshake.
    pub async fn terminal_attached(&self, sid: &str, bid: &str) -> Result<Terminal> {
        let mut events = self.events();
        let generation = match *self.connection().borrow() {
            crate::Connection::Connected { generation, .. } => generation,
            _ => return Err(Error::Disconnected),
        };
        let mut data = Data::start_attached(self, sid, bid).await?;
        let (tx, rx) = mpsc::channel(16);
        let (reconnect, mut reset) = mpsc::channel(1);
        let (client, sid, bid) = (self.clone(), sid.to_owned(), bid.to_owned());
        let interruptions = Arc::new(AtomicU64::new(0));
        let losses = interruptions.clone();
        let early_close = Arc::new(AtomicBool::new(false));
        let incomplete = early_close.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                _=tx.closed()=>Ok(()),
                r=data.run(&client,&sid,&bid,&tx,&mut reset,&losses)=>r
            };
            losses.fetch_add(1, Ordering::Release);
            if let Err(Error::Closed(4000, _)) = result {
                // The two sockets can deliver in either order. Check control
                // only after all bytes up to the final close have been sent.
                let exit = control_exit(&mut events, generation, &sid, &bid);
                if let Ok(Some(code)) = timeout(Duration::from_secs(1), exit).await {
                    incomplete.store(true, Ordering::Release);
                    let _ = send(&tx, TerminalEvent::ChildExited(code)).await;
                }
            } else if let Err(e) = result {
                let _ = tx.send(Err(e)).await;
            }
            if let Some(mut ws) = data.ws {
                let _ = timeout(
                    Duration::from_secs(1),
                    ws.close(Some(CloseFrame {
                        code: CloseCode::Normal,
                        reason: "".into(),
                    })),
                )
                .await;
            }
        });
        Ok(Terminal {
            rx,
            reconnect,
            interruptions,
            early_close,
            observed: 0,
            recovering: false,
        })
    }
}

// The control feed is already subscribed. An explicit close can have
// block_closed without child_exited. Never infer a status in that case.
async fn control_exit(
    events: &mut broadcast::Receiver<Arc<crate::Event>>,
    generation: u64,
    sid: &str,
    bid: &str,
) -> Option<i32> {
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return None,
        };
        if event.generation != generation {
            return None;
        }
        if event.session_id.as_deref() != Some(sid) || event.payload["block_id"] != bid {
            continue;
        }
        match event.name.as_str() {
            "block_event" if event.payload["name"] == "child_exited" => {
                return event.payload["payload"]["exit_code"]
                    .as_i64()?
                    .try_into()
                    .ok();
            }
            "block_closed" => return None,
            _ => {}
        }
    }
}

struct Data {
    ws: Option<Socket>,
    token: [u8; 16],
    nonce: u64,
    retention: Duration,
    offset: u64,
    framer: Option<Framer>,
    filter: Filter,
}
async fn binary(ws: &mut Socket) -> Result<tokio_tungstenite::tungstenite::Bytes> {
    match receive(ws).await? {
        Message::Binary(b) if !b.is_empty() => Ok(b),
        _ => Err(Error::Protocol("expected binary data")),
    }
}
impl Data {
    async fn start(c: &Client, sid: &str, bid: &str) -> Result<Self> {
        c.attach(sid).await?;
        Self::start_attached(c, sid, bid).await
    }
    async fn start_attached(c: &Client, sid: &str, bid: &str) -> Result<Self> {
        // Upgrade the data WebSocket while fetching its one-use ticket.
        // The HELLO can be sent only after both operations succeed.
        let (r, ws) = timeout(DEADLINE, async {
            tokio::try_join!(
                c.call(
                    "data.connect",
                    json!({
                        "session_id":sid, "block_id":bid,
                        "data_ref_id":"terminal", "subprotocol":DATA
                    }),
                ),
                c.transport().open(DATA)
            )
        })
        .await??;
        let ticket = r.payload["ticket"]
            .as_str()
            .ok_or(Error::Protocol("no data ticket"))?;
        let mut hello = vec![1];
        URL_SAFE_NO_PAD
            .decode_vec(ticket, &mut hello)
            .map_err(|_| Error::Protocol("invalid data ticket"))?;
        if hello.len() != 17 {
            return Err(Error::Protocol("invalid ticket length"));
        }
        timeout(DEADLINE, Self::open(ws, hello)).await?
    }
    async fn open(mut ws: Socket, hello: Vec<u8>) -> Result<Self> {
        ws.send(Message::binary(hello)).await?;
        let b = binary(&mut ws).await?;
        if let [0x82, reason] = b.as_ref() {
            return Err(Error::Rejected(*reason));
        }
        let bad = Error::Protocol("invalid data welcome");
        if b.len() != 32 || b[0] != 0x81 || b[17..20] != [0; 3] {
            return Err(bad);
        }
        let mut token = [0; 16];
        token.copy_from_slice(&b[1..17]);
        let retention =
            Duration::from_millis(u32::from_le_bytes([b[20], b[21], b[22], b[23]]) as u64);
        let mut raw = [0; 8];
        raw.copy_from_slice(&b[24..]);
        let nonce = u64::from_le_bytes(raw);
        if nonce == 0 {
            return Err(bad);
        }
        Ok(Self {
            ws: Some(ws),
            token,
            nonce,
            retention,
            offset: 0,
            framer: Some(Framer::default()),
            filter: Filter::new(nonce),
        })
    }
    async fn resume(&mut self, c: &Client) -> Result<()> {
        let mut hello = vec![2];
        hello.extend(self.token);
        hello.extend(self.offset.to_le_bytes());
        let mut next = timeout(DEADLINE, async {
            Self::open(c.transport().open(DATA).await?, hello).await
        })
        .await??;
        if next.nonce != self.nonce {
            return Err(Error::Protocol("changed nonce on data resume"));
        }
        self.token = next.token;
        self.retention = next.retention;
        self.ws = next.ws.take();
        Ok(())
    }
    async fn recover(
        &mut self,
        c: &Client,
        sid: &str,
        bid: &str,
        mut fresh: bool,
    ) -> Result<Option<TerminalEvent>> {
        self.ws = None;
        let start = Instant::now();
        let mut delay = Duration::from_millis(100);
        loop {
            sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(4));
            if start.elapsed() >= self.retention {
                fresh = true;
            }
            let attempt = if fresh {
                match Self::start(c, sid, bid).await {
                    Ok(new) => {
                        *self = new;
                        return Ok(None);
                    }
                    Err(e) => e,
                }
            } else {
                match self.resume(c).await {
                    Ok(()) => {
                        return Ok(Some(TerminalEvent::Resumed {
                            offset: self.offset,
                        }));
                    }
                    Err(Error::Rejected(_)) => {
                        fresh = true;
                        continue;
                    }
                    Err(e) => e,
                }
            };
            match attempt {
                Error::Disconnected
                | Error::Timeout
                | Error::Io(_)
                | Error::WebSocket(_)
                | Error::Busy => continue,
                e => return Err(e),
            }
        }
    }
    async fn run(
        &mut self,
        c: &Client,
        sid: &str,
        bid: &str,
        tx: &mpsc::Sender<Result<TerminalEvent>>,
        reset: &mut mpsc::Receiver<()>,
        losses: &AtomicU64,
    ) -> Result<()> {
        let mut exited = false;
        loop {
            let ws = self.ws.as_mut().ok_or(Error::Disconnected)?;
            let result = tokio::select! {
                _=reset.recv()=>Err(Error::Disconnected),
                result=binary(ws)=>result,
            };
            let chunk = match result {
                Ok(chunk) => chunk,
                Err(closed @ Error::Closed(1000 | 4000, _)) => {
                    if !self.filter.buf.is_empty() {
                        send(
                            tx,
                            TerminalEvent::Output(std::mem::take(&mut self.filter.buf)),
                        )
                        .await?
                    }
                    if !exited && matches!(closed, Error::Closed(4000, _)) {
                        return Err(closed);
                    }
                    return Ok(());
                }
                Err(e @ Error::Closed(1002 | 1008 | 1011, _)) | Err(e @ Error::Protocol(_)) => {
                    return Err(e);
                }
                Err(e) => {
                    losses.fetch_add(1, Ordering::Release);
                    send(tx, TerminalEvent::Reconnecting).await?;
                    if let Some(event) = self
                        .recover(c, sid, bid, matches!(e, Error::Closed(1013, _)))
                        .await?
                        && self.framer.is_none()
                    {
                        // A resumed partial snapshot is still unpainted.
                        send(tx, event).await?
                    }
                    continue;
                }
            };
            self.offset = self
                .offset
                .checked_add(chunk.len() as u64)
                .ok_or(Error::TooLarge)?;
            let rest;
            let live = if let Some(framer) = &mut self.framer {
                let Some((bytes, tail)) = framer.push(&chunk)? else {
                    continue;
                };
                self.framer = None;
                let snapshot = tokio::task::spawn_blocking(move || Snapshot::decode(&bytes))
                    .await
                    .map_err(|_| Error::Protocol("snapshot task stopped"))??;
                send(tx, TerminalEvent::Snapshot(snapshot)).await?;
                rest = tail;
                &rest[..]
            } else {
                &chunk[..]
            };
            for event in self.filter.push(live)? {
                if matches!(event, TerminalEvent::ChildExited(_)) {
                    exited = true;
                    losses.fetch_add(1, Ordering::Release);
                }
                send(tx, event).await?
            }
        }
    }
}
async fn send(tx: &mpsc::Sender<Result<TerminalEvent>>, event: TerminalEvent) -> Result<()> {
    tx.send(Ok(event)).await.map_err(|_| Error::Disconnected)
}

/// Keep only an incomplete nonce prefix or message between frames. Unrelated
/// APCs (including Kitty graphics) and wrong nonces remain byte-for-byte intact.
struct Filter {
    prefix: Vec<u8>,
    buf: Vec<u8>,
    scanned: usize,
}
impl Filter {
    fn new(nonce: u64) -> Self {
        Self {
            prefix: format!("\x1b_rex1;{nonce};").into_bytes(),
            buf: Vec::new(),
            scanned: 0,
        }
    }
    fn push(&mut self, bytes: &[u8]) -> Result<VecDeque<TerminalEvent>> {
        self.buf.extend_from_slice(bytes);
        let mut events = VecDeque::new();
        let mut start = 0;
        let mut cursor = 0;
        while let Some(n) = memchr(27, &self.buf[cursor..]) {
            cursor += n;
            let tail = &self.buf[cursor..];
            if tail.len() < self.prefix.len() && self.prefix.starts_with(tail) {
                break;
            }
            if !tail.starts_with(&self.prefix) {
                cursor += 1;
                continue;
            }
            let json = &tail[self.prefix.len()..];
            let Some(end) =
                memmem::find(&json[self.scanned..], b"\x1b\\").map(|n| n + self.scanned)
            else {
                if json.len() > 65536 {
                    return Err(Error::TooLarge);
                }
                self.scanned = json.len().saturating_sub(1);
                break;
            };
            self.scanned = 0;
            if end > 65536 {
                return Err(Error::TooLarge);
            }
            if cursor > start {
                events.push_back(TerminalEvent::Output(self.buf[start..cursor].to_vec()));
            }
            let data: Value = serde_json::from_slice(&json[..end])?;
            match data["type"].as_str() {
                Some("resize") => {
                    events.push_back(TerminalEvent::Resize(serde_json::from_value(data)?))
                }
                Some("theme") => {
                    events.push_back(TerminalEvent::Theme(serde_json::from_value(data)?))
                }
                Some("child_exited") => events.push_back(TerminalEvent::ChildExited(
                    serde_json::from_value(data["exit_code"].clone())?,
                )),
                _ => (),
            }
            cursor += self.prefix.len() + end + 2;
            start = cursor;
        }
        if cursor == self.buf.len() || memchr(27, &self.buf[cursor..]).is_none() {
            cursor = self.buf.len();
        }
        if cursor > start {
            events.push_back(TerminalEvent::Output(self.buf[start..cursor].to_vec()));
        }
        self.buf.drain(..cursor);
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exit_fallback_only_matches_the_same_block_and_generation() {
        for (generation, kind, expected) in [
            (1, "block_event", Some(7)),
            (2, "block_event", None),
            (1, "block_closed", None),
        ] {
            let (tx, mut rx) = broadcast::channel(8);
            for (sid, bid, code) in [("other", "b", 1), ("s", "other", 2), ("s", "b", 7)] {
                tx.send(Arc::new(crate::Event {
                    generation,
                    seq: 1,
                    name: kind.into(),
                    session_id: Some(sid.into()),
                    payload: json!({
                        "block_id": bid,
                        "name": "child_exited",
                        "payload": { "exit_code": code }
                    }),
                }))
                .unwrap();
            }
            drop(tx);
            assert_eq!(control_exit(&mut rx, 1, "s", "b").await, expected);
        }
    }

    #[test]
    fn fragmented_control_preserves_other_apcs() {
        let plain = b"abc\x1b_Gx=y;data\x1b\\\x1b_rex1;99;{}\x1b\\";
        let resize = b"\x1b_rex1;123;{\"type\":\"resize\",\"cols\":80,\"rows\":30}\x1b\\";
        let future = b"\x1b_rex1;123;{\"type\":\"unknown\"}\x1b\\";
        let all = [plain.as_slice(), resize, future, b"hello"].concat();
        for step in 1..=all.len() {
            let mut filter = Filter::new(123);
            let mut result = Vec::new();
            for chunk in all.chunks(step) {
                for event in filter.push(chunk).unwrap() {
                    match event {
                        TerminalEvent::Output(v) => result.extend(v),
                        TerminalEvent::Resize(Size {
                            columns: 80,
                            rows: 30,
                            ..
                        }) => result.extend(b"RESIZE"),
                        _ => panic!("unexpected event"),
                    }
                }
            }
            assert_eq!(result, [plain.as_slice(), b"RESIZEhello"].concat());
        }
    }
    #[test]
    fn bounded_incomplete_message() {
        let mut filter = Filter::new(1);
        filter.push(b"\x1b_rex1;1;").unwrap();
        filter.push(&[b'a'; 65536]).unwrap();
        assert!(matches!(filter.push(b"b"), Err(Error::TooLarge)));
    }
}
