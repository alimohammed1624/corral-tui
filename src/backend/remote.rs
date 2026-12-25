//! Find a server's socket on an SSH host. Only used when none is configured.
//! The script looks for sockets and prints their paths. It starts and changes nothing.
use super::{Address, ssh_stderr::Diagnostic};
use crate::config::Kind;
use anyhow::{Context, Result, bail};
use std::{future::Future, process::Stdio, time::Duration};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

const MARK: &str = "corral-socket:";
const REX: &str = r#"
try "${REX_SERVER#unix://}"
[ -n "$REX_RUNTIME_DIR" ] && try "$REX_RUNTIME_DIR/server.sock"
[ -n "$XDG_RUNTIME_DIR" ] && try "$XDG_RUNTIME_DIR/rex/server.sock"
try "/run/user/$(id -u)/rex/server.sock"
try "$HOME/Library/Application Support/rex/server.sock"
try "$HOME/.local/state/rex/run/server.sock"
"#;
const HERDR: &str = r#"
try "$HC_SOCKET"
try "$(sed -n 's/^[[:space:]]*socket[[:space:]]*=[[:space:]]*["'\'']\([^"'\'']*\)["'\''].*/\1/p' "${XDG_CONFIG_HOME:-$HOME/.config}/herdr-core/config.toml" 2>/dev/null | head -n 1)"
s="${HC_SESSION:-default}"
[ -n "$XDG_RUNTIME_DIR" ] && try "$XDG_RUNTIME_DIR/herdr-core/$s.sock"
try "/run/user/$(id -u)/herdr-core/$s.sock"
try "${XDG_STATE_HOME:-$HOME/.local/state}/herdr-core/$s/$s.sock"
"#;

fn script(kind: Kind) -> String {
    let body = match kind {
        Kind::Rex => REX,
        Kind::Herdr => HERDR,
    };
    // A leading newline separates the answer from output of shell startup files.
    format!(
        "try() {{ if [ -S \"$1\" ]; then printf '\\n{MARK}%s\\n' \"$1\"; fi; }}\n{body}\nprintf '\\n{MARK}\\n'\n"
    )
}

/// Candidates in order of preference. None unless the script ran to its end.
fn answer(output: &str) -> Option<Vec<String>> {
    let mut paths: Vec<String> = Vec::new();
    for path in output.lines().filter_map(|l| l.strip_prefix(MARK)) {
        if path.is_empty() {
            return Some(paths);
        }
        if !paths.iter().any(|p| p == path) {
            paths.push(path.into());
        }
    }
    None
}

/// Name the server and path when nothing listens there, which arrives through
/// a forward as a bare connection reset. Also recognize the other server's
/// protocol, since a socket path does not tell which one is behind it.
fn explain(error: anyhow::Error, kind: Kind, path: Option<&str>) -> anyhow::Error {
    let text = format!("{error:#}");
    let any = |causes: &[&str]| causes.iter().any(|cause| text.contains(cause));
    if text.starts_with("SSH") {
        error
    } else if any(&["httparse", "HTTP format", "expected value at line"]) {
        anyhow::anyhow!("Another kind of server answers here, not {}", kind.name())
    } else if let Some(path) = path
        && any(&[
            "Connection reset",
            "Connection refused",
            "connection closed",
            "Handshake not finished",
            "Broken pipe",
        ])
    {
        anyhow::anyhow!("{} does not answer at {path}", kind.name())
    } else {
        error
    }
}

/// Connect to an address, looking up the socket first if it is not configured.
/// A server that was killed leaves its socket behind, so try each candidate.
pub(super) async fn connect<T, F>(
    address: &Address,
    kind: Kind,
    open: impl Fn(Address) -> F,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    let Address::Ssh { host, socket } = address else {
        return open(address.clone())
            .await
            .map_err(|e| explain(e, kind, None));
    };
    let paths = match socket {
        Some(path) => vec![path.clone()],
        None => sockets(host, kind).await?,
    };
    let mut first = None;
    for path in paths {
        let address = Address::Ssh {
            host: host.clone(),
            socket: Some(path.clone()),
        };
        match open(address).await {
            Ok(connected) => return Ok(connected),
            Err(e) => {
                first.get_or_insert_with(|| explain(e, kind, Some(&path)));
            }
        }
    }
    Err(first.unwrap_or_else(|| anyhow::anyhow!("{} is not running on {host}", kind.name())))
}

async fn sockets(host: &str, kind: Kind) -> Result<Vec<String>> {
    // Feed sh over stdin. The login shell may be fish or another non-POSIX shell.
    let mut child = Command::new("ssh")
        .args([
            "-T",
            "-oBatchMode=yes",
            "-oConnectTimeout=15",
            "-oControlMaster=no",
            "-oControlPath=none",
            "-oClearAllForwardings=yes",
            "-oRemoteCommand=none",
            "--",
            host,
            "sh -s",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Cannot run ssh")?;
    let stderr = Diagnostic::capture(child.stderr.take().expect("piped stderr"));
    let mut stdin = child.stdin.take().expect("piped stdin");
    let script = script(kind);
    let output = timeout(Duration::from_secs(30), async {
        // A refused login closes the pipe. The reason arrives on stderr.
        let _ = stdin.write_all(script.as_bytes()).await;
        drop(stdin);
        child.wait_with_output().await
    })
    .await
    .context("SSH · timed out")??;
    match answer(&String::from_utf8_lossy(&output.stdout)) {
        // Forwarding needs an absolute path without a colon.
        Some(mut paths) => {
            paths.retain(|p| p.starts_with('/') && !p.contains([':', '\u{fffd}']));
            Ok(paths)
        }
        None => match stderr.finish().await {
            Some(reason) => bail!("SSH · {reason}"),
            None => bail!("SSH · {host} closed the connection"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixListener, path::Path, process};

    fn find(kind: Kind, home: &Path, vars: &[(&str, &Path)]) -> String {
        let out = process::Command::new("sh")
            .arg("-c")
            .arg(script(kind))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", home)
            .envs(vars.iter().copied())
            .output()
            .unwrap();
        answer(&String::from_utf8(out.stdout).unwrap())
            .unwrap()
            .remove(0)
    }

    #[test]
    fn script_finds_each_documented_location() {
        // Socket paths are limited to about 100 bytes.
        let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let home = root.path();
        let bind = |path: &str| {
            let path = home.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            (UnixListener::bind(&path).unwrap(), path)
        };
        let (_a, mac) = bind("Library/Application Support/rex/server.sock");
        let (_b, run) = bind("run/rex/server.sock");
        let (_c, core) = bind("run/herdr-core/default.sock");
        let (_d, custom) = bind("custom.sock");
        let runtime = home.join("run");
        let xdg = [("XDG_RUNTIME_DIR", runtime.as_path())];
        assert_eq!(Path::new(&find(Kind::Rex, home, &xdg)), run);
        assert_eq!(Path::new(&find(Kind::Herdr, home, &xdg)), core);
        let vars = [("REX_SERVER", custom.as_path())];
        assert_eq!(Path::new(&find(Kind::Rex, home, &vars)), custom);
        std::fs::create_dir_all(home.join(".config/herdr-core")).unwrap();
        std::fs::write(
            home.join(".config/herdr-core/config.toml"),
            format!("socket = \"{}\" # mine\n", custom.display()),
        )
        .unwrap();
        assert_eq!(Path::new(&find(Kind::Herdr, home, &xdg)), custom);
        // A live server of the test runner's own user would win over this one.
        let uid = std::os::unix::fs::MetadataExt::uid(&home.metadata().unwrap());
        if !Path::new(&format!("/run/user/{uid}/rex/server.sock")).exists() {
            assert_eq!(Path::new(&find(Kind::Rex, home, &[])), mac);
        }
    }

    #[test]
    fn only_a_missing_server_is_called_missing() {
        let text = |error: anyhow::Error| explain(error, Kind::Rex, Some("/s")).to_string();
        let reset = std::io::Error::from_raw_os_error(nix::libc::ECONNRESET);
        assert_eq!(
            text(corral_rex::Error::Io(reset).into()),
            "rex does not answer at /s"
        );
        let missing = corral_herdr::Error::Disconnected;
        assert_eq!(text(missing.into()), "rex does not answer at /s");
        // A server that answered and gave a reason keeps it.
        let closed = corral_rex::Error::Closed(4001, "refused, too old".into());
        assert!(text(closed.into()).contains("too old"));
        let ssh = "SSH · ssh: connect to host x port 22: Connection refused";
        assert_eq!(text(anyhow::anyhow!(ssh)), ssh);
    }

    #[test]
    fn startup_noise_is_not_an_answer() {
        let found = |text| answer(text);
        assert_eq!(
            found(
                "Welcome\ncorral-socket:/a b\n\ncorral-socket:/c\ncorral-socket:/a b\ncorral-socket:\nbye"
            ),
            Some(vec!["/a b".into(), "/c".into()])
        );
        assert_eq!(found("corral-socket:\n"), Some(vec![]));
        assert_eq!(found("Welcome to corral\n"), None);
        assert_eq!(found("corral-socket:/cut-off\n"), None);
    }
}
