use super::*;
use anyhow::Result;
use std::{path::PathBuf, time::Duration};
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
    async fn connect(&self) -> Result<Box<dyn Live>>;
}

#[async_trait]
pub(super) trait Live: Send {
    /// Return normally on manual reconnect or shutdown. A failure discards the
    /// entire generation, including stream handles and any pending input.
    async fn serve(self: Box<Self>, rx: &mut Receiver<Request>, tx: &Sender<Event>) -> Result<()>;
}

pub(super) async fn run(
    driver: &dyn Driver,
    mut rx: Receiver<Request>,
    tx: Sender<Event>,
) -> Result<()> {
    // Both clients subscribe before reading the initial model. The resulting
    // Tree satisfies both List and Subscribe, with no intervening gap.
    while !matches!(
        rx.recv().await,
        Some(Request::Subscribe | Request::Reconnect)
    ) {
        if rx.is_closed() {
            return Ok(());
        }
    }
    let mut offline = false;
    let mut delay = 1;
    loop {
        let connect = timeout(Duration::from_secs(60), driver.connect());
        tokio::pin!(connect);
        let attempt = loop {
            tokio::select! {
                result = &mut connect => break result.unwrap_or_else(|e|Err(e.into())),
                req = rx.recv() => if req.is_none() { return Ok(()) },
            }
        };
        let mut interrupted = false;
        let error = match attempt {
            Ok(live) => {
                // Commands still queued before Connected belong to the
                // previous generation, even if this server reuses its IDs.
                for _ in 0..rx.len() {
                    let _ = rx.try_recv();
                }
                offline = false;
                delay = 1;
                tx.send(Event::Connection(Connection::Connected)).await?;
                let result = live.serve(&mut rx, &tx).await;
                if rx.is_closed() {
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
            let reason = if matches!(error.downcast_ref::<corral_rex::Error>(),Some(corral_rex::Error::Io(e)) if missing(e))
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
                tx.send(Event::Error(format!(
                    "{} disconnected · check pending input or edits before retrying",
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
                    _=>{},
                }
            }
        }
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

/// Debounce a continuous drag. Keep the pending request and deadline outside
/// the future so incoming PTY output can cancel recv without losing the edit.
#[derive(Default)]
pub(super) struct Requests {
    pending: Option<(Request, tokio::time::Instant)>,
    deferred: Option<Request>,
}
impl Requests {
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
        for req in [drag(55), drag(60), Request::CreateSession, drag(70)] {
            tx.send(req).await.unwrap();
        }
        drop(tx);
        assert!(matches!(
            requests.recv(&mut rx).await,
            Some(Request::Divider(_, 60))
        ));
        assert!(matches!(
            requests.recv(&mut rx).await,
            Some(Request::CreateSession)
        ));
        assert!(matches!(
            requests.recv(&mut rx).await,
            Some(Request::Divider(_, 70))
        ));
        assert!(requests.recv(&mut rx).await.is_none());
    }
}
