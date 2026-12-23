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
    /// Run private local Bash shells without connecting to any server
    #[arg(long)]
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
        match fs::read_to_string(&path) {
            Ok(s) => toml::from_str(&s)
                .with_context(|| format!("Invalid configuration at {}", path.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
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
    Ok(OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join("corral.log"))?)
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
    if env::var_os("TMUX").is_none() && env::var_os("STY").is_none() {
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

fn register(cli: &Cli, config: &Config) -> Result<Vec<Box<dyn Backend>>> {
    if cli.demo {
        return Ok(vec![Box::new(Demo::default())]);
    }
    let specs = if cli.backend.is_empty() {
        &config.backends
    } else {
        &cli.backend
    };
    let mut sockets = config.sockets.clone();
    sockets.extend(cli.socket.iter().cloned());
    let mut ssh = config.ssh.clone();
    ssh.extend(cli.ssh.iter().cloned());
    let mut names = std::collections::HashSet::new();
    let mut adapters: Vec<Box<dyn Backend>> = Vec::new();
    for spec in specs {
        let (key, kind) = spec.split_once('=').unwrap_or((spec, spec));
        if key.trim().is_empty() || key.chars().any(char::is_control) || !names.insert(key) {
            bail!("Empty, invalid or duplicate connection name {key:?}")
        }
        let name = key.to_owned();
        let address = match (ssh.get(key), sockets.get(key)) {
            (Some(host), path) => {
                if host.is_empty()
                    || host.starts_with('-')
                    || host.contains(char::is_whitespace)
                    || host.contains(char::is_control)
                {
                    bail!("Invalid SSH host for {key}")
                }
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
            (None, Some(path)) => Address::Socket(path.into()),
            (None, None) => Address::Local,
        };
        adapters.push(match kind {
            "herdr-core" => Box::new(herdr::Herdr { name, address }),
            "rex" => Box::new(rex::Rex { name, address }),
            _ => bail!("Unknown backend {kind:?}, expected herdr-core or rex"),
        });
    }
    for (key, _) in cli.ssh.iter().chain(&cli.socket) {
        if !names.contains(key.as_str()) {
            bail!("No backend named {key:?}")
        }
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
async fn main() -> Result<()> {
    match run().await {
        Err(e)
            if !io::stdout().is_terminal()
                && e.downcast_ref::<io::Error>().is_some_and(hung_up) =>
        {
            Ok(())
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

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::read()?;
    let prefix = config.key()?;
    let adapters = register(&cli, &config)?;
    let mut log = (cli.log || config.log).then(log_file).transpose()?;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("corral requires an interactive terminal")
    }
    use nix::libc;
    let mut stop = signal(SignalKind::from_raw(libc::SIGTSTP))?;
    // Register before changing tty flags. Synchronous faults cannot safely
    // run terminal I/O. Handle asynchronously delivered termination signals.
    let mut terminating = [
        libc::SIGUSR1,
        libc::SIGUSR2,
        libc::SIGALRM,
        libc::SIGXCPU,
        libc::SIGXFSZ,
        libc::SIGVTALRM,
        libc::SIGPROF,
        libc::SIGABRT,
    ]
    .into_iter()
    .map(|n| signal(SignalKind::from_raw(n)))
    .collect::<io::Result<Vec<_>>>()?;
    let mut sigquit = signal(SignalKind::quit())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sighup = signal(SignalKind::hangup())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    install_panic_hook();
    let _guard = Guard::enter()?;
    let mut palette = Palette::default();
    let Probe {
        graphics: kitty,
        native_kitty,
        awaiting_version,
        keyboard,
        widths,
        mut early,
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
    let (palette_tx, palette_rx) = tokio::sync::watch::channel(palette.clone());
    app.palette = palette;
    app.palette_tx = Some(palette_tx);
    app.kitty = kitty;
    app.native_kitty = native_kitty;
    app.cell = pixel_size();
    app.local_demo = cli.demo;
    let mut senders = vec![];
    // A queued PTY read can cost a full frame in a debug build. Keep the
    // backlog small at every hop so the focused shell's echo gets a turn.
    let (bus, mut events) = mpsc::channel::<(usize, Event)>(4);
    for (i, backend) in adapters.into_iter().enumerate() {
        let (tx, rx) = mpsc::channel(512);
        senders.push(tx.clone());
        tx.send(Request::List).await?;
        tx.send(Request::Subscribe).await?;
        let (out, mut incoming) = mpsc::channel(2);
        let relay = bus.clone();
        let task = tokio::spawn(backend.run_with_palette(rx, out, palette_rx.clone()));
        tokio::spawn(async move {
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
                Ok(Ok(())) => "Connection closed".into(),
                Ok(Err(e)) => e.to_string(),
                Err(e) => e.to_string(),
            };
            let _ = relay
                .send((i, Event::Connection(Connection::Disconnected(reason))))
                .await;
        });
    }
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
    let mut buf = [0; 16384];
    app.enhanced_keyboard = keyboard;
    use corral::input::Outer;
    use crossterm::event::KeyEventKind;
    let mut exit_key = None;
    let mut interval = time::interval(Duration::from_millis(16));
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _=futures_util::future::select_all(terminating.iter_mut().map(|sig| Box::pin(sig.recv())))=>break,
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
            _=sigquit.recv()=>break,
            _=sigterm.recv()=>break,
            _=sighup.recv()=>break,
            _=sigint.recv()=>break,
            n=input.async_io(tokio::io::Interest::READABLE, |mut file| file.read(&mut buf))=>{
                let n=n?;
                if n==0 {break}
                // SIGWINCH and an answer can arrive in the same poll cycle.
                let (cols,rows)=terminal::size()?;
                if (cols, rows) != last_frame {app.input(Input::Resize(cols, rows));}
                if !early.is_empty(){parser.push(&std::mem::take(&mut early),|event|app.outer(event))}
                parser.push(&buf[..n],|event|{
                    if app.quit {
                        if let Outer::Key(k)=event && k.kind==KeyEventKind::Release && exit_key==Some(k.number) {exit_key=None;}
                        return;
                    }
                    let pressed=match &event {
                        Outer::Key(k) if k.enhanced && k.kind==KeyEventKind::Press=>Some(k.number),
                        _=>None,
                    };
                    app.outer(event);
                    if app.quit {exit_key=pressed;}
                });
            }
            _=resize.recv()=>{
                app.cell=pixel_size();
                painter.update(&mut io::stdout(), vec![])?;
                let (cols,rows)=terminal::size()?;
                app.input(Input::Resize(cols,rows));
            }
            _=interval.tick()=>{
                parser.expire(|e|app.outer(e));
                app.tick();
                if app.dirty {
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
                    if let Some(c)=app.cursor{execute!(io::stdout(),cursor(c))?}
                    if kitty {execute!(io::stdout(),terminal::EndSynchronizedUpdate)?;}
                }
            }
            Some((i,event))=next_event(&mut events,&mut batch,app.focused_id())=>{
                if let Some(log)=&mut log {
                    match &event {
                        Event::Connection(state)=>writeln!(log,"backend {i} {state:?}")?,
                        Event::Error(msg)=>writeln!(log,"backend {i} error {}",corral::clean(msg))?,
                        _=>{}
                    }
                }
                if backlog[i].invalidate(&event) {app.notice("Pane unavailable · queued input not sent");}
                app.event(i,event)
            }
        }
        if app.quit {
            break;
        }
        if let Some(data) = app.clipboard.take() {
            write!(io::stdout(), "\x1b]52;c;{data}\x07")?;
            io::stdout().flush()?;
        }
        if !early.is_empty()
            && app
                .outbox
                .iter()
                .any(|(_, r)| matches!(r, Request::Attach(..)))
        {
            parser.push(&std::mem::take(&mut early), |event| app.outer(event));
        }
        for (i, req) in std::mem::take(&mut app.outbox) {
            if let Err(req) = backlog[i].push(req) {
                if let Request::Create(token, _) = *req {
                    app.event(i, Event::Created(token, Err("Request queue full".into())));
                } else {
                    app.notice("Request queue full · request not sent");
                }
            }
        }
        for (q, tx) in backlog.iter_mut().zip(&senders) {
            while !q.requests.is_empty() {
                match tx.try_reserve() {
                    Ok(permit) => permit.send(q.pop()),
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        *q = Backlog::default();
                        app.notice("Backend disconnected · request not sent");
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => break,
                }
            }
        }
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
    app.detach_all();
    drop(bus);
    // Give adapters a bounded opportunity to unsubscribe before runtime shutdown.
    let _ = time::timeout(Duration::from_millis(500), async {
        for (i, req) in backlog
            .into_iter()
            .enumerate()
            .flat_map(|(i, q)| q.requests.into_iter().map(move |r| (i, r)))
            .chain(app.outbox)
        {
            let _ = senders[i].send(req).await;
        }
        drop(senders);
        while events.recv().await.is_some() {}
    })
    .await;
    Ok(())
}

#[cfg(test)]
mod registration {
    use super::*;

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
