#[path = "../../ssh_stderr.rs"]
mod ssh_stderr;
use crate::{Error, Result};
use futures_util::{SinkExt, StreamExt};
use ssh_stderr::Diagnostic;
use std::{
    env,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    net::UnixStream,
    process::{Child, Command},
    sync::Mutex,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{
        Message, client::IntoClientRequest, http::header::SEC_WEBSOCKET_PROTOCOL,
        protocol::WebSocketConfig,
    },
};

pub(crate) type Socket = WebSocketStream<UnixStream>;
pub(crate) const CONTROL: &str = "rex.control.v1";
pub(crate) const DATA: &str = "rex.data.terminal.v1";
pub(crate) const LIMIT: usize = 1024 * 1024;
pub(crate) const DEADLINE: Duration = Duration::from_secs(15);

/// No transport starts a Rex server. An SSH tunnel is private to this transport.
pub struct Transport {
    path: PathBuf,
    tunnel: Option<Mutex<Tunnel>>,
}

struct Tunnel {
    host: String,
    remote: String,
    child: Option<(Child, Diagnostic)>,
    _dir: tempfile::TempDir,
}

impl Transport {
    pub fn unix(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            tunnel: None,
        }
    }

    /// Resolve the documented local endpoint. Only Unix paths are accepted.
    pub fn discover() -> Result<Self> {
        let var = |name: &str| {
            env::var_os(name)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        };
        if let Some(p) = var("REX_SERVER") {
            let s = p.to_string_lossy();
            let path = Path::new(s.strip_prefix("unix://").unwrap_or(&s));
            if !path.is_absolute() {
                return Err(Error::Protocol(
                    "expected absolute Unix socket in REX_SERVER",
                ));
            }
            return Ok(Self::unix(path));
        }
        let dir = var("REX_RUNTIME_DIR")
            .or_else(|| var("XDG_RUNTIME_DIR").map(|p| p.join("rex")))
            .or_else(|| var("HOME").map(|p| p.join(".local/state/rex/run")))
            .ok_or(Error::Protocol("no Rex runtime directory"))?;
        Ok(Self::unix(dir.join("server.sock")))
    }

    /// Use an OpenSSH host alias or user@host and an absolute remote socket.
    /// SSH config controls keys/ports. No shell or remote command is started.
    pub fn ssh(host: &str, remote: &str) -> Result<Self> {
        if host.is_empty()
            || host.starts_with('-')
            || host.contains(char::is_whitespace)
            || !remote.starts_with('/')
            || remote.contains(':')
        {
            return Err(Error::Protocol("invalid SSH destination or remote socket"));
        }
        let dir = tempfile::Builder::new()
            .prefix("corral-")
            .tempdir_in("/tmp")?;
        Ok(Self {
            path: dir.path().join("rex.sock"),
            tunnel: Some(Mutex::new(Tunnel {
                host: host.into(),
                remote: remote.into(),
                child: None,
                _dir: dir,
            })),
        })
    }

    /// Resolve the local socket, bringing up the Unix forward if necessary.
    /// Keep this transport alive while using the returned path.
    pub async fn local_path(&self) -> Result<&Path> {
        if let Some(lock) = &self.tunnel {
            let mut t = lock.lock().await;
            if let Some((child, _)) = &mut t.child
                && child.try_wait()?.is_some()
            {
                t.child = None;
            }
            if t.child.is_none() {
                let _ = std::fs::remove_file(&self.path);
                let mut child = Command::new("ssh")
                    .args([
                        "-NT",
                        "-oBatchMode=yes",
                        "-oExitOnForwardFailure=yes",
                        "-oControlMaster=no",
                        "-oControlPath=none",
                        "-oForkAfterAuthentication=no",
                        "-oServerAliveInterval=15",
                        "-L",
                    ])
                    .arg(format!("{}:{}", self.path.display(), t.remote))
                    .arg("--")
                    .arg(&t.host)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()?;
                let stderr = Diagnostic::capture(child.stderr.take().expect("piped stderr"));
                t.child = Some((child, stderr));
            }
            while !self.path.exists() {
                if let Some((child, _)) = &mut t.child
                    && child.try_wait()?.is_some()
                {
                    if let Some((_, stderr)) = t.child.take()
                        && let Some(reason) = stderr.finish().await
                    {
                        return Err(std::io::Error::other(format!("SSH · {reason}")).into());
                    }
                    return Err(Error::Protocol("SSH forwarding failed"));
                }
                sleep(Duration::from_millis(25)).await;
            }
        }
        Ok(&self.path)
    }

    pub(crate) async fn open(&self, protocol: &str) -> Result<Socket> {
        let (endpoint, limit) = if protocol == CONTROL {
            ("control", LIMIT)
        } else {
            ("data", 65536)
        };
        let mut req = format!("ws://localhost/api/{endpoint}").into_client_request()?;
        req.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            protocol
                .parse()
                .map_err(|_| Error::Protocol("invalid protocol"))?,
        );
        let config = WebSocketConfig::default()
            .max_message_size(Some(limit))
            .max_frame_size(Some(limit))
            .write_buffer_size(8192)
            .max_write_buffer_size(LIMIT + 65536);
        let (ws, response) = client_async_with_config(
            req,
            UnixStream::connect(self.local_path().await?).await?,
            Some(config),
        )
        .await?;
        if response
            .headers()
            .get(SEC_WEBSOCKET_PROTOCOL)
            .is_none_or(|p| p != protocol)
        {
            return Err(Error::Protocol("wrong WebSocket subprotocol"));
        }
        Ok(ws)
    }
}

pub(crate) async fn receive(ws: &mut Socket) -> Result<Message> {
    loop {
        // Server keepalive pings arrive every 120s, including on idle streams.
        match timeout(Duration::from_secs(240), ws.next())
            .await?
            .ok_or(Error::Disconnected)??
        {
            Message::Ping(_) => timeout(DEADLINE, ws.flush()).await??,
            Message::Pong(_) => (),
            Message::Close(Some(frame)) => {
                return Err(Error::Closed(frame.code.into(), frame.reason.to_string()));
            }
            Message::Close(None) => return Err(Error::Disconnected),
            msg => return Ok(msg),
        }
    }
}
