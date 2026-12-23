use super::*;
use anyhow::Result;
use std::{collections::HashSet, path::PathBuf, time::Duration};
use tokio::time::{sleep, timeout};

#[derive(Clone, Debug, Default)]
pub enum Address {
    #[default]
    Local,
    Socket(PathBuf),
    Ssh {
        host: String,
        socket: String,
    },
}

#[async_trait]
pub(super) trait Driver: Backend + Sync {
    async fn connect(&self, colors: Colors) -> Result<Box<dyn Live>>;
}

#[async_trait]
pub(super) trait Live: Send {
    /// Return normally on manual reconnect or shutdown. A failure discards the
    /// entire generation, including stream handles and any pending input.
    async fn serve(
        self: Box<Self>,
        rx: &mut Receiver<Request>,
        tx: &Sender<Event>,
        requests: &mut Requests,
    ) -> Result<()>;
}

pub(super) async fn run(
    driver: &dyn Driver,
    mut rx: Receiver<Request>,
    tx: Sender<Event>,
    palette: Option<OuterPalette>,
) -> Result<()> {
    // Both clients subscribe before reading the initial model. The resulting
    // Tree satisfies both List and Subscribe, with no intervening gap.
    loop {
        match rx.recv().await {
            Some(Request::Subscribe | Request::Reconnect) => break,
            Some(req) => reject(req, &tx).await?,
            None => return Ok(()),
        }
    }
    let mut requests = Requests::default();
    let mut offline = false;
    let mut delay = 1;
    loop {
        let connect = timeout(
            Duration::from_secs(60),
            driver.connect(Colors::new(palette.clone())),
        );
        tokio::pin!(connect);
        let attempt = loop {
            tokio::select! {
                result = &mut connect => break result.unwrap_or_else(|e|Err(e.into())),
                req = rx.recv() => match req { Some(req) => reject(req, &tx).await?, None => return Ok(()) },
            }
        };
        let mut interrupted = false;
        let mut uncertain = false;
        let error = match attempt {
            Ok(live) => {
                // Commands still queued before Connected belong to the
                // previous generation, even if this server reuses its IDs.
                for _ in 0..rx.len() {
                    if let Ok(req) = rx.try_recv() {
                        reject(req, &tx).await?;
                    }
                }
                offline = false;
                delay = 1;
                tx.send(Event::Connection(Connection::Connected)).await?;
                let result = live.serve(&mut rx, &tx, &mut requests).await;
                uncertain = requests.interrupted(&tx).await?;
                if rx.is_closed() {
                    while let Some(req) = rx.recv().await {
                        reject(req, &tx).await?;
                    }
                    return Ok(());
                }
                match result {
                    Ok(()) => {
                        tx.send(Event::Connection(Connection::Reconnecting)).await?;
                        continue;
                    }
                    Err(e) => {
                        interrupted = true;
                        e
                    }
                }
            }
            Err(e) => e,
        };
        if !offline {
            // The transparent protocol errors wrap io::Error without adding
            // it to the source chain.
            let missing = |e: &std::io::Error| {
                matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                )
            };
            let reason = if uncertain {
                "Paste marker delivery is uncertain · retrying connection".into()
            } else if matches!(error.downcast_ref::<corral_rex::Error>(),Some(corral_rex::Error::Io(e)) if missing(e))
                || matches!(error.downcast_ref::<corral_herdr::Error>(),Some(corral_herdr::Error::Io(e)) if missing(e))
            {
                "Server not running · retrying".into()
            } else {
                format!("{error} · retrying")
            };
            tx.send(Event::Connection(Connection::Disconnected(reason)))
                .await?;
            if interrupted {
                // A completed write is not an acknowledgement that the
                // program received it. Never replay ambiguous input or edits.
                let warning = if uncertain {
                    "paste marker delivery is uncertain · check pending input"
                } else {
                    "check pending input or edits before retrying"
                };
                tx.send(Event::Error(format!(
                    "{} disconnected · {warning}",
                    driver.host().title
                )))
                .await?;
            }
            offline = true;
        }
        let pause = sleep(Duration::from_secs(delay));
        tokio::pin!(pause);
        delay = (delay * 2).min(10);
        loop {
            tokio::select! {
                _=&mut pause=>break,
                req=rx.recv()=>match req {
                    None=>return Ok(()),
                    Some(Request::Reconnect)=>{delay=1;break},
                    Some(req)=>reject(req,&tx).await?,
                }
            }
        }
    }
}

fn attachment(req: &Request) -> Option<Id> {
    match req {
        Request::Attach(id, _) | Request::Visibility(id, Some(_)) => Some(id.clone()),
        _ => None,
    }
}

async fn reject(req: Request, tx: &Sender<Event>) -> Result<()> {
    if let Some(id) = attachment(&req) {
        tx.send(Event::Attached(id, Err("Connection interrupted".into())))
            .await?;
    } else if let Request::Create(token, _) = req {
        tx.send(Event::Created(token, Err("Connection interrupted".into())))
            .await?;
    } else if !matches!(
        req,
        Request::List
            | Request::Subscribe
            | Request::Reconnect
            | Request::Visibility(_, None)
            | Request::Detach(_)
            | Request::FocusReport(..)
            | Request::Seen(..)
            | Request::AutomaticInput(..)
    ) {
        tx.send(Event::Error(
            "Connection interrupted, request not sent".into(),
        ))
        .await?;
    }
    Ok(())
}

pub(super) struct Colors {
    updates: Option<OuterPalette>,
    palette: Palette,
}

impl Colors {
    fn new(mut updates: Option<OuterPalette>) -> Self {
        let palette = updates
            .as_mut()
            .map(|p| p.borrow_and_update().clone())
            .unwrap_or_default();
        Self { updates, palette }
    }

    pub fn hex(&self, index: usize) -> Option<String> {
        self.palette
            .rgb(index)
            .map(|[r, g, b]| format!("#{r:02x}{g:02x}{b:02x}"))
    }

    pub async fn changed(&mut self) {
        if let Some(rx) = &mut self.updates {
            if rx.changed().await.is_ok() {
                self.palette = rx.borrow_and_update().clone();
                return;
            }
            self.updates = None;
        }
        std::future::pending().await
    }
}

pub(super) async fn bytes(tx: &Sender<Event>, id: &Id, data: Vec<u8>, replay: bool) -> Result<()> {
    // Keep large snapshots from monopolizing the UI's event loop.
    for chunk in data.chunks(16384) {
        let out = if replay {
            Output::Replay(chunk.to_vec())
        } else {
            Output::Live(chunk.to_vec())
        };
        tx.send(Event::Terminal(id.clone(), out)).await?;
    }
    Ok(())
}

pub(super) fn title(names: &[&str]) -> String {
    names
        .iter()
        .find(|s| !s.is_empty())
        .copied()
        .unwrap_or("shell")
        .to_owned()
}

/// A narrow preview must not leave a shared PTY unusable for other clients.
pub(super) fn usable(size: Size) -> bool {
    size.cols >= 12 && size.rows >= 3
}

struct Marker {
    pane: Id,
    open: bool,
    written: bool,
}

/// Keep outcomes outside the cancellable actor future. A watchdog or a
/// connection failure must not lose a token, attachment or confirmed write.
#[derive(Default)]
pub(super) struct Requests {
    attaching: Option<Id>,
    replay: bool,
    attached: HashSet<Id>,
    stale: HashSet<Id>,
    creating: Option<u64>,
    marker: Option<Marker>,
    pending: Option<(Request, tokio::time::Instant)>,
    deferred: Option<Request>,
}
impl Requests {
    pub fn start(&mut self, req: &Request) {
        self.attaching = attachment(req);
        self.replay = matches!(req, Request::Attach(..));
        match req {
            Request::Create(token, _) => self.creating = Some(*token),
            Request::Detach(id) => {
                // Evicting a hidden stream does not clear the UI's stale flag.
                // Only a new paint can do that.
                self.attached.remove(id);
            }
            _ => {}
        }
    }

    pub async fn created(&mut self, tx: &Sender<Event>, result: Result<Id>) -> Result<()> {
        let token = self.creating.expect("creation started");
        tx.send(Event::Created(token, result.map_err(|e| e.to_string())))
            .await?;
        self.creating = None;
        Ok(())
    }

    pub async fn freeze(&mut self, tx: &Sender<Event>, id: &Id, reason: String) -> Result<()> {
        tx.send(Event::Stale(id.clone(), Some(reason))).await?;
        self.stale.insert(id.clone());
        Ok(())
    }

    pub async fn resume(&mut self, tx: &Sender<Event>, id: &Id) -> Result<()> {
        if self.stale.contains(id) {
            tx.send(Event::Stale(id.clone(), None)).await?;
            self.stale.remove(id);
        }
        Ok(())
    }

    // Arm only immediately before an actual typed write, after all preflight
    // checks and size claims. Keep the outcome across watchdog cancellation.
    pub fn writing(&mut self, id: &Id, bytes: &[u8]) {
        let open = match bytes {
            b"\x1b[200~" => true,
            b"\x1b[201~" => false,
            _ => return,
        };
        self.marker = Some(Marker {
            pane: id.clone(),
            open,
            written: false,
        });
    }

    async fn acknowledge(&mut self, tx: &Sender<Event>) -> Result<()> {
        if let Some(marker) = &mut self.marker {
            marker.written = true;
            tx.send(Event::PasteBoundary(marker.pane.clone(), marker.open))
                .await?;
            self.marker = None;
        }
        Ok(())
    }

    pub async fn finish(&mut self, tx: &Sender<Event>, result: Result<()>) -> Result<()> {
        if self.marker.is_some() {
            match &result {
                Ok(()) => self.acknowledge(tx).await?,
                Err(e)
                    if matches!(
                        e.downcast_ref::<corral_rex::Error>(),
                        Some(corral_rex::Error::Timeout | corral_rex::Error::Disconnected)
                    ) || matches!(
                        e.downcast_ref::<corral_herdr::Error>(),
                        Some(corral_herdr::Error::Timeout | corral_herdr::Error::Disconnected)
                    ) =>
                {
                    return result;
                }
                Err(_) => self.marker = None,
            }
        }
        if let Some(id) = self.attaching.clone() {
            if result.is_ok() && !id.exited {
                self.attached.insert(id.clone());
                if self.replay {
                    self.resume(tx, &id).await?;
                }
            }
            tx.send(Event::Attached(id, result.map_err(|e| e.to_string())))
                .await?;
            self.attaching = None;
        } else if let Err(e) = result {
            tx.send(Event::Error(e.to_string())).await?;
        }
        Ok(())
    }

    async fn interrupted(&mut self, tx: &Sender<Event>) -> Result<bool> {
        if self.marker.as_ref().is_some_and(|m| m.written) {
            self.acknowledge(tx).await?;
        }
        let uncertain = self.marker.take().is_some();
        if self.creating.is_some() {
            self.created(tx, Err(anyhow::anyhow!("Connection interrupted")))
                .await?;
        }
        if self.attaching.is_some() {
            self.finish(tx, Err(anyhow::anyhow!("Connection interrupted")))
                .await?;
        }
        for req in [self.pending.take().map(|p| p.0), self.deferred.take()]
            .into_iter()
            .flatten()
        {
            reject(req, tx).await?;
        }
        // Keep only the previous generation's streams until their replacement
        // paint arrives. The UI may discard cached streams on disconnect.
        self.stale.retain(|id| self.attached.contains(id));
        for id in std::mem::take(&mut self.attached) {
            if !self.stale.contains(&id) {
                self.freeze(tx, &id, "Connection interrupted".into())
                    .await?;
            }
        }
        Ok(uncertain)
    }

    /// Debounce drags without losing a pending edit to incoming PTY output.
    pub async fn recv(&mut self, rx: &mut Receiver<Request>) -> Option<Request> {
        loop {
            let request = if let Some(req) = self.deferred.take() {
                Some(req)
            } else if let Some((_, deadline)) = &self.pending {
                match tokio::time::timeout_at(*deadline, rx.recv()).await {
                    Ok(req) => req,
                    Err(_) => return self.pending.take().map(|p| p.0),
                }
            } else {
                rx.recv().await
            };
            if let Some((prev, _)) = &self.pending
                && !matches!((prev,&request),(Request::Divider(a,_),Some(Request::Divider(b,_))) if a==b)
            {
                self.deferred = request;
                return self.pending.take().map(|p| p.0);
            }
            match request {
                Some(d @ Request::Divider(..)) => {
                    self.pending =
                        Some((d, tokio::time::Instant::now() + Duration::from_millis(85)))
                }
                other => return other,
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn palette_includes_late_replies_on_the_next_connection() {
        let (tx, rx) = tokio::sync::watch::channel(Palette::default());
        let mut colors = Colors::new(Some(rx.clone()));
        assert_eq!(colors.hex(257), None);
        tx.send_modify(|palette| {
            palette.record(b"11;rgb:1111/2222/3333").unwrap();
        });
        colors.changed().await;
        assert_eq!(colors.hex(257).as_deref(), Some("#112233"));
        let mut next = Colors::new(Some(rx));
        assert_eq!(next.hex(257), colors.hex(257));
        drop(tx);
        assert!(
            timeout(Duration::from_millis(10), next.changed())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn every_attachment_completes_once_even_across_a_disconnect() {
        let id = Id::new("test", "id");
        let size = Size::new(80, 24);
        let (tx, mut events) = tokio::sync::mpsc::channel(12);
        let mut requests = Requests::default();
        requests.start(&Request::Attach(id.clone(), size));
        requests.finish(&tx, Ok(())).await.unwrap();
        requests.start(&Request::Visibility(id.clone(), Some(size)));
        requests.deferred = Some(Request::Attach(id.clone(), size));
        requests.interrupted(&tx).await.unwrap();
        requests.interrupted(&tx).await.unwrap();
        reject(Request::Input(id.clone(), b"old".to_vec()), &tx)
            .await
            .unwrap();
        assert!(matches!(events.recv().await,Some(Event::Attached(i,Ok(()))) if i==id));
        for _ in 0..2 {
            assert!(matches!(events.recv().await,Some(Event::Attached(i,Err(_))) if i==id));
        }
        assert!(matches!(events.recv().await, Some(Event::Stale(i, Some(_))) if i==id));
        assert!(matches!(events.recv().await, Some(Event::Error(_))));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn creation_outcomes_cover_in_flight_deferred_and_offline_requests() {
        let (tx, mut events) = tokio::sync::mpsc::channel(8);
        let mut requests = Requests::default();
        let create = |token| Request::Create(token, Creation::Session);
        let pane = Id::new("server", "returned");
        requests.start(&create(1));
        requests.created(&tx, Ok(pane.clone())).await.unwrap();
        requests.start(&create(2));
        requests
            .created(&tx, Err(anyhow::anyhow!("rejected")))
            .await
            .unwrap();
        requests.start(&create(3));
        requests.deferred = Some(create(4));
        requests.interrupted(&tx).await.unwrap();
        requests.interrupted(&tx).await.unwrap();
        reject(create(5), &tx).await.unwrap();
        assert!(matches!(events.try_recv(),Ok(Event::Created(1, Ok(id))) if id == pane));
        for token in 2..=5 {
            assert!(matches!(events.try_recv(),Ok(Event::Created(n, Err(_))) if n == token));
        }
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn only_confirmed_isolated_markers_are_acknowledged_before_disconnect() {
        let (tx, mut events) = tokio::sync::mpsc::channel(1);
        let mut requests = Requests::default();
        let id = Id::new("server", "pane");
        let open = b"\x1b[200~";
        let close = b"\x1b[201~";
        requests.writing(&id, b"\x1b[200~x");
        requests.finish(&tx, Ok(())).await.unwrap();
        assert!(events.try_recv().is_err());
        requests.writing(&id, open);
        requests
            .finish(&tx, Err(corral_rex::Error::Busy.into()))
            .await
            .unwrap();
        assert!(matches!(events.try_recv(), Ok(Event::Error(_))));
        assert!(!requests.interrupted(&tx).await.unwrap());
        requests.writing(&id, open);
        requests.finish(&tx, Ok(())).await.unwrap();
        requests.writing(&id, close);
        // Simulate the watchdog firing while the UI's event queue is full.
        assert!(
            timeout(Duration::from_millis(10), requests.finish(&tx, Ok(())))
                .await
                .is_err()
        );
        assert!(matches!(events.try_recv(),Ok(Event::PasteBoundary(i,true)) if i==id));
        assert!(!requests.interrupted(&tx).await.unwrap());
        assert!(matches!(events.try_recv(),Ok(Event::PasteBoundary(i,false)) if i==id));
        requests.writing(&id, open);
        assert!(
            requests
                .finish(&tx, Err(corral_rex::Error::Timeout.into()))
                .await
                .is_err()
        );
        assert!(requests.interrupted(&tx).await.unwrap());
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn cached_visibility_cannot_thaw_an_interrupted_stream() {
        let (tx, mut events) = tokio::sync::mpsc::channel(8);
        let mut requests = Requests::default();
        let id = Id::new("server", "pane");
        let size = Size::new(80, 24);
        requests
            .freeze(&tx, &id, "data socket".into())
            .await
            .unwrap();
        requests.start(&Request::Visibility(id.clone(), Some(size)));
        requests.finish(&tx, Ok(())).await.unwrap();
        assert!(matches!(events.try_recv(), Ok(Event::Stale(_, Some(_)))));
        assert!(matches!(events.try_recv(), Ok(Event::Attached(_, Ok(())))));
        assert!(events.try_recv().is_err());
        requests.start(&Request::Detach(id.clone()));
        requests.start(&Request::Attach(id.clone(), size));
        bytes(&tx, &id, b"snapshot".to_vec(), true).await.unwrap();
        requests.finish(&tx, Ok(())).await.unwrap();
        assert!(matches!(
            events.try_recv(),
            Ok(Event::Terminal(_, Output::Replay(_)))
        ));
        assert!(matches!(events.try_recv(), Ok(Event::Stale(_, None))));
        assert!(matches!(events.try_recv(), Ok(Event::Attached(_, Ok(())))));
    }

    #[tokio::test]
    async fn drag_flushes_latest_on_idle_before_action_and_on_shutdown() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        let mut requests = Requests::default();
        let drag = |n| Request::Divider(Id::new("test", "d"), n);
        for n in 1..50 {
            tx.send(drag(n)).await.unwrap();
        }
        assert!(matches!(
            requests.recv(&mut rx).await,
            Some(Request::Divider(_, 49))
        ));
        for req in [
            drag(55),
            drag(60),
            Request::Create(1, Creation::Session),
            drag(70),
        ] {
            tx.send(req).await.unwrap();
        }
        drop(tx);
        assert!(matches!(
            requests.recv(&mut rx).await,
            Some(Request::Divider(_, 60))
        ));
        assert!(matches!(
            requests.recv(&mut rx).await,
            Some(Request::Create(1, Creation::Session))
        ));
        assert!(matches!(
            requests.recv(&mut rx).await,
            Some(Request::Divider(_, 70))
        ));
        assert!(requests.recv(&mut rx).await.is_none());
    }
}
