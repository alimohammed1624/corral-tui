use super::*;
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    time::Duration,
};
use tokio::time::{sleep, timeout};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Address {
    #[default]
    Local,
    Socket(PathBuf),
    Ssh {
        host: String,
        /// Looked up on the host at each connection when absent.
        socket: Option<String>,
    },
}

pub(super) fn connect_error(error: anyhow::Error, socket: &std::path::Path) -> anyhow::Error {
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    // Both client error types wrap io::Error transparently.
    let missing = |e: &std::io::Error| matches!(e.kind(), NotFound | ConnectionRefused);
    if matches!(error.downcast_ref::<corral_rex::Error>(), Some(corral_rex::Error::Io(e)) if missing(e))
        || matches!(error.downcast_ref::<corral_herdr::Error>(), Some(corral_herdr::Error::Io(e)) if missing(e))
    {
        error.context(format!("Server not running · {}", socket.display()))
    } else {
        error
    }
}

/// The UI echoes a token for a painted frame. Keep server-specific clocks
/// (core turn and Rex updated_at) separate from that token, including when
/// a named agent completes on the same core turn as an earlier completion.
#[derive(Default)]
pub(super) struct Completions {
    serial: u64,
    panes: HashMap<String, Completion>,
}
struct Completion {
    incarnation: Option<corral_herdr::Incarnation>,
    shared: Option<u64>,
    done: HashMap<String, Option<String>>,
    unread: HashSet<String>,
    token: u64,
}
impl Completions {
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.panes.retain(|key, _| keep(key));
    }

    pub fn observe(
        &mut self,
        key: &str,
        incarnation: Option<corral_herdr::Incarnation>,
        shared: Option<u64>,
        done: HashMap<String, Option<String>>,
    ) {
        if done.is_empty() && shared.is_none() {
            self.panes.remove(key);
            return;
        }
        let old = self.panes.get(key).filter(|c| c.incarnation == incarnation);
        if old.is_some_and(|c| c.shared == shared && c.done == done) {
            return;
        }
        let unread = done
            .iter()
            .filter(|(id, stamp)| {
                old.is_none_or(|c| c.done.get(*id) != Some(*stamp) || c.unread.contains(*id))
            })
            .map(|(id, _)| id.clone())
            .collect();
        self.serial += 1;
        self.panes.insert(
            key.into(),
            Completion {
                incarnation,
                shared,
                done,
                unread,
                token: self.serial,
            },
        );
    }

    pub fn unread(&self, key: &str) -> bool {
        self.panes.get(key).is_some_and(|c| !c.unread.is_empty())
    }

    pub fn token(&self, key: &str) -> Option<u64> {
        self.panes.get(key).map(|c| c.token)
    }

    pub fn seen(&mut self, key: &str, token: u64) -> Option<(bool, Option<u64>)> {
        let c = self.panes.get_mut(key).filter(|c| c.token == token)?;
        let changed = !c.unread.is_empty();
        c.unread.clear();
        Some((changed, c.shared))
    }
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
        rx: &inbox::Inbox,
        tx: &Sender<Event>,
        requests: &mut Requests,
    ) -> Result<()>;
}

const PASTE_UNKNOWN: &str = "Paste unconfirmed · all or none delivered · will not retry";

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
        let mut paste_unconfirmed = false;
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
                let queue = inbox::Inbox::default();
                let result = {
                    let progress = requests.progress.clone();
                    let worker = live.serve(&queue, &tx, &mut requests);
                    tokio::pin!(worker);
                    loop {
                        tokio::select! {
                            result=&mut worker => break result,
                            req=rx.recv()=>match req {
                                Some(req)=>match queue.push(req) {
                                    Ok(Some(event))=> tx.send(event).await?,
                                    Ok(None)=>{},
                                    Err(req)=>{
                                        refuse(*req,&tx,"Control queue full").await?;
                                    }
                                },
                                None=>{
                                    queue.close();
                                    // Bound inactivity. Ordered input can require
                                    // many RPCs over a high-latency link.
                                    break loop {
                                        tokio::select! {
                                            result=&mut worker => break result,
                                            _=progress.notified() => {},
                                            _=sleep(Duration::from_secs(4)) =>
                                                break Err(anyhow::anyhow!("Server stopped responding")),
                                        }
                                    }
                                }
                            },
                        }
                    }
                };
                queue.discard(&tx, |_| false).await?;
                for req in queue.controls() {
                    reject(req, &tx).await?;
                }
                paste_unconfirmed = std::mem::take(&mut requests.pasting);
                uncertain = requests.interrupted(&tx).await?;
                if rx.is_closed() {
                    if paste_unconfirmed {
                        tx.send(Event::Error(PASTE_UNKNOWN.into())).await?;
                    } else if let Err(error) = result {
                        tx.send(Event::Error(format!(
                            "{} · {error} · could not confirm delivery of pending requests",
                            driver.host().title
                        )))
                        .await?;
                    }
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
            let reason = if uncertain {
                "Paste marker delivery is uncertain · retrying connection".into()
            } else {
                format!("{error} · retrying")
            };
            tx.send(Event::Connection(Connection::Disconnected(reason)))
                .await?;
            if interrupted {
                // A completed write is not an acknowledgement that the
                // program received it. Never replay ambiguous input or edits.
                let warning = if paste_unconfirmed {
                    PASTE_UNKNOWN
                } else if uncertain {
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
    if matches!(
        req,
        Request::List
            | Request::Subscribe
            | Request::Reconnect
            | Request::Visibility(_, None)
            | Request::Detach(_)
            | Request::Seen(..)
            | Request::DividerSpans(_)
    ) {
        return Ok(());
    }
    refuse(req, tx, "Connection interrupted").await
}
async fn refuse(req: Request, tx: &Sender<Event>, reason: &str) -> Result<()> {
    if let Some((id, _)) = inbox::input(&req) {
        tx.send(Event::InputRejected(
            id.clone(),
            "Input unavailable, request not sent".into(),
        ))
        .await?;
    } else if let Some(id) = attachment(&req) {
        tx.send(Event::Attached(id, Err(reason.into()))).await?;
    } else if let Request::Close { token, .. } = req {
        tx.send(Event::Closed(token, Err(reason.into()))).await?;
    } else if let Request::Create(token, _) = req {
        tx.send(Event::Created(token, Err(reason.into()))).await?;
    } else {
        tx.send(Event::Error(format!("{reason}, request not sent")))
            .await?;
    }
    Ok(())
}

pub(super) struct Colors {
    updates: Option<OuterPalette>,
    palette: Palette,
}

impl Colors {
    pub(super) fn new(mut updates: Option<OuterPalette>) -> Self {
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
pub(super) fn grid(size: Size) -> Size {
    Size {
        cols: size.cols.max(12),
        rows: size.rows.max(3),
        ..size
    }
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
    progress: std::sync::Arc<tokio::sync::Notify>,
    last_notice: Option<tokio::time::Instant>,
    input: Option<Id>,
    attaching: Option<Id>,
    replay: bool,
    attached: HashSet<Id>,
    stale: HashSet<Id>,
    creating: Option<u64>,
    closing: Option<u64>,
    marker: Option<Marker>,
    pub pasting: bool,
    restoring: bool,
    pending: Option<(Request, tokio::time::Instant)>,
    deferred: Option<Request>,
}
impl Requests {
    pub async fn progress(&mut self, tx: &Sender<Event>) -> Result<()> {
        self.progress.notify_one();
        if self
            .last_notice
            .is_none_or(|at| at.elapsed() >= Duration::from_millis(250))
        {
            tx.send(Event::DeliveryProgress).await?;
            self.last_notice = Some(tokio::time::Instant::now());
        }
        Ok(())
    }

    pub fn start(&mut self, req: &Request) {
        self.input = inbox::input(req).map(|(id, _)| id.clone());
        self.attaching = attachment(req);
        self.replay = matches!(req, Request::Attach(..));
        self.restoring = matches!(req, Request::Focus(id) if id.restore);
        match req {
            Request::Close { token, .. } => self.closing = Some(*token),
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
        if self.pasting {
            return result;
        }
        if let Some(token) = self.closing {
            tx.send(Event::Closed(token, result.map_err(|e| e.to_string())))
                .await?;
            self.closing = None;
            return Ok(());
        }
        if self.restoring {
            if let Err(e) = result {
                tx.send(Event::Error(format!("Cannot restore layer · {e}")))
                    .await?;
            }
            self.restoring = false;
            return Ok(());
        }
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
            let notice = if let Some(id) = self.input.take() {
                Event::InputRejected(id, e.to_string())
            } else {
                Event::Error(e.to_string())
            };
            tx.send(notice).await?;
        }
        Ok(())
    }

    async fn interrupted(&mut self, tx: &Sender<Event>) -> Result<bool> {
        if self.marker.as_ref().is_some_and(|m| m.written) {
            self.acknowledge(tx).await?;
        }
        let uncertain = self.marker.take().is_some();
        if std::mem::take(&mut self.restoring) {
            tx.send(Event::Error(
                "Layer restore interrupted · check the server".into(),
            ))
            .await?;
        }
        if self.creating.is_some() {
            self.created(tx, Err(anyhow::anyhow!("Connection interrupted")))
                .await?;
        }
        if self.attaching.is_some() || self.closing.is_some() {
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
    pub async fn recv(&mut self, rx: &inbox::Inbox) -> Option<Request> {
        loop {
            let request = if let Some(req) = self.deferred.take() {
                // A stale pane's in-flight charge was discarded with its lane.
                if inbox::input(&req).is_some() && !rx.writing() {
                    continue;
                }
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
    struct FailedDrain;

    #[async_trait]
    impl Backend for FailedDrain {
        fn host(&self) -> Host {
            Host {
                id: "mock".into(),
                title: "mock".into(),
                capabilities: Capabilities::all(),
            }
        }

        async fn run(self: Box<Self>, rx: Receiver<Request>, tx: Sender<Event>) -> Result<()> {
            run(&*self, rx, tx, None).await
        }
    }

    #[async_trait]
    impl Driver for FailedDrain {
        async fn connect(&self, _: Colors) -> Result<Box<dyn Live>> {
            Ok(Box::new(FailedDrain))
        }
    }

    #[async_trait]
    impl Live for FailedDrain {
        async fn serve(
            self: Box<Self>,
            rx: &inbox::Inbox,
            tx: &Sender<Event>,
            requests: &mut Requests,
        ) -> Result<()> {
            while let Some(req) = requests.recv(rx).await {
                requests.start(&req);
                requests.finish(tx, Ok(())).await?;
                rx.complete(tx).await?;
            }
            anyhow::bail!("final RPC failed")
        }
    }

    #[tokio::test]
    async fn failed_final_rpc_is_reported_even_after_all_input_was_written() {
        let (sender, rx) = tokio::sync::mpsc::channel(8);
        let (tx, mut events) = tokio::sync::mpsc::channel(8);
        let worker = tokio::spawn(Box::new(FailedDrain).run(rx, tx));
        sender.send(Request::Subscribe).await.unwrap();
        assert!(matches!(
            events.recv().await,
            Some(Event::Connection(Connection::Connected))
        ));
        sender
            .send(Request::Input(Id::new("mock", 1), b"last".to_vec()))
            .await
            .unwrap();
        drop(sender);
        worker.await.unwrap().unwrap();
        assert!(
            matches!(events.recv().await, Some(Event::Error(e)) if e.contains("final RPC failed"))
        );
        assert!(events.recv().await.is_none());
    }

    #[test]
    fn minimum_grid_clamps_only_the_short_dimension() {
        assert_eq!(grid(Size::new(11, 20)), Size::new(12, 20));
        assert_eq!(grid(Size::new(83, 1)), Size::new(83, 3));
        assert_eq!(grid(Size::new(13, 4)), Size::new(13, 4));
    }

    #[test]
    fn stale_frames_cannot_clear_new_completions() {
        let mut c = Completions::default();
        let done = |v: &str| HashMap::from([("agent".into(), Some(v.to_owned()))]);
        c.observe("a", None, None, done("1"));
        let first = c.token("a").unwrap();
        c.observe("a", None, None, done("2"));
        assert_eq!(c.seen("a", first), None);
        assert!(c.unread("a"));
        assert_eq!(c.seen("a", c.token("a").unwrap()), Some((true, None)));
        c.observe("a", None, None, done("2"));
        assert!(!c.unread("a"));
        c.observe("a", Some((1, Some(5))), Some(0), done("2"));
        assert!(c.unread("a"));
        let second = c.token("a").unwrap();
        c.observe("a", Some((1, Some(5))), Some(0), HashMap::new());
        c.observe("a", Some((1, Some(5))), Some(0), done("2"));
        assert_eq!(c.seen("a", second), None);
        assert!(c.unread("a"));
    }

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
    async fn every_close_has_one_correlated_result() {
        let (tx, mut events) = tokio::sync::mpsc::channel(8);
        let mut requests = Requests::default();
        let close = |token| Request::Close {
            token,
            target: Target::Session(Id::new("test", "s")),
            expected: HashSet::new(),
            closing_session: None,
            version: None,
        };
        requests.start(&close(1));
        requests.finish(&tx, Ok(())).await.unwrap();
        requests.start(&close(2));
        requests
            .finish(&tx, Err(anyhow::anyhow!("denied")))
            .await
            .unwrap();
        requests.start(&close(3));
        requests.deferred = Some(close(4));
        requests.interrupted(&tx).await.unwrap();
        requests.interrupted(&tx).await.unwrap();
        assert!(matches!(events.try_recv(), Ok(Event::Closed(1, Ok(())))));
        for token in 2..=4 {
            assert!(matches!(events.try_recv(), Ok(Event::Closed(t, Err(_))) if token==t));
        }
        assert!(events.try_recv().is_err());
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
        assert!(matches!(
            events.recv().await,
            Some(Event::InputRejected(..))
        ));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn failed_restore_has_one_outcome_even_on_interruption() {
        let (tx, mut events) = tokio::sync::mpsc::channel(8);
        let mut requests = Requests::default();
        let mut id = Id::new("server", "layer");
        id.restore = true;
        let restore = Request::Focus(id);
        requests.start(&restore);
        requests
            .finish(&tx, Err(anyhow::anyhow!("refused")))
            .await
            .unwrap();
        requests.interrupted(&tx).await.unwrap();
        requests.start(&restore);
        requests.interrupted(&tx).await.unwrap();
        requests.interrupted(&tx).await.unwrap();
        reject(restore, &tx).await.unwrap();
        for _ in 0..3 {
            assert!(matches!(events.try_recv(), Ok(Event::Error(_))));
        }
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
        let rx = inbox::Inbox::default();
        let mut requests = Requests::default();
        let drag = |n| Request::Divider(Id::new("test", "d"), n);
        for n in 1..50 {
            rx.push(drag(n)).unwrap();
        }
        assert!(matches!(
            requests.recv(&rx).await,
            Some(Request::Divider(_, 49))
        ));
        for req in [
            drag(55),
            drag(60),
            Request::Create(1, Creation::Session),
            drag(70),
        ] {
            rx.push(req).unwrap();
        }
        rx.close();
        assert!(matches!(
            requests.recv(&rx).await,
            Some(Request::Divider(_, 60))
        ));
        assert!(matches!(
            requests.recv(&rx).await,
            Some(Request::Create(1, Creation::Session))
        ));
        assert!(matches!(
            requests.recv(&rx).await,
            Some(Request::Divider(_, 70))
        ));
        assert!(requests.recv(&rx).await.is_none());
    }
}
