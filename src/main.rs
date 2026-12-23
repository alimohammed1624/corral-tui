use anyhow::{Context, Result, bail};
use clap::Parser;
use corral::{
    backend::{demo::Demo, *},
    graphics::Painter,
    terminal::Palette,
    ui::App,
};
use crossterm::{
    cursor::{SetCursorStyle as ShapeCmd, Show},
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture, Event as Input, PopKeyboardEnhancementFlags,
    },
    execute,
    style::ResetColor,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use nix::poll::{PollFd, PollFlags, poll};
use ratatui::{Terminal, backend::CrosstermBackend};
use serde::Deserialize;
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Read, Write},
    os::{fd::AsFd, unix::fs::OpenOptionsExt},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc,
    time,
};

#[derive(Parser)]
#[command(
    version,
    about,
    after_help = "Ctrl-b ?  Help    Ctrl-b d  Detach    Ctrl-b w  Switch\nConfig: $XDG_CONFIG_HOME/corral/config.toml"
)]
struct Cli {
    #[command(subcommand)]
    action: Option<corral::update::Action>,
    /// Disable background release checks and update notices
    #[arg(long)]
    no_update_check: bool,
    /// Run private local Bash shells without connecting to any server
    #[arg(long, conflicts_with_all = ["backend", "socket", "ssh"])]
    demo: bool,
    /// Select connections, e.g. herdr-core,local=rex (repeatable)
    #[arg(long, value_name = "[NAME=]KIND", value_delimiter = ',')]
    backend: Vec<String>,
    /// Set a local or remote Unix socket (repeatable)
    #[arg(long, value_name="NAME=PATH",value_parser=setting)]
    socket: Vec<(String, String)>,
    /// Forward a remote socket over OpenSSH (repeatable, requires a socket)
    #[arg(long, value_name="NAME=HOST",value_parser=setting)]
    ssh: Vec<(String, String)>,
    /// Write connection and error logs under $XDG_STATE_HOME/corral
    #[arg(long)]
    log: bool,
}
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    update_check: bool,
    prefix: String,
    sidebar_width: u16,
    backends: Vec<String>,
    sockets: std::collections::HashMap<String, String>,
    ssh: std::collections::HashMap<String, String>,
    log: bool,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            prefix: "ctrl-b".into(),
            sidebar_width: 24,
            backends: vec!["herdr-core".into(), "rex".into()],
            sockets: Default::default(),
            ssh: Default::default(),
            update_check: true,
            log: false,
        }
    }
}
fn xdg(var: &str, default: &str) -> Result<PathBuf> {
    let base = env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(default)))
        .context("Set HOME or an XDG path")?;
    Ok(base.join("corral"))
}
impl Config {
    fn read() -> Result<Self> {
        let path = xdg("XDG_CONFIG_HOME", ".config")?.join("config.toml");
        let read = || -> Result<Self> {
            let mut file = match File::options()
                .read(true)
                .custom_flags(nix::libc::O_NONBLOCK)
                .open(&path)
            {
                Ok(file) => file,
                // A dangling symlink is a broken configuration, not a request for defaults.
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound
                        && fs::symlink_metadata(&path)
                            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
                {
                    return Ok(Self::default());
                }
                Err(e) => return Err(e.into()),
            };
            anyhow::ensure!(file.metadata()?.is_file(), "expected a regular file");
            let mut raw = String::new();
            file.read_to_string(&mut raw)?;
            Ok(toml::from_str(&raw)?)
        };
        read().with_context(|| format!("Invalid configuration at {}", path.display()))
    }
    fn key(&self) -> Result<char> {
        let value = self.prefix.to_ascii_lowercase();
        let Some(c) = value
            .strip_prefix("ctrl-")
            .or_else(|| value.strip_prefix("c-"))
            .filter(|s| s.len() == 1)
            .and_then(|s| s.chars().next())
            .filter(|c| c.is_ascii_lowercase() || *c == '[')
        else {
            bail!("prefix must be ctrl- followed by a letter")
        };
        if matches!(c, 'i' | 'm' | '[') {
            bail!(
                "Ctrl-{c} is indistinguishable from Tab, Enter or Esc on legacy terminals and tmux. Choose another prefix, such as ctrl-b"
            )
        }
        Ok(c)
    }
}
fn log_file() -> Result<File> {
    let dir = xdg("XDG_STATE_HOME", ".local/state")?;
    fs::create_dir_all(&dir)?;
    let log = OpenOptions::new()
        .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW)
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join("corral.log"))?;
    anyhow::ensure!(log.metadata()?.is_file(), "log destination is not a file");
    Ok(log)
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static KITTY_LAYER: AtomicBool = AtomicBool::new(false);
static KEYBOARD: AtomicBool = AtomicBool::new(false);
fn drain_until(timeout: Duration, mut done: impl FnMut(&[u8]) -> bool) -> bool {
    let stdin = io::stdin();
    let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 4096];
    while Instant::now() < deadline {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u16;
        match poll(&mut fds, left.max(1)) {
            Err(nix::errno::Errno::EINTR) => continue,
            Ok(1)
                if fds[0]
                    .revents()
                    .is_some_and(|e| e.contains(PollFlags::POLLIN)) => {}
            _ => break,
        }
        match nix::unistd::read(stdin.as_fd(), &mut buf) {
            Err(nix::errno::Errno::EINTR) => continue,
            Ok(0) | Err(_) => break,
            Ok(n) if done(&buf[..n]) => return true,
            _ => (),
        }
    }
    false
}

struct Guard;
impl Guard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        ACTIVE.store(true, Ordering::SeqCst);
        let guard = Guard;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(guard)
    }
    fn start_layer() -> io::Result<()> {
        // Register cleanup first, including errors partway through setup.
        KITTY_LAYER.store(true, Ordering::SeqCst);
        corral::graphics::enable_layer(&mut io::stdout().lock())
    }
    fn restore() {
        if !ACTIVE.swap(false, Ordering::SeqCst) {
            return;
        }
        let mut out = io::stdout();
        let _ = execute!(out, terminal::EndSynchronizedUpdate);
        if KEYBOARD.swap(false, Ordering::SeqCst) {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
        }
        let _ = execute!(
            out,
            DisableMouseCapture,
            DisableFocusChange,
            DisableBracketedPaste
        );
        if KITTY_LAYER.swap(false, Ordering::SeqCst) {
            let _ = corral::graphics::disable_layer(&mut out);
        }
        let _ = execute!(
            out,
            ResetColor,
            ShapeCmd::DefaultUserShape,
            Show,
            LeaveAlternateScreen
        );
        // DSR is ordered after the mode resets. Keep reading in raw
        // mode through the exact reply, including across split reads.
        // A quiet interval cannot establish this ordering on a busy tty.
        let mut matched = 0;
        let status = b"\x1b[0n";
        let acknowledged = out.write_all(b"\x1b[5n").and_then(|_| out.flush()).is_ok()
            && drain_until(Duration::from_secs(2), |data| {
                for &b in data {
                    if b == status[matched] {
                        matched += 1;
                        if matched == status.len() {
                            return true;
                        }
                    } else {
                        matched = usize::from(b == status[0]);
                    }
                }
                false
            });
        if !acknowledged {
            // Unsupported query, hangup or unresponsive outer terminal.
            // Flush pending reports and hand control back even if the
            // terminal never replies. A still-later reply is possible.
            // SAFETY: this only discards queued input on our controlling tty.
            unsafe {
                nix::libc::tcflush(nix::libc::STDIN_FILENO, nix::libc::TCIFLUSH);
            }
        }
        let _ = terminal::disable_raw_mode();
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        Self::restore()
    }
}

// Probe before starting asynchronous reads. DA terminates the reply on terminals
// which ignore unknown APCs. Preserve ordinary early keystrokes.
#[derive(Default)]
struct Probe {
    graphics: bool,
    native_kitty: bool,
    awaiting_version: bool,
    keyboard: bool,
    widths: bool,
    early: Vec<u8>,
}

fn probe(palette: &mut Palette) -> Result<Probe> {
    let mut result = Probe::default();
    let mut out = io::stdout();
    // tmux and screen use APC for the window title. A graphics query
    // would show up in the status bar and cannot reach the outer emulator.
    // SSH often forwards only TERM.
    let term = env::var("TERM").unwrap_or_default();
    if env::var_os("TMUX").is_none()
        && env::var_os("STY").is_none()
        && !term.starts_with("tmux")
        && !term.starts_with("screen")
    {
        // XTVERSION identifies the renderer even over SSH or with a
        // generic TERM. Graphics support is a separate capability.
        result.awaiting_version = true;
        write!(out, "\x1b[>q\x1b_Ga=q,i=4288711,s=1,v=1,f=24;AAAA\x1b\\")?;
        // Test explicit grapheme widths with a double-cell space and CPR.
        write!(out, "\x1b[H\x1b]66;w=2; \x07\x1b[6n\x1b[H")?;
    }
    for code in 10..=12 {
        write!(out, "\x1b]{code};?\x1b\\")?;
    }
    write!(out, "\x1b[?u")?;
    let stdin = io::stdin();
    let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
    // Keep each batch of replies below the tty's input buffer. A burst of
    // 256 colour replies can otherwise lose an OSC introducer under load
    // and expose the remaining RGB digits to the shell as keystrokes.
    let until = Instant::now() + Duration::from_secs(2);
    let mut data = vec![];
    for first in (0..256).step_by(64) {
        if Instant::now() >= until {
            break;
        }
        let start = data.len();
        for index in first..first + 64 {
            write!(out, "\x1b]4;{index};?\x1b\\")?;
        }
        write!(out, "\x1b[c")?;
        out.flush()?;
        while Instant::now() < until && data.len() < 32768 {
            let left = until.saturating_duration_since(Instant::now()).as_millis() as u16;
            if poll(&mut fds, left)? == 0 {
                break;
            }
            // Never let stdio read ahead into a private buffer.
            let mut buf = [0; 4096];
            let n = nix::unistd::read(stdin.as_fd(), &mut buf)?;
            if n == 0 {
                break;
            }
            data.extend_from_slice(&buf[..n]);
            let batch = &data[start..];
            if batch.windows(3).enumerate().any(|(i, s)| {
                s == b"\x1b[?"
                    && batch[i + 3..].iter().find(|&&b| (0x40..=0x7e).contains(&b)) == Some(&b'c')
            }) {
                break;
            }
        }
    }
    let mut rest = &data[..];
    while !rest.is_empty() {
        if let Some(osc) = rest.strip_prefix(b"\x1b]")
            && let Some(end) = osc.iter().position(|&c| matches!(c, 7 | 27))
            && (osc[end] == 7 || osc.get(end + 1) == Some(&b'\\'))
            && palette.record(&osc[..end]).is_some()
        {
            rest = &osc[end + if osc[end] == 7 { 1 } else { 2 }..];
        } else if result.awaiting_version && rest.starts_with(b"\x1bP>|") {
            let Some(end) = rest.windows(2).position(|s| s == b"\x1b\\") else {
                result.early.extend_from_slice(rest);
                break;
            };
            result.native_kitty = rest[4..end].starts_with(b"kitty(") && rest[end - 1] == b')';
            result.awaiting_version = false;
            rest = &rest[end + 2..];
        } else if rest.starts_with(b"\x1b_Gi=4288711;") {
            let Some(end) = rest.windows(2).position(|s| s == b"\x1b\\") else {
                result.early.extend_from_slice(rest);
                break;
            };
            result.graphics |= rest[..end] == *b"\x1b_Gi=4288711;OK";
            rest = &rest[end + 2..];
        } else if rest.starts_with(b"\x1b[1;") && rest.get(5) == Some(&b'R') {
            result.widths = rest[4] == b'3';
            rest = &rest[6..];
        } else if rest.starts_with(b"\x1b[?") {
            let Some(end) = rest.iter().skip(3).position(|b| b.is_ascii_alphabetic()) else {
                result.early.extend_from_slice(rest);
                break;
            };
            result.keyboard |= rest[end + 3] == b'u';
            if rest[end + 3] == b'c' {
                result.awaiting_version = false;
            }
            rest = &rest[end + 4..];
        } else {
            result.early.push(rest[0]);
            rest = &rest[1..]
        }
    }
    Ok(result)
}

fn cursor(c: Cursor) -> ShapeCmd {
    match (c.shape, c.blinking) {
        (Shape::Default, _) => ShapeCmd::DefaultUserShape,
        (Shape::Block, false) => ShapeCmd::SteadyBlock,
        (Shape::Block, true) => ShapeCmd::BlinkingBlock,
        (Shape::Bar, false) => ShapeCmd::SteadyBar,
        (Shape::Bar, true) => ShapeCmd::BlinkingBar,
        (Shape::Underline, false) => ShapeCmd::SteadyUnderScore,
        (Shape::Underline, true) => ShapeCmd::BlinkingUnderScore,
    }
}
fn pixel_size() -> (u16, u16) {
    terminal::window_size()
        .ok()
        .and_then(|s| {
            Some((
                s.width.checked_div(s.columns)?,
                s.height.checked_div(s.rows)?,
            ))
        })
        .filter(|&(w, h)| w > 0 && h > 0)
        .unwrap_or((8, 16))
}

fn setting(value: &str) -> std::result::Result<(String, String), String> {
    value
        .split_once('=')
        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        .map(|(k, v)| (k.into(), v.into()))
        .ok_or_else(|| "expected NAME=VALUE".into())
}

fn connections(specs: &[String]) -> Result<Vec<(&str, &str)>> {
    anyhow::ensure!(!specs.is_empty(), "Expected at least one backend");
    let mut names = std::collections::HashSet::new();
    let mut connections = Vec::new();
    for spec in specs {
        let (key, kind) = spec.split_once('=').unwrap_or((spec, spec));
        if key.is_empty() || key.trim() != key || corral::clean(key) != key || !names.insert(key) {
            bail!("Empty, invalid or duplicate connection name {key:?}")
        }
        if !matches!(kind, "herdr-core" | "rex") {
            bail!("Unknown backend {kind:?}, expected herdr-core or rex")
        }
        connections.push((key, kind));
    }
    Ok(connections)
}

fn validate_settings<'a>(
    connections: &[(&str, &str)],
    source: &str,
    settings: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for (key, value) in settings {
        if !connections.iter().any(|(name, _)| *name == key) {
            let (closest, _) = connections
                .iter()
                .min_by_key(|(name, _)| strsim::osa_distance(key, name))
                .unwrap();
            bail!("No backend named {key:?} in {source}. Did you mean {closest:?}?")
        }
        if !seen.insert(key) {
            bail!("Duplicate {source} setting for {key:?}")
        }
        if value.trim().is_empty() || value.contains(char::is_control) {
            bail!("Empty or invalid {source} value for {key:?}")
        }
        if matches!(source, "[ssh]" | "--ssh")
            && (value.starts_with('-') || value.contains(char::is_whitespace))
        {
            bail!("Invalid SSH host for {key}")
        }
    }
    Ok(())
}

fn register(cli: &Cli, config: &Config) -> Result<Vec<Box<dyn Backend>>> {
    // Validate each source against its own connection list before applying overrides.
    let mut specs = connections(&config.backends)?;
    validate_settings(&specs, "[ssh]", &config.ssh)?;
    validate_settings(&specs, "[sockets]", &config.sockets)?;
    if !cli.backend.is_empty() {
        specs = connections(&cli.backend)?;
    }
    validate_settings(&specs, "--ssh", cli.ssh.iter().map(|(k, v)| (k, v)))?;
    validate_settings(&specs, "--socket", cli.socket.iter().map(|(k, v)| (k, v)))?;
    let mut sockets = config.sockets.clone();
    sockets.extend(cli.socket.iter().cloned());
    let mut ssh = config.ssh.clone();
    ssh.extend(cli.ssh.iter().cloned());
    let mut adapters: Vec<Box<dyn Backend>> = Vec::new();
    for (key, kind) in specs {
        let name = key.to_owned();
        let address = match (ssh.get(key), sockets.get(key)) {
            (Some(host), path) => {
                let socket = path
                    .filter(|p| p.starts_with('/') && !p.contains(':'))
                    .with_context(|| {
                        format!("Set an absolute remote socket with --socket {key}=/path")
                    })?;
                Address::Ssh {
                    host: host.clone(),
                    socket: socket.clone(),
                }
            }
            (None, Some(path)) => Address::Socket(match path.strip_prefix("~/") {
                Some(rest) => env::home_dir()
                    .context("Cannot expand ~/ without a home directory")?
                    .join(rest.trim_start_matches('/')),
                None => path.into(),
            }),
            (None, None) => Address::Local,
        };
        adapters.push(match kind {
            "herdr-core" => Box::new(herdr::Herdr { name, address }),
            "rex" => Box::new(rex::Rex { name, address }),
            _ => unreachable!("validated by connections"),
        });
    }
    if cli.demo {
        return Ok(vec![Box::new(Demo::default())]);
    }
    Ok(adapters)
}

// Work on at most one chunk before polling the tty and frame clock again.
// Prioritize the first focused update within each bounded batch. Never pass
// an attach, resize, reset or topology barrier, or reorder one pane's bytes.
async fn next_event(
    events: &mut mpsc::Receiver<(usize, Event)>,
    batch: &mut Vec<(usize, Event)>,
    focus: Option<&Id>,
) -> Option<(usize, Event)> {
    if batch.is_empty() && events.recv_many(batch, 4).await == 0 {
        return None;
    }
    let next = batch
        .iter()
        .take_while(|(_, event)| matches!(event, Event::Terminal(_, Output::Live(_))))
        .position(|(_, event)| matches!(event,Event::Terminal(id,_) if Some(id)==focus))
        .unwrap_or(0);
    Some(batch.remove(next))
}

fn install_panic_hook() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        Guard::restore();
        hook(panic)
    }));
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<std::process::ExitCode> {
    match run().await {
        Err(e)
            if !io::stdout().is_terminal()
                && e.downcast_ref::<io::Error>().is_some_and(hung_up) =>
        {
            Ok(std::process::ExitCode::SUCCESS)
        }
        result => result,
    }
}
fn hung_up(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(nix::libc::EIO | nix::libc::ENXIO | nix::libc::ENOTTY | nix::libc::EPIPE)
    )
}
// Ratatui's destructor tries to show the cursor and logs a write failure
// to stderr, which is commonly the very same lost tty.
struct TtyOutput;
impl Write for TtyOutput {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match io::stdout().write(data) {
            Err(e) if hung_up(&e) => Ok(data.len()),
            other => other,
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match io::stdout().flush() {
            Err(e) if hung_up(&e) => Ok(()),
            other => other,
        }
    }
}
// A short queue per adapter bridges a full shared channel. Never gate
// reading the tty on one writer, including during reconnect or shutdown.
#[derive(Default)]
struct Backlog {
    requests: std::collections::VecDeque<Request>,
    usage: std::collections::HashMap<Id, (usize, usize)>,
    controls: usize,
}
impl Backlog {
    fn input(req: &Request) -> Option<(&Id, usize)> {
        match req {
            Request::Input(id, b) | Request::Pointer(id, b) | Request::AutomaticInput(id, b) => {
                Some((id, b.len()))
            }
            Request::Paste(id, text) => Some((id, text.len())),
            Request::FocusReport(id, _) => Some((id, 3)),
            _ => None,
        }
    }
    fn push(&mut self, req: Request) -> Result<(), Box<Request>> {
        if let Some((id, size)) = Self::input(&req) {
            let (count, bytes) = self.usage.entry(id.clone()).or_default();
            if req.is_motion()
                && let Some(last) = self.requests.back()
                && last.is_motion()
                && let Some((owner, n)) = Self::input(last)
                && owner == id
            {
                self.requests.pop_back();
                *bytes -= n;
                *count -= 1;
            }
            if *count >= INPUT_REQUESTS || size > INPUT_BYTES - *bytes {
                return Err(Box::new(req));
            }
            *count += 1;
            *bytes += size;
        } else if self.controls >= INPUT_REQUESTS {
            return Err(Box::new(req));
        } else {
            self.controls += 1;
        }
        self.requests.push_back(req);
        Ok(())
    }
    fn pop(&mut self) -> Request {
        let req = self.requests.pop_front().unwrap();
        if let Some((id, n)) = Self::input(&req) {
            let (count, bytes) = self.usage.get_mut(id).unwrap();
            *count -= 1;
            *bytes -= n;
            if *count == 0 {
                self.usage.remove(id);
            }
        } else {
            self.controls -= 1;
        }
        req
    }
    fn invalidate(&mut self, event: &Event) -> bool {
        if self.requests.is_empty() {
            return false;
        }
        let len = self.requests.len();
        match event {
            Event::Connection(
                Connection::Disconnected(_) | Connection::Reconnecting | Connection::Connecting,
            ) => {
                self.usage.clear();
                self.requests.retain(|r| Self::input(r).is_none())
            }
            Event::Stale(id, Some(_)) => {
                self.usage.remove(id);
                self.requests
                    .retain(|r| Self::input(r).is_none_or(|(owner, _)| owner != id))
            }
            Event::Tree(sessions) => {
                let live: std::collections::HashSet<_> = sessions
                    .iter()
                    .flat_map(|s| &s.tabs)
                    .flat_map(|t| t.root.panes())
                    .map(|p| &p.id)
                    .collect();
                self.usage.retain(|owner, _| live.contains(owner));
                self.requests
                    .retain(|r| Self::input(r).is_none_or(|(owner, _)| live.contains(owner)));
            }
            _ => (),
        }
        self.requests.len() != len
    }
}

fn enable_input(keyboard: bool) -> Result<()> {
    if keyboard {
        // Crossterm's bitflags omit REPORT_ASSOCIATED_TEXT (16).
        KEYBOARD.store(true, Ordering::SeqCst);
        io::stdout().write_all(b"\x1b[>31u")?;
        io::stdout().flush()?;
    }
    execute!(
        io::stdout(),
        EnableMouseCapture,
        EnableFocusChange,
        EnableBracketedPaste
    )?;
    Ok(())
}

// Drain each adapter independently. Traffic from a busy PTY is not
// progress, and a healthy worker cannot prolong a stalled peer's grace.
#[derive(Default)]
struct Drain {
    progress: Option<Instant>,
    finished: bool,
}
impl Drain {
    fn observe(&mut self, event: &Event) -> bool {
        if matches!(
            event,
            Event::DeliveryProgress
                | Event::Created(..)
                | Event::Closed(..)
                | Event::Attached(..)
                | Event::PasteBoundary(..)
        ) {
            self.progress = Some(Instant::now());
        }
        matches!(
            event,
            Event::Created(_, Err(_))
                | Event::Closed(_, Err(_))
                | Event::Attached(_, Err(_))
                | Event::InputRejected(..)
                | Event::Error(_)
                | Event::Connection(Connection::Disconnected(_) | Connection::Reconnecting)
        )
    }
    fn expired(&self, start: Instant) -> bool {
        start.elapsed() >= Duration::from_secs(30)
            || self.progress.unwrap_or(start).elapsed() >= Duration::from_secs(5)
    }
}
// Keep at most a single tty read pending. A command and its confirmation
// can share a read, but destructive actions still require a visible prompt.
fn dispatch_input(
    app: &mut App,
    keys: &mut std::collections::VecDeque<corral::input::Outer>,
    exit_key: &mut Option<u32>,
    mut painted: bool,
) {
    use corral::input::Outer;
    use crossterm::event::KeyEventKind;
    while let Some(next) = keys.front() {
        if !painted && app.needs_frame(next) {
            app.dirty = true;
            break;
        }
        painted = false;
        let event = keys.pop_front().unwrap();
        if let Outer::Key(k) = &event
            && k.kind == KeyEventKind::Release
            && *exit_key == Some(k.number)
        {
            *exit_key = None;
        }
        if app.quit && app.sending {
            continue;
        }
        let pressed = match &event {
            Outer::Key(k) if k.enhanced && k.kind == KeyEventKind::Press => Some(k.number),
            _ => None,
        };
        app.outer(event);
        if app.quit {
            *exit_key = pressed;
            if !app.sending {
                app.begin_detach();
            }
        }
    }
}
async fn run() -> Result<std::process::ExitCode> {
    let cli = Cli::parse();
    // RLIMIT_FSIZE delivers SIGXFSZ as well as EFBIG. Catch the signal
    // before any file writes, including cache writes by background tasks.
    // Unlike SIG_IGN this handler is reset on exec for child programs.
    let _file_limit = signal(SignalKind::from_raw(libc::SIGXFSZ))?;
    let state = xdg("XDG_STATE_HOME", ".local/state").ok();
    if let Some(action) = cli.action {
        action.run(state).await?;
        return Ok(std::process::ExitCode::SUCCESS);
    }
    let config = Config::read()?;
    let prefix = config.key()?;
    let adapters = register(&cli, &config)?;
    let log = (cli.log || config.log).then(log_file).transpose();
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("corral requires an interactive terminal")
    }
    use nix::libc;
    let mut stop = signal(SignalKind::from_raw(libc::SIGTSTP))?;
    // Register before changing tty flags. Synchronous faults cannot safely
    // run terminal I/O. Handle asynchronously delivered termination signals.
    let mut exit_status = std::process::ExitCode::SUCCESS;
    let signals = [
        libc::SIGUSR1,
        libc::SIGUSR2,
        libc::SIGALRM,
        libc::SIGXCPU,
        libc::SIGQUIT,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGVTALRM,
        libc::SIGPROF,
        libc::SIGABRT,
    ];
    let mut terminating = signals
        .into_iter()
        .map(|n| signal(SignalKind::from_raw(n)))
        .collect::<io::Result<Vec<_>>>()?;
    install_panic_hook();
    let _guard = Guard::enter()?;
    let mut palette = Palette::default();
    let Probe {
        graphics: kitty,
        native_kitty,
        awaiting_version,
        keyboard,
        widths,
        early,
    } = probe(&mut palette)?;
    enable_input(keyboard)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(TtyOutput))?;
    // Terminal::clear queries the cursor through a second input reader.
    // Do not let it consume early keystrokes or parts of late OSC replies.
    execute!(
        io::stdout(),
        terminal::Clear(terminal::ClearType::All),
        crossterm::cursor::MoveTo(0, 0)
    )?;
    if native_kitty && kitty {
        Guard::start_layer()?;
    }
    let mut painter = Painter::default();

    let mut app = App::for_backends(&adapters, prefix, config.sidebar_width);
    let mut log = log.unwrap_or_else(|e| {
        app.notice(&format!("Cannot open log · {e}"));
        None
    });
    if let Ok(home) = env::var("HOME") {
        app.set_local_home(&home, |id| {
            cli.demo
                || (!config.ssh.contains_key(id) && !cli.ssh.iter().any(|(name, _)| name == id))
        });
    }
    let (palette_tx, palette_rx) = tokio::sync::watch::channel(palette.clone());
    app.palette = palette;
    app.palette_tx = Some(palette_tx);
    app.kitty = kitty;
    app.native_kitty = native_kitty;
    app.cell = pixel_size();
    app.local_demo = cli.demo;
    if !cli.demo
        && let Some(dir) = state.clone()
    {
        app.restore_position(
            dir,
            if cli.backend.is_empty() {
                &config.backends
            } else {
                &cli.backend
            },
        );
    }
    if corral::update::enabled(cli.no_update_check, config.update_check)
        && let Some(dir) = state
    {
        app.enable_updates(dir);
    }
    let mut senders = vec![];
    let mut workers = vec![];
    // A queued PTY read can cost a full frame in a debug build. Keep the
    // backlog small at every hop so the focused shell's echo gets a turn.
    let (bus, mut events) = mpsc::channel::<(usize, Event)>(4);
    for (i, backend) in adapters.into_iter().enumerate() {
        let (tx, rx) = mpsc::channel(512);
        senders.push(Some(tx.clone()));
        let client = tx.downgrade();
        tx.send(Request::List).await?;
        tx.send(Request::Subscribe).await?;
        let (out, mut incoming) = mpsc::channel(2);
        let relay = bus.clone();
        let task = tokio::spawn(backend.run_with_palette(rx, out, palette_rx.clone()));
        workers.push(tokio::spawn(async move {
            while let Some(event) = incoming.recv().await {
                const CHUNK: usize = 16384;
                if let Event::Terminal(id, Output::Live(bytes) | Output::Replay(bytes)) = &event
                    && bytes.len() > CHUNK
                {
                    let live = matches!(event, Event::Terminal(_, Output::Live(_)));
                    for chunk in bytes.chunks(CHUNK) {
                        let out = if live {
                            Output::Live(chunk.to_vec())
                        } else {
                            Output::Replay(chunk.to_vec())
                        };
                        if relay
                            .send((i, Event::Terminal(id.clone(), out)))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    continue;
                }
                if relay.send((i, event)).await.is_err() {
                    return;
                }
            }
            let reason = match task.await {
                Ok(Ok(())) if client.strong_count() == 0 => return,
                Ok(Ok(())) => "Connection closed".into(),
                Ok(Err(e)) => e.to_string(),
                Err(e) => e.to_string(),
            };
            let _ = relay
                .send((i, Event::Connection(Connection::Disconnected(reason))))
                .await;
        }));
    }
    drop(bus);
    // Open a separate file description so O_NONBLOCK cannot affect the shell.
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY);
    let tty = options
        .open("/dev/stdin")
        .or_else(|_| options.open("/dev/tty"))?;
    // SAFETY: AsyncFd exclusively owns this File until deregistration.
    let input = unsafe { tokio::io::unix::AsyncFd::register(tty) }?;
    let mut resize = signal(SignalKind::window_change())?;
    let mut parser = corral::input::Parser::default();
    if awaiting_version {
        parser.expect_version();
    }
    let mut backlog: Vec<_> = senders.iter().map(|_| Backlog::default()).collect();
    let mut batch = Vec::with_capacity(4);
    let mut last_frame = terminal::size()?;
    let mut last_bell: Option<Instant> = None;
    let mut shape = ShapeCmd::DefaultUserShape;
    let mut buf = [0; 16384];
    app.enhanced_keyboard = keyboard;
    use corral::input::Outer;
    use crossterm::event::KeyEventKind;
    let mut exit_key = None;
    let mut start = None;
    let mut drains: Vec<_> = workers.iter().map(|_| Drain::default()).collect();
    let mut clean = false;
    // The first tty read can arrive during probing. Route it through the
    // same startup holding policy as subsequent input.
    let mut keys = std::collections::VecDeque::new();
    parser.push(&early, |event| keys.push_back(event));
    dispatch_input(&mut app, &mut keys, &mut exit_key, false);
    let mut interval = time::interval(Duration::from_millis(16));
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        let mut painted = false;
        tokio::select! {
            (_,index,_)=futures_util::future::select_all(terminating.iter_mut().map(|sig| Box::pin(sig.recv())))=>{
                exit_status=std::process::ExitCode::from(128+signals[index] as u8);
                break
            },
            _=stop.recv()=>{
                app.input(Input::FocusLost);
                painter.update(&mut io::stdout(), vec![])?;
                Guard::restore();
                // SAFETY: SIGSTOP has no signal handler. Execution resumes
                // immediately after raise only once the job receives SIGCONT.
                if unsafe {libc::raise(libc::SIGSTOP)} != 0 {return Err(io::Error::last_os_error().into())}
                terminal::enable_raw_mode()?;
                ACTIVE.store(true,Ordering::SeqCst);
                execute!(io::stdout(),EnterAlternateScreen)?;
                enable_input(keyboard)?;
                terminal=Terminal::new(CrosstermBackend::new(TtyOutput))?;
                execute!(io::stdout(),terminal::Clear(terminal::ClearType::All),crossterm::cursor::MoveTo(0,0))?;
                app.cell=pixel_size();
                app.input(Input::FocusGained);
            }
            n=input.async_io(tokio::io::Interest::READABLE, |mut file| file.read(&mut buf)),if keys.is_empty()=>{
                let n=n?;
                if n==0 {break}
                // SIGWINCH and an answer can arrive in the same poll cycle.
                let (cols,rows)=terminal::size()?;
                if (cols, rows) != last_frame {app.input(Input::Resize(cols, rows));}
                parser.push(&buf[..n],|event|keys.push_back(event));
            }
            _=resize.recv()=>{
                app.cell=pixel_size();
                painter.update(&mut io::stdout(), vec![])?;
                let (cols,rows)=terminal::size()?;
                app.input(Input::Resize(cols,rows));
            }
            _=interval.tick()=>{
                if keys.is_empty(){parser.expire(|e|keys.push_back(e));}
                app.tick();
                if app.dirty {
                    if app.focused_bell() && last_bell.is_none_or(|at| at.elapsed() >= Duration::from_millis(250)) {
                        execute!(io::stdout(), crossterm::style::Print('\x07'))?;
                        last_bell=Some(Instant::now());
                    }
                    let kitty=app.kitty;
                    if kitty {execute!(io::stdout(),terminal::BeginSynchronizedUpdate)?;}
                    terminal.try_draw(|f| -> io::Result<()> {
                        let size = (f.area().width, f.area().height);
                        // Ratatui clears the outer screen on resize before this
                        // callback. Also handle a late graphics probe reply.
                        if app.native_kitty && kitty && (size != last_frame || !KITTY_LAYER.load(Ordering::SeqCst)) {
                            Guard::start_layer()?;
                        }
                        last_frame = size;
                        app.draw(f);
                        app.encode_frame(f, widths);
                        // Install virtual placements before the corresponding
                        // placeholder glyphs reach Kitty, in the same frame.
                        if kitty {
                            painter.update(&mut io::stdout().lock(),std::mem::take(&mut app.draws))?;
                        }
                        Ok(())
                    })?;
                    let next = app.cursor.map(cursor).unwrap_or(ShapeCmd::DefaultUserShape);
                    if next != shape {
                        execute!(io::stdout(),next)?;
                        shape = next;
                    }
                    if kitty {execute!(io::stdout(),terminal::EndSynchronizedUpdate)?;}
                }
                painted=true;
            }
            Some((i,event))=next_event(&mut events,&mut batch,app.focused_id())=>{
                if let Some(file)=&mut log {
                    let result=match &event {
                        Event::Connection(state)=>writeln!(file,"backend {i} {state:?}"),
                        Event::Error(msg)|Event::Closed(_,Err(msg))=>writeln!(file,"backend {i} error {}",corral::clean(msg)),
                        _=>Ok(())
                    };
                    if let Err(e) = result {
                        log = None;
                        app.notice(&format!("Cannot write log · {e}"));
                    }
                }
                if app.sending {
                    app.delivery_failed |= drains[i].observe(&event);
                }
                // After closing the sender only acknowledgements matter.
                // No more screen events can generate requests.
                if senders[i].is_some() || matches!(event,Event::PasteBoundary(..)) {
                    if backlog[i].invalidate(&event) {
                        app.delivery_failed |= app.sending;
                        app.notice("Pane unavailable · queued input not sent");
                    }
                    if !matches!(event,Event::DeliveryProgress){app.event(i,event)}
                }
            }
        }
        dispatch_input(&mut app, &mut keys, &mut exit_key, painted);
        if painted {
            app.poll_updates();
        }
        if app.quit {
            if app.sending {
                break;
            }
            app.begin_detach();
        }
        if app.sending {
            let since = *start.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(150) && !app.show_sending {
                app.show_sending = true;
                app.dirty = true;
            }
        }
        if let Some(data) = app.clipboard.take() {
            write!(io::stdout(), "\x1b]52;c;{data}\x07")?;
            io::stdout().flush()?;
        }
        for (i, req) in std::mem::take(&mut app.outbox) {
            if senders[i].is_none() {
                continue;
            }
            if let Err(req) = backlog[i].push(req) {
                app.delivery_failed |= app.sending;
                if let Request::Create(token, _) = *req {
                    app.event(i, Event::Created(token, Err("Request queue full".into())));
                } else if let Request::Close { token, .. } = *req {
                    app.event(i, Event::Closed(token, Err("Request queue full".into())));
                } else {
                    app.notice("Request queue full · request not sent");
                }
            }
        }
        for (q, tx) in backlog.iter_mut().zip(&senders) {
            let Some(tx) = tx else { continue };
            while !q.requests.is_empty() {
                match tx.try_reserve() {
                    Ok(permit) => permit.send(q.pop()),
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        app.delivery_failed |= app.sending;
                        *q = Backlog::default();
                        app.notice("Backend disconnected · request not sent");
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => break,
                }
            }
        }
        if let Some(since) = start {
            for (i, drain) in drains.iter_mut().enumerate() {
                if drain.finished {
                    continue;
                }
                let waiting = app.waiting_for_delivery(i) || !backlog[i].requests.is_empty();
                let offline = app.offline(i);
                if !waiting || offline {
                    // Closing the channel asks the worker to finish every
                    // accepted write, including its final acknowledgement.
                    senders[i].take();
                }
                if workers[i].is_finished() || offline {
                    app.delivery_failed |= waiting;
                    drain.finished = true;
                    if offline {
                        workers[i].abort();
                    }
                } else if drain.expired(since) {
                    app.delivery_failed = true;
                    senders[i].take();
                    workers[i].abort();
                    drain.finished = true;
                }
            }
            if drains.iter().all(|d| d.finished) && events.is_empty() && batch.is_empty() {
                clean = true;
                break;
            }
        }
    }
    if !app.sending {
        // Signals and tty EOF never wait on a backend. Offer the closing
        // markers and releases without overtaking an older queued write.
        app.begin_detach();
        for (i, req) in std::mem::take(&mut app.outbox) {
            if !backlog[i].requests.is_empty()
                || senders[i]
                    .as_ref()
                    .is_none_or(|tx| tx.try_send(req).is_err())
            {
                app.delivery_failed = true;
            }
        }
        app.delivery_failed |= backlog.iter().any(|q| !q.requests.is_empty())
            || (0..workers.len()).any(|i| app.waiting_for_delivery(i));
        drop(senders);
        clean = true;
    }
    painter.update(&mut io::stdout(), vec![])?;
    drop(input);
    if let Some(number) = exit_key {
        // Allow a normal key-up to arrive before leaving enhanced mode.
        // Never make a held key (or synthetic input) block detaching.
        drain_until(Duration::from_millis(250), |bytes| {
            let mut released = false;
            parser.push(bytes, |event| {
                released |= matches!(event, Outer::Key(k)
                    if k.kind == KeyEventKind::Release && k.number == number);
            });
            released
        });
    }
    Guard::restore();
    app.save_position();
    if app.delivery_failed
        || app.paste_aborted
        || app.paste_outstanding()
        || app.unsent_releases()
        || app.waiting_for_input()
        || !clean
    {
        let what = if app.paste_aborted {
            "incomplete paste was not sent"
        } else if app.paste_outstanding() {
            "paste may be unfinished, subsequent input may be missing"
        } else if app.unsent_releases() {
            "some key or mouse releases were not sent"
        } else {
            "some queued input or pane changes could not be confirmed"
        };
        eprintln!("corral: {what}");
    }
    if let Some(exe) = app.restart {
        corral::update::restart(&exe)?;
    }
    Ok(exit_status)
}

#[cfg(test)]
mod registration {
    use super::*;

    #[test]
    fn overlay_actions_and_following_input_are_independent_of_read_boundaries() {
        // Simulate the slowest possible frame after the first read and a fresh
        // frame between reads. A second tty read cannot overtake a pending key.
        for (command, expected, owner) in [
            ("\x02wtab 2\rHELLO", "HELLO", 2),
            ("\x02wno-such-tab\rHELLO\r", "", 1),
            ("\x02t\x1b[200~界é\x1b[201~\rHELLO", "HELLO", 1),
            ("\x02t\x03HELLO", "HELLO", 1),
            ("\x02xyHELLO", "HELLO", 2),
            ("\x02xnHELLO", "HELLO", 1),
            ("\x02?jqHELLO", "HELLO", 1),
            ("\x02ig lyyZ", "yZ", 1),
            ("\x02U\x1b[27uHELLO", "HELLO", 1),
        ] {
            for cut in 0..=command.len() {
                let id = |n| Id::new("demo", n);
                let mut app = App::new(
                    vec![Host {
                        id: "demo".into(),
                        title: "demo".into(),
                        capabilities: Capabilities::all(),
                    }],
                    'b',
                    24,
                );
                app.enable_updates(std::path::PathBuf::new()); // No polling or network.
                app.event(0, Event::Connection(Connection::Connected));
                let tree = |first| {
                    Event::Tree(vec![Session {
                        id: id(10),
                        title: "local".into(),
                        tabs: (first..=2)
                            .map(|i| Tab {
                                id: id(i + 10),
                                title: "shell".into(),
                                focused: None,
                                root: Layout::Leaf(Pane {
                                    id: id(i),
                                    title: "bash".into(),
                                    cwd: None,
                                    status: Agent::Idle,
                                    attention: false,
                                }),
                            })
                            .collect(),
                    }])
                };
                app.event(0, tree(1));
                let mut term = Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
                let mut keys = std::collections::VecDeque::new();
                let mut parser = corral::input::Parser::default();
                let mut bytes = Vec::new();
                let mut renamed = false;
                let mut closed = false;
                let mut frame = |app: &mut App| {
                    term.draw(|frame| app.draw(frame)).unwrap();
                    for (_, request) in std::mem::take(&mut app.outbox) {
                        match request {
                            Request::Attach(dest, _) | Request::Visibility(dest, Some(_)) => {
                                app.event(0, Event::Attached(dest, Ok(())))
                            }
                            Request::Input(dest, data) => {
                                assert_eq!(dest, id(owner));
                                bytes.extend(data);
                            }
                            Request::Rename(_, name) | Request::RenameTab(_, name, _) => {
                                assert_eq!(name, "界é");
                                renamed = true;
                            }
                            Request::Close { token, .. } => {
                                closed = true;
                                app.event(0, Event::Closed(token, Ok(())));
                                app.event(0, tree(2));
                            }
                            _ => {}
                        }
                    }
                };
                frame(&mut app);
                app.event(0, Event::Terminal(id(1), Output::Live(b"hello".to_vec())));
                let (a, b) = command.as_bytes().split_at(cut);
                for part in [a, b] {
                    parser.push(part, |event| keys.push_back(event));
                    dispatch_input(&mut app, &mut keys, &mut None, false);
                    for _ in 0..4 {
                        frame(&mut app);
                        if keys.is_empty() {
                            break;
                        }
                        dispatch_input(&mut app, &mut keys, &mut None, true);
                    }
                    assert!(keys.is_empty());
                }
                frame(&mut app);
                frame(&mut app);
                assert_eq!(bytes, expected.as_bytes(), "{command:?} cut {cut}");
                assert_eq!(closed, command.contains("xy"));
                assert_eq!(renamed, command.contains("界"));
            }
        }
    }
    #[test]
    fn native_paste_uses_the_same_backlog_and_stale_destination_limits_as_keys() {
        let mut queue = Backlog::default();
        let id = Id::new("rex", 1);
        queue.push(Request::Paste(id.clone(), "é".into())).unwrap();
        assert_eq!(queue.usage[&id], (1, 2));
        assert!(
            queue
                .push(Request::Paste(id.clone(), "A".repeat(INPUT_BYTES)))
                .is_err()
        );
        assert!(queue.invalidate(&Event::Stale(id, Some("offline".into()))));
        assert!(queue.requests.is_empty() && queue.usage.is_empty());
    }

    #[test]
    fn detach_idle_timeout_ignores_pty_output_and_total_time_is_bounded() {
        let mut drain = Drain::default();
        let start = Instant::now() - Duration::from_secs(6);
        assert!(!drain.observe(&Event::Terminal(Id::new("demo", 1), Output::Live(vec![42]))));
        assert!(drain.expired(start));
        assert!(!drain.observe(&Event::DeliveryProgress));
        assert!(!drain.expired(start));
        assert!(drain.expired(Instant::now() - Duration::from_secs(31)));
        assert!(drain.observe(&Event::Error("lost".into())));
    }

    #[test]
    fn ambiguous_legacy_prefixes_have_an_actionable_warning() {
        for c in ["i", "m", "["] {
            let config = Config {
                prefix: format!("ctrl-{c}"),
                ..Default::default()
            };
            assert!(config.key().unwrap_err().to_string().contains("tmux"));
        }
    }
    #[test]
    fn unknown_settings_are_actionable() {
        let error = toml::from_str::<Config>("sidebr_width=32").err().unwrap();
        assert!(error.to_string().contains("unknown field `sidebr_width`"));
    }
    #[tokio::test]
    async fn focused_input_passes_only_independent_live_bytes() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut batch = vec![];
        let focus = Id::new("demo", 2);
        for (i, event) in [
            Event::Terminal(Id::new("demo", 1), Output::Live(vec![1])),
            Event::Terminal(focus.clone(), Output::Live(vec![2])),
            Event::Size(focus.clone(), Size::new(80, 24)),
            Event::Terminal(focus.clone(), Output::Live(vec![3])),
        ]
        .into_iter()
        .enumerate()
        {
            tx.send((i, event)).await.unwrap();
        }
        for expected in [1, 0, 2, 3] {
            assert_eq!(
                next_event(&mut rx, &mut batch, Some(&focus))
                    .await
                    .unwrap()
                    .0,
                expected
            );
        }
    }

    #[test]
    fn restore_guard_on_unwind_and_error() {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};
        // Run the actual guard and panic hook in a separate process with an
        // isolated controlling terminal. Never change the test runner's tty.
        if env::var_os("CORRAL_GUARD_TEST_CHILD").is_some() {
            let stty = || {
                std::process::Command::new("stty")
                    .arg("-g")
                    .stdin(std::process::Stdio::inherit())
                    .output()
                    .unwrap()
                    .stdout
            };
            let before = stty();
            assert!(!before.is_empty());
            let fail = || -> Result<()> {
                let _guard = Guard::enter()?;
                Guard::start_layer()?;
                bail!("simulated setup error")
            };
            assert!(fail().is_err());
            assert_eq!(before, stty());
            install_panic_hook();
            assert!(
                std::panic::catch_unwind(|| {
                    let _guard = Guard::enter().unwrap();
                    Guard::start_layer().unwrap();
                    panic!("simulated panic")
                })
                .is_err()
            );
            assert_eq!(before, stty());
            assert!(!ACTIVE.load(Ordering::SeqCst));
            assert!(!KITTY_LAYER.load(Ordering::SeqCst));
            return;
        }
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut cmd = CommandBuilder::new(env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "registration::restore_guard_on_unwind_and_error",
            "--nocapture",
        ]);
        cmd.env("CORRAL_GUARD_TEST_CHILD", "1");
        let mut child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let mut output = String::new();
        pair.master
            .try_clone_reader()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        assert!(child.wait().unwrap().success(), "{output}");
        let before_panic = output.split_once("simulated panic").unwrap().0;
        assert_eq!(before_panic.matches("\x1b[?1049l").count(), 2);
        for run in before_panic.split("\x1b[?1049l").take(2) {
            let (_, after_layer) = run.split_once("\x1b_Ga=T,i=").unwrap();
            let id = after_layer.split_once(',').unwrap().0;
            assert!(after_layer.contains(&format!("\x1b_Ga=d,d=I,i={id},")));
        }
    }

    #[test]
    fn defaults_aliases_and_invalid_destinations() {
        let defaults = Cli::parse_from(["corral"]);
        let names = |cli: &Cli, config: &Config| {
            register(cli, config)
                .unwrap()
                .iter()
                .map(|b| b.host().id)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&defaults, &Config::default()), ["herdr-core", "rex"]);
        let config: Config = toml::from_str(
            r#"
            backends = ["desk=rex", "lab=rex"]
            [sockets]
            desk = "/tmp/one"
            lab = "/tmp/two"
            [ssh]
            lab = "me@lab"
        "#,
        )
        .unwrap();
        assert_eq!(names(&defaults, &config), ["desk", "lab"]);
        let cli = Cli::parse_from([
            "corral",
            "--backend",
            "a=herdr-core,b=herdr-core",
            "--socket",
            "a=/tmp/a",
            "--ssh",
            "a=test",
        ]);
        assert_eq!(names(&cli, &config), ["a", "b"]);
        for host in ["-oProxyCommand=echo", "-N", "host name"] {
            let cli = Cli::parse_from(["corral", "--ssh", &format!("lab={host}")]);
            assert!(register(&cli, &config).is_err());
        }
        for spec in ["unknown", "a=rex,a=herdr-core"] {
            let cli = Cli::parse_from(["corral", "--backend", spec]);
            assert!(register(&cli, &config).is_err());
        }
    }
}
