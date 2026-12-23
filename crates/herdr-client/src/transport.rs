#[path = "../../ssh_stderr.rs"]
mod ssh_stderr;
pub(crate) use ssh_stderr::Diagnostic;
use std::{env, ffi::OsString, io, path::PathBuf, process::Stdio, time::Duration};
use tokio::{net::UnixStream, process::Command, time::timeout};

use crate::{Client, Error, Result};

#[derive(Clone, Debug)]
pub enum Endpoint {
    Unix(PathBuf),
    /// Explicit opt-in to run a process, including its autostart behavior.
    /// E.g. program "ssh" and args ["host", "hc", "connect"].
    Spawn {
        program: OsString,
        args: Vec<OsString>,
    },
}

fn variable(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

impl Endpoint {
    /// Resolve the local socket with the Unix core's precedence. Does no
    /// network I/O and creates no files or directories.
    pub fn local() -> Result<Self> {
        if let Some(socket) = variable("HC_SOCKET") {
            return Ok(Self::Unix(socket));
        }
        let home = env::home_dir().unwrap_or_else(|| "/".into());
        let config = variable("XDG_CONFIG_HOME")
            .unwrap_or_else(|| home.join(".config"))
            .join("herdr-core/config.toml");
        #[derive(serde::Deserialize)]
        struct Config {
            socket: Option<PathBuf>,
        }
        match std::fs::read_to_string(config) {
            Ok(raw) => {
                if let Some(socket) = toml::from_str::<Config>(&raw)
                    .map_err(io::Error::other)?
                    .socket
                {
                    return Ok(Self::Unix(socket));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let session = env::var("HC_SESSION").unwrap_or_default();
        let session = match session.trim() {
            "" => "default",
            s => s,
        };
        if matches!(session, "." | "..")
            || session
                .chars()
                .any(|ch| ch.is_control() || r#"/\:*?"<>|"#.contains(ch))
        {
            return Err(Error::Protocol("invalid HC_SESSION"));
        }
        let runtime = variable("XDG_RUNTIME_DIR").or_else(|| {
            let dir = PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw()));
            dir.is_dir().then_some(dir)
        });
        let base = match runtime {
            Some(dir) => dir.join("herdr-core"),
            None => variable("XDG_STATE_HOME")
                .unwrap_or_else(|| home.join(".local/state"))
                .join("herdr-core")
                .join(session),
        };
        Ok(Self::Unix(base.join(format!("{session}.sock"))))
    }

    pub async fn connect(&self) -> Result<Client> {
        timeout(Duration::from_secs(15), async {
            match self {
                Self::Unix(path) => {
                    let (r, w) = UnixStream::connect(path).await?.into_split();
                    Client::start(r, w, None).await
                }
                Self::Spawn { program, args } => {
                    let mut command = Command::new(program);
                    if std::path::Path::new(program)
                        .file_name()
                        .is_some_and(|p| p == "ssh")
                    {
                        command.args(["-T", "-oBatchMode=yes"]);
                    }
                    let mut child = command
                        .args(args)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .kill_on_drop(true)
                        .spawn()?;
                    let r = child
                        .stdout
                        .take()
                        .ok_or(Error::Protocol("missing stdout"))?;
                    let w = child.stdin.take().ok_or(Error::Protocol("missing stdin"))?;
                    let stderr = Diagnostic::capture(child.stderr.take().expect("piped stderr"));
                    match Client::start(r, w, Some(child)).await {
                        Ok(mut client) => {
                            client.keep_stderr(stderr);
                            Ok(client)
                        }
                        Err(error) => match stderr.finish().await {
                            Some(reason) => Err(io::Error::other(reason).into()),
                            None => Err(error),
                        },
                    }
                }
            }
        })
        .await
        .map_err(|_| Error::Timeout)?
    }
}
