use crate::{Error, Model, Result, Transport, model, transport::*};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    time::{Instant, sleep, timeout, timeout_at},
};
use tokio_tungstenite::tungstenite::Message;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    Connected {
        client_id: String,
        revision: u32,
        resumed: bool,
        generation: u64,
    },
    Reconnecting {
        reason: String,
    },
}

/// Normalized event. Session events expose their inner name and payload.
#[derive(Debug, Clone)]
pub struct Event {
    pub generation: u64,
    pub seq: u64,
    pub session_id: Option<String>,
    pub name: String,
    pub payload: Value,
}

#[derive(Debug, Deserialize)]
pub struct Response {
    pub seq: u64,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Clone)]
pub struct Client(Arc<Inner>);
struct Inner {
    transport: Arc<Transport>,
    route: watch::Receiver<Option<Rpc>>,
    model: watch::Receiver<Arc<Model>>,
    state: watch::Receiver<Connection>,
    events: broadcast::Sender<Arc<Event>>,
    _stop: oneshot::Sender<()>,
}
struct Publish {
    route: watch::Sender<Option<Rpc>>,
    model: watch::Sender<Arc<Model>>,
    state: watch::Sender<Connection>,
    events: broadcast::Sender<Arc<Event>>,
}
#[derive(Clone)]
pub(crate) struct Rpc {
    tx: mpsc::Sender<Call>,
    limit: usize,
}
struct Call {
    id: u64,
    independent: bool,
    guarded_session: Option<String>,
    wire: String,
    reply: oneshot::Sender<Result<Response>>,
}
impl Rpc {
    pub async fn call(&self, method: &str, payload: Value) -> Result<Response> {
        self.enqueue(method, payload, true, None).await
    }
    async fn enqueue(
        &self,
        method: &str,
        payload: Value,
        internal: bool,
        guarded_session: Option<String>,
    ) -> Result<Response> {
        // Rex replies out of order. Pipeline independent model reads,
        // never dependent writes (terminal.write is NOT an ordered RPC).
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let independent = matches!(
            method,
            "session.view"
                | "com.superlogical.terminal.title"
                | "com.superlogical.terminal.program_status"
                | "client.list"
                | "session.list_blocks"
                | "data.connect"
                | "block.close"
                | "session.focus_block"
                | "com.superlogical.terminal.resize"
                | "com.superlogical.terminal.set_theme"
        );
        let wire = serde_json::to_string(
            &json!({"type":"request","id":id.to_string(),"method":method,"payload":payload}),
        )?;
        if wire.len() > self.limit {
            return Err(Error::TooLarge);
        }
        let (reply, rx) = oneshot::channel();
        let call = Call {
            id,
            independent,
            guarded_session,
            wire,
            reply,
        };
        if internal {
            // A burst of caller input must not disconnect the model follower.
            self.tx.send(call).await.map_err(|_| Error::Disconnected)?;
        } else {
            self.tx.try_send(call).map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => Error::Busy,
                mpsc::error::TrySendError::Closed(_) => Error::Disconnected,
            })?;
        }
        timeout(DEADLINE, rx)
            .await?
            .map_err(|_| Error::Disconnected)?
    }
}

impl Client {
    /// Wait for the first complete model. After this, reconnects are automatic.
    pub async fn connect(transport: Transport) -> Result<Self> {
        Self::start(transport, true).await
    }

    /// Open one control generation. A caller managing its own reconnects
    /// must not send a queued edit or input to a later session by accident.
    pub async fn connect_once(transport: Transport) -> Result<Self> {
        Self::start(transport, false).await
    }

    async fn start(transport: Transport, reconnect: bool) -> Result<Self> {
        let transport = Arc::new(transport);
        let (route, r) = watch::channel(None);
        let (model, m) = watch::channel(Arc::default());
        let (state, s) = watch::channel(Connection::Reconnecting {
            reason: "connecting".into(),
        });
        let (events, _) = broadcast::channel(128);
        let (stop, mut stopped) = oneshot::channel();
        let client = Self(Arc::new(Inner {
            transport: transport.clone(),
            route: r,
            model: m,
            state: s,
            events: events.clone(),
            _stop: stop,
        }));
        let publish = Publish {
            route,
            model,
            state,
            events,
        };
        let (ready, rx) = oneshot::channel();
        tokio::spawn(async move {
            let mut token = None;
            let mut first = Some(ready);
            let mut delay = Duration::from_millis(100);
            let mut generation = 0;
            loop {
                generation += 1;
                let result = tokio::select! {
                    _=&mut stopped=>return,
                    r=timeout(DEADLINE,handshake(&transport,&mut token,generation))=>r.map_err(Error::from).and_then(|x|x)
                };
                let err = match result {
                    Ok((mut ws, info, limit)) => {
                        let (tx, mut requests) = mpsc::channel(32);
                        let rpc = Rpc { tx, limit };
                        let Connection::Connected { ref client_id, .. } = info else {
                            unreachable!()
                        };
                        let client_id = client_id.clone();
                        let events = publish.events.subscribe();
                        let follow = async {
                            let follower = model::Follower::load(&rpc).await?;
                            publish.model.send_replace(Arc::new(follower.model.clone()));
                            publish.route.send_replace(Some(rpc.clone()));
                            publish.state.send_replace(info);
                            delay = Duration::from_millis(100);
                            if let Some(done) = first.take() {
                                let _ = done.send(Ok(()));
                            }
                            follower.follow(&rpc, events, &publish.model).await
                        };
                        tokio::select! {
                            _=&mut stopped=>{
                                let _=timeout(Duration::from_secs(1),ws.close(None)).await;
                                return
                            },
                            err=drive(&mut ws,&mut requests,&publish.events,generation,&client_id)=>err,
                            err=follow=>err,
                        }
                    }
                    Err(e) => Err(e),
                };
                let reason = err.err().unwrap_or(Error::Disconnected);
                if let Some(done) = first.take() {
                    let _ = done.send(Err(reason));
                    return;
                }
                publish.route.send_replace(None);
                publish.state.send_replace(Connection::Reconnecting {
                    reason: reason.to_string(),
                });
                if !reconnect {
                    return;
                }
                tokio::select! {_=&mut stopped=>return,_=sleep(delay)=>()}
                delay = (delay * 2).min(Duration::from_secs(5));
            }
        });
        rx.await.map_err(|_| Error::Disconnected)??;
        Ok(client)
    }
    pub fn model(&self) -> watch::Receiver<Arc<Model>> {
        let mut rx = self.0.model.clone();
        rx.mark_unchanged();
        rx
    }
    pub fn connection(&self) -> watch::Receiver<Connection> {
        let mut rx = self.0.state.clone();
        rx.mark_unchanged();
        rx
    }
    /// A lagging subscriber receives Lagged and can read the current model.
    pub fn events(&self) -> broadcast::Receiver<Arc<Event>> {
        self.0.events.subscribe()
    }
    pub(crate) fn transport(&self) -> &Transport {
        &self.0.transport
    }
    /// Low-level Rex RPC for extensions. Errors on disconnect, never retries.
    pub async fn call(&self, method: &str, payload: Value) -> Result<Response> {
        let rpc = self.0.route.borrow().clone().ok_or(Error::Disconnected)?;
        rpc.enqueue(method, payload, false, None).await
    }
    pub(crate) async fn destroy_empty(&self, sid: &str) -> Result<()> {
        let rpc = self.0.route.borrow().clone().ok_or(Error::Disconnected)?;
        rpc.enqueue(
            "session.destroy",
            json!({"session_id":sid}),
            false,
            Some(sid.into()),
        )
        .await?;
        Ok(())
    }
}

async fn read_json(ws: &mut Socket) -> Result<Value> {
    let Message::Text(t) = receive(ws).await? else {
        return Err(Error::Protocol("expected text"));
    };
    Ok(serde_json::from_str(&t)?)
}
async fn handshake(
    transport: &Transport,
    token: &mut Option<String>,
    generation: u64,
) -> Result<(Socket, Connection, usize)> {
    let mut ws = transport.open(CONTROL).await?;
    let mut hello = json!({"type":"hello","api_revision":31,"api_min_revision":8,
        "client":{"kind":"app","name":"corral","platform":std::env::consts::OS,"version":env!("CARGO_PKG_VERSION")}});
    if let Some(t) = token.as_ref() {
        hello["reconnect_token"] = json!(t)
    }
    let wire = hello.to_string();
    if wire.len() >= 512 {
        return Err(Error::TooLarge);
    }
    ws.send(Message::text(wire)).await?;
    let w = read_json(&mut ws).await?;
    let revision = w["api_revision"]
        .as_u64()
        .filter(|n| (8..=31).contains(n))
        .ok_or(Error::Protocol("unsupported API revision"))?;
    if w["type"] != "welcome" || w["protocol"] != CONTROL {
        return Err(Error::Protocol("invalid control welcome"));
    }
    *token = w["client"]["reconnect_token"].as_str().map(str::to_owned);
    let limit = w["limits"]["max_message_bytes"]
        .as_u64()
        .filter(|&n| n >= 65536)
        .ok_or(Error::Protocol("invalid message limit"))?;
    let state = Connection::Connected {
        revision: revision as u32,
        generation,
        client_id: w["client"]["id"].as_str().unwrap_or_default().into(),
        resumed: w["client"]["resumed"] == true,
    };
    Ok((ws, state, limit.min(LIMIT as u64) as usize))
}

async fn drive(
    ws: &mut Socket,
    requests: &mut mpsc::Receiver<Call>,
    events: &broadcast::Sender<Arc<Event>>,
    generation: u64,
    client_id: &str,
) -> Result<()> {
    // Observe the control feed directly. A model follower may still be
    // processing an older revision while the final request waits to write.
    let mut recent = BTreeMap::<String, Instant>::new();
    let mut gap = None;
    const RECENT: Duration = Duration::from_secs(60);
    let mut pending = BTreeMap::new();
    let mut serial = None;
    let mut last_seq = 0;
    // Check the control socket even when there are no RPCs. Inbound traffic
    // (including pong) proves liveness, but cannot extend an RPC deadline.
    const IDLE: Duration = Duration::from_secs(5);
    const GRACE: Duration = Duration::from_secs(6);
    let mut idle = Instant::now() + IDLE;
    let mut probing = false;
    loop {
        let expires: Option<Instant> = pending.values().map(|(expiry, _)| *expiry).min();
        let deadline = expires.map_or(idle, |rpc| rpc.min(idle));
        let msg = tokio::select! {
            call=requests.recv(), if serial.is_none() && pending.len() < 32=>{
                let call=call.ok_or(Error::Disconnected)?;
                if call.reply.is_closed(){continue}
                if let Some(sid) = &call.guarded_session {
                    let reason = if recent.get(sid).is_some_and(|time|time.elapsed()<RECENT) {
                        Some(Error::SessionShared)
                    } else if gap.is_some_and(|time:Instant|time.elapsed()<RECENT) {
                        Some(Error::SessionUncertain)
                    } else { None };
                    if let Some(error) = reason {
                        let _=call.reply.send(Err(error));
                        continue;
                    }
                }
                let write_deadline=if probing {idle} else {idle+GRACE};
                timeout_at(write_deadline,ws.send(Message::text(call.wire))).await??;
                if !call.independent {serial=Some(call.id);}
                pending.insert(call.id,(Instant::now()+DEADLINE,call.reply));
                continue
            },
            _=tokio::time::sleep_until(deadline)=>{
                if probing || expires==Some(deadline) { return Err(Error::Timeout) }
                probing=true;
                idle=Instant::now()+GRACE;
                timeout_at(idle,ws.send(Message::Ping(Default::default()))).await??;
                continue
            },
            msg=ws.next()=>msg.ok_or(Error::Disconnected)??,
        };
        probing = false;
        idle = Instant::now() + IDLE;
        let msg: Value = match msg {
            Message::Text(text) => serde_json::from_str(&text)?,
            Message::Pong(_) => continue,
            Message::Ping(_) => {
                timeout(GRACE, ws.flush()).await??;
                continue;
            }
            Message::Close(Some(frame)) => {
                return Err(Error::Closed(frame.code.into(), frame.reason.to_string()));
            }
            Message::Close(None) => return Err(Error::Disconnected),
            _ => return Err(Error::Protocol("expected text")),
        };
        match msg["type"].as_str() {
            Some("response") => {
                let id = msg["id"]
                    .as_str()
                    .and_then(|v| v.parse::<u64>().ok())
                    .ok_or(Error::Protocol("invalid response id"))?;
                let (_, reply) = pending
                    .remove(&id)
                    .ok_or(Error::Protocol("unsolicited response"))?;
                if serial == Some(id) {
                    serial = None;
                }
                let error = &msg["error"];
                let result = if error.is_null() {
                    Ok(serde_json::from_value(msg)?)
                } else {
                    Err(Error::Server {
                        code: error["code"].as_str().unwrap_or_default().into(),
                        message: error["message"].as_str().unwrap_or_default().into(),
                        status: error["status"].as_u64().unwrap_or_default() as u16,
                    })
                };
                let _ = reply.send(result);
            }
            Some("event") => {
                let seq = msg["seq"]
                    .as_u64()
                    .ok_or(Error::Protocol("missing event seq"))?;
                if seq <= last_seq {
                    continue;
                }
                let mut event = &msg["payload"];
                let mut session_id = None;
                if event["type"] == "session_event" {
                    session_id = event["payload"]["session_id"].as_str().map(str::to_owned);
                    event = &event["payload"]["event"];
                }
                let name = if seq != last_seq + 1 {
                    "event_dropped"
                } else {
                    event["type"].as_str().unwrap_or_default()
                };
                last_seq = seq;
                if name == "event_dropped" {
                    gap = Some(Instant::now());
                } else if matches!(name, "client_connected" | "client_disconnected")
                    && let Some(sid) = &session_id
                    && event["payload"]["client_id"] != client_id
                {
                    recent.retain(|_, at| at.elapsed() < RECENT);
                    recent.insert(sid.clone(), Instant::now());
                }
                let _ = events.send(Arc::new(Event {
                    seq,
                    generation,
                    name: name.into(),
                    session_id,
                    payload: event["payload"].clone(),
                }));
            }
            _ => return Err(Error::Protocol("unexpected control message")),
        }
    }
}
