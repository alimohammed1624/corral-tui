//! The settings menu. Appearance applies at once. Connections, the log and
//! update checks are read at startup, so changing them offers a restart.
//! Server terminals keep running and the last pane is restored.
use super::*;
use crate::{
    backend,
    config::{self, Accent, Config, Edit, Kind, Machine, Overrides, WIDTHS},
};
use ratatui::{Frame, style::Style};
use std::path::PathBuf;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use unicode_width::UnicodeWidthStr;

/// Everything the menu needs from startup.
pub struct Setup {
    pub path: PathBuf,
    pub config: Config,
    pub overrides: Overrides,
    pub exe: Option<PathBuf>,
    pub home: PathBuf,
    /// Turned on by --log, whatever the file says.
    pub log: bool,
    /// False if an option or the environment turns update checks off.
    pub updates: bool,
}

pub(super) struct Settings {
    setup: Setup,
    /// What this process was started with, including command-line options.
    running: Config,
    connected: Vec<config::Connection>,
    /// The file as last applied to the screen.
    seen: Config,
    page: Page,
    index: usize,
    /// First visible line of a footer too long for the window.
    scroll: usize,
    problem: Option<String>,
    rows: Vec<(Rect, usize)>,
    tx: UnboundedSender<(u64, Result<(), String>)>,
    rx: UnboundedReceiver<(u64, Result<(), String>)>,
    /// Identifies the latest test. A reply to an edited form is stale.
    token: u64,
    task: Option<tokio::task::JoinHandle<()>>,
    clicked: Option<(Position, Action, Instant)>,
}

enum Page {
    Main,
    Pick(Vec<String>),
    Machine(Box<Form>),
    Remove(Machine),
    Prefix,
}

#[derive(Clone, PartialEq)]
enum Test {
    None,
    Running,
    Passed,
    Failed(String),
}

struct Form {
    original: Option<Machine>,
    name: Editor,
    remote: bool,
    host: Editor,
    kind: Kind,
    socket: Editor,
    test: Test,
}

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Name,
    Place,
    Host,
    Kind,
    Socket,
}

#[derive(Clone, PartialEq)]
enum Action {
    Restart,
    Machine(String),
    /// A machine that exists only on the command line.
    Extra(String),
    Add,
    Sidebar,
    Width,
    Accent,
    Prefix,
    Updates,
    Log,
    Host(String),
    OtherHost,
    ThisComputer,
    Field(Field),
    Test,
    Save,
    Remove,
    Confirm,
    Back,
}

struct Row {
    text: String,
    style: Style,
    action: Option<Action>,
    /// Name and value of a setting, for a window with room for one of them.
    setting: Option<(String, String)>,
    /// The whole text of a row that had to be shortened.
    full: Option<String>,
}
fn row(text: impl Into<String>, action: Action) -> Row {
    Row {
        text: text.into(),
        style: Style::default(),
        action: Some(action),
        setting: None,
        full: None,
    }
}
fn note(text: impl Into<String>, style: Style) -> Row {
    Row {
        text: text.into(),
        style,
        action: None,
        setting: None,
        full: None,
    }
}
fn gap() -> Row {
    note("", Style::default())
}
fn wrapped(text: &str, width: usize, style: Style) -> Vec<Row> {
    let mut rows = vec![String::new()];
    // Unlike a label, a message is never cut short. Line breaks become spaces.
    let text: String = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|&c| crate::printable(c))
        .collect();
    for word in text.split_whitespace() {
        let mut word = word;
        let last = rows.last_mut().unwrap();
        if !last.is_empty() && last.width() + 1 + word.width() <= width {
            last.push(' ');
            last.push_str(word);
            continue;
        }
        if !last.is_empty() {
            rows.push(String::new());
        }
        while word.width() > width.max(2) {
            let part = view::head(word, width.max(2));
            *rows.last_mut().unwrap() = part.into();
            rows.push(String::new());
            word = &word[part.len()..];
        }
        rows.last_mut().unwrap().push_str(word);
    }
    rows.into_iter().map(|text| note(text, style)).collect()
}
/// Each cause once. Wrapped errors often repeat the text of the inner one.
fn causes(error: &anyhow::Error) -> String {
    let mut text = String::new();
    for cause in error.chain().map(|c| c.to_string()) {
        if !text.contains(&cause) {
            if !text.is_empty() {
                text.push_str(" · ");
            }
            text.push_str(&cause);
        }
    }
    text
}
fn on(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

impl Form {
    fn new(original: Option<Machine>) -> Self {
        let m = original.clone().unwrap_or_default();
        let edit = |s: &str| {
            let mut field = Editor::default();
            field.insert(s);
            field
        };
        Self {
            name: edit(&m.name),
            remote: m.host.is_some(),
            host: edit(m.host.as_deref().unwrap_or_default()),
            kind: m.kind,
            socket: edit(m.socket.as_deref().unwrap_or_default()),
            test: Test::None,
            original,
        }
    }
    fn editor(&mut self, field: Field) -> Option<&mut Editor> {
        match field {
            Field::Name => Some(&mut self.name),
            Field::Host => Some(&mut self.host),
            Field::Socket => Some(&mut self.socket),
            Field::Place | Field::Kind => None,
        }
    }
    /// A name for an unnamed machine that does not clash with the others.
    fn suggestion(&self, taken: &[Machine]) -> String {
        if let Some(m) = &self.original {
            return m.name.clone();
        }
        let host = self.host.trim();
        let base = if self.remote && !host.is_empty() {
            let host = host.rsplit('/').next().unwrap_or(host);
            host.rsplit('@').next().unwrap_or(host).replace('=', "-")
        } else {
            self.kind.name().to_owned()
        };
        let free = |name: &str| !taken.iter().any(|m| m.name == name);
        if free(&base) {
            return base;
        }
        // Usually the other server on the same machine.
        let named = format!("{base}-{}", self.kind.short());
        if self.remote && free(&named) {
            return named;
        }
        (2..)
            .map(|n| format!("{base}-{n}"))
            .find(|name| free(name))
            .unwrap()
    }
    fn machine(&self, taken: &[Machine]) -> Result<Machine, String> {
        let text = |field: &Editor| Some(field.trim().to_owned()).filter(|s| !s.is_empty());
        let host = text(&self.host).filter(|_| self.remote);
        if self.remote && host.is_none() {
            return Err("Enter the SSH host, such as devbox or me@192.168.0.10".into());
        }
        // A path may really end in a space. Trim only what was typed here.
        let saved = self.original.as_ref().and_then(|m| m.socket.clone());
        let socket = match (text(&self.socket), saved) {
            (Some(new), Some(old)) if new == old.trim() => Some(old),
            (new, _) => new,
        };
        if self.name.contains('=') {
            return Err("A machine name cannot contain =".into());
        }
        Ok(Machine {
            name: text(&self.name).unwrap_or_else(|| self.suggestion(taken)),
            kind: self.kind,
            host,
            socket,
        })
    }
}

impl Settings {
    /// The connections the next start with the same options would make.
    fn effective(&self) -> Vec<config::Connection> {
        self.setup
            .config
            .connections(&self.setup.overrides)
            .unwrap_or_default()
    }
    fn restart_needed(&self) -> bool {
        let (a, b) = (&self.setup.config, &self.running);
        self.effective() != self.connected
            || (!self.setup.log && a.log != b.log)
            || (self.setup.updates && a.update_check != b.update_check)
    }
    /// Command-line options that replace this machine's saved values.
    fn replaced(&self, name: &str) -> String {
        let cli = &self.setup.overrides;
        let find = |list: &[(String, String)], flag| {
            list.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| format!("{flag} {value}"))
        };
        [find(&cli.ssh, "--ssh"), find(&cli.sockets, "--socket")]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ")
    }
    fn edit(&mut self, edit: Edit) -> bool {
        match config::edit(&self.setup.path, &self.setup.overrides, edit) {
            Ok(config) => {
                self.setup.config = config;
                self.problem = None;
                true
            }
            Err(e) => {
                self.problem = Some(format!("Not saved · {e:#}"));
                // Show what is there now. The reason may be an outside change.
                if let Ok(config) = Config::load(&self.setup.path, &self.setup.overrides) {
                    self.setup.config = config;
                }
                false
            }
        }
    }
    fn open(&mut self, page: Page, index: usize) {
        self.page = page;
        self.index = index;
        self.scroll = 0;
        self.problem = None;
        self.cancel_test();
    }
    fn cancel_test(&mut self) {
        self.token += 1;
        // What was wrong with the form no longer describes it.
        self.problem = None;
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl App {
    pub fn enable_settings(&mut self, setup: Setup) {
        let (tx, rx) = unbounded_channel();
        self.hide_sidebar = !setup.config.sidebar || self.sidebar == 0;
        self.accent = setup.config.accent;
        self.settings = Some(Settings {
            running: setup.config.clone(),
            seen: setup.config.clone(),
            connected: setup
                .config
                .connections(&setup.overrides)
                .unwrap_or_default(),
            setup,
            page: Page::Main,
            index: 0,
            scroll: 0,
            problem: None,
            rows: vec![],
            tx,
            rx,
            token: 0,
            task: None,
            clicked: None,
        });
    }

    /// Ctrl-b b. A file that cannot be saved must not block the key.
    pub(super) fn toggle_sidebar(&mut self) {
        let show = self.hide_sidebar;
        let saved = self.show_sidebar(show) || self.settings.is_none();
        self.adopt_settings();
        self.hide_sidebar = !show;
        if show && self.sidebar == 0 {
            self.sidebar = 24;
        }
        let prefix = self.prefix;
        if !saved {
            self.notice("Sidebar changed for this run only · cannot save config.toml");
        } else if !show {
            self.notice(&format!("Sidebar hidden · Ctrl-{prefix} b to show"));
        }
    }
    /// Save, then apply. A width of zero also counts as hidden.
    fn show_sidebar(&mut self, show: bool) -> bool {
        let Some(menu) = &mut self.settings else {
            return false;
        };
        if show && self.sidebar == 0 {
            if !menu.edit(Edit::Set("sidebar_width", 24.into())) {
                return false;
            }
            self.sidebar = 24;
        }
        if !menu.edit(Edit::Set("sidebar", show.into())) {
            return false;
        }
        self.hide_sidebar = !show;
        true
    }

    /// Show what an edit elsewhere changed. Leave alone what it did not, such
    /// as a sidebar hidden for this run only.
    fn adopt_settings(&mut self) {
        let Some(menu) = &mut self.settings else {
            return;
        };
        let new = menu.setup.config.clone();
        let old = std::mem::replace(&mut menu.seen, new.clone());
        if old.accent != new.accent {
            self.accent = new.accent;
        }
        if old.sidebar_width != new.sidebar_width {
            self.sidebar = new.sidebar_width;
        }
        if old.sidebar != new.sidebar || self.sidebar == 0 {
            self.hide_sidebar = !new.sidebar || self.sidebar == 0;
        }
        if old.prefix != new.prefix
            && let Ok(prefix) = new.key()
        {
            self.prefix = prefix;
        }
    }

    pub(super) fn open_settings(&mut self) {
        let Some(menu) = &mut self.settings else {
            return;
        };
        // Pick up edits made in another window or by hand.
        let problem = match Config::load(&menu.setup.path, &menu.setup.overrides) {
            Ok(config) => {
                menu.setup.config = config;
                None
            }
            Err(e) => Some(format!("{e:#}")),
        };
        self.adopt_settings();
        self.settings_main(None);
        self.settings.as_mut().unwrap().problem = problem;
        self.presented = false;
        self.overlay = Overlay::Settings;
    }

    pub fn poll_settings(&mut self) {
        let Some(menu) = &mut self.settings else {
            return;
        };
        while let Ok((token, result)) = menu.rx.try_recv() {
            if token == menu.token
                && let Page::Machine(form) = &mut menu.page
            {
                form.test = result.map_or_else(Test::Failed, |()| Test::Passed);
                self.dirty = true;
            }
        }
    }
    /// Close the connection of a running test before this process is replaced.
    pub async fn stop_test(&mut self) {
        if let Some(task) = self.settings.as_mut().and_then(|menu| menu.task.take()) {
            task.abort();
            let _ = task.await;
        }
    }

    /// The running connection, unless this machine was changed since startup.
    fn machine_server(&self, menu: &Settings, name: &str) -> Option<&Server> {
        let effective = menu.effective();
        let connection = effective.iter().find(|c| c.name == name)?;
        self.servers
            .iter()
            .find(|s| s.host.id == name)
            .filter(|_| menu.connected.contains(connection))
    }

    fn machine_status(&self, menu: &Settings, name: &str) -> (String, Style) {
        let plain = Style::default();
        if self.local_demo {
            return ("not used in demo".into(), plain.dark_gray());
        }
        if !menu.effective().iter().any(|c| c.name == name) {
            return ("not used in this run".into(), plain.dark_gray());
        }
        match self.machine_server(menu, name).map(|s| &s.connection) {
            None => ("after restart".into(), plain.yellow()),
            Some(Connection::Connected) => ("● connected".into(), plain.green()),
            Some(Connection::Connecting | Connection::Reconnecting) => {
                ("○ connecting…".into(), plain)
            }
            Some(Connection::Disconnected(reason)) => (format!("○ {reason}"), plain.yellow()),
        }
    }

    /// The title, the scrolling rows and a footer that is always in view.
    fn settings_rows(&self, menu: &Settings, width: usize) -> (String, Vec<Row>, Vec<Row>) {
        let config = &menu.setup.config;
        let mut rows = vec![];
        let mut footer = vec![];
        let mut selected_name = None;
        let heading = |text: &str| note(text, self.accent());
        // In a narrow window shorten the label, never the value.
        let setting = |name: &str, value: String, action| {
            let value = if width < 24 {
                value.trim_matches(['‹', '›', ' ']).to_owned()
            } else {
                value
            };
            let room = width.saturating_sub(value.width() + 1).clamp(1, 19);
            Row {
                setting: Some((name.into(), value.clone())),
                full: (name.width() > room).then(|| format!("{name} · {value}")),
                ..row(
                    format!("{:<room$} {value}", view::middle(name, room)),
                    action,
                )
            }
        };
        let now = if width < 36 { "now" } else { "in this run" };
        let label = match width {
            0..=25 => 6,
            26..=35 => 9,
            _ => 13,
        };
        let title = match &menu.page {
            Page::Main => {
                if menu.restart_needed() && !self.local_demo && menu.setup.exe.is_some() {
                    rows.push(Row {
                        style: Style::default().yellow().bold(),
                        ..row(
                            if width < 39 {
                                "r  Restart to apply"
                            } else {
                                "r  Restart Corral to apply your changes"
                            },
                            Action::Restart,
                        )
                    });
                    rows.push(note("Server terminals keep running", view::muted()));
                } else if menu.restart_needed() {
                    let text = "Saved for the next start of Corral";
                    rows.extend(wrapped(text, width, Style::default().yellow()));
                }
                rows.push(heading("Machines"));
                if !menu.setup.overrides.backends.is_empty() {
                    let text = "This run uses --backend instead of this list";
                    rows.extend(wrapped(text, width, Style::default().yellow()));
                }
                let options = &menu.setup.overrides;
                if !options.ssh.is_empty() || !options.sockets.is_empty() {
                    let text = "This run uses --ssh or --socket for some machines";
                    rows.extend(wrapped(text, width, Style::default().yellow()));
                }
                let machine_row = |name: &str, kind: Kind, host: Option<&str>| {
                    let (mut status, style) = self.machine_status(menu, name);
                    if width < 20 {
                        status = status.replace("after restart", "restart");
                    }
                    let column = |text: &str, width: usize| {
                        let text = view::middle(&clean(text), width - 1);
                        let gap = width - text.width();
                        text + &" ".repeat(gap)
                    };
                    // The status matters more than the place in a narrow window.
                    let place = host.map_or("this computer".into(), |h| format!("ssh {h}"));
                    let server = kind.name();
                    let columns = match width {
                        0..40 => vec![(name, width.saturating_sub(13).clamp(5, 14))],
                        40..60 => vec![(name, 14), (server, 12)],
                        _ => vec![(name, 16), (server, 12), (&*place, 14)],
                    };
                    let mut text = String::new();
                    let mut short = columns.len() < 3;
                    for (value, size) in columns {
                        text += &column(value, size);
                        short |= value.width() >= size;
                    }
                    text += &status;
                    short |= text.width() > width;
                    Row {
                        full: short.then(|| format!("{name} · {server} · {place} · {status}")),
                        ..note(text, style)
                    }
                };
                let machines = config.machines();
                for machine in &machines {
                    let cli = options.ssh.iter().find(|(name, _)| *name == machine.name);
                    let host = cli.map(|(_, host)| host).or(machine.host.as_ref());
                    rows.push(Row {
                        action: Some(Action::Machine(machine.name.clone())),
                        ..machine_row(&machine.name, machine.kind, host.map(String::as_str))
                    });
                }
                // Only on the command line, so there is nothing to edit here.
                for connection in menu.effective() {
                    if !machines.iter().any(|m| m.name == connection.name) {
                        let host = match &connection.address {
                            Address::Ssh { host, .. } => Some(host.as_str()),
                            _ => None,
                        };
                        rows.push(Row {
                            action: Some(Action::Extra(connection.name.clone())),
                            ..machine_row(&connection.name, connection.kind, host)
                        });
                    }
                }
                rows.push(row("+ Add a machine", Action::Add));
                rows.push(gap());
                rows.push(heading("Appearance"));
                rows.push(setting(
                    "Sidebar",
                    format!(
                        "{}{}",
                        if self.hide_sidebar { "hidden" } else { "shown" },
                        if self.hide_sidebar == (config.sidebar && config.sidebar_width > 0) {
                            " · this run only"
                        } else if !self.hide_sidebar && self.body.x == 0 && width >= 32 {
                            // Below 56 columns the panes need all of it.
                            " · no room here"
                        } else {
                            ""
                        }
                    ),
                    Action::Sidebar,
                ));
                rows.push(setting(
                    "Sidebar width",
                    // The body starts where the drawn sidebar ends.
                    if self.body.x > 0 && self.body.x < self.sidebar {
                        format!("‹ {} › · {} fit here", self.sidebar, self.body.x)
                    } else {
                        format!("‹ {} ›", self.sidebar)
                    },
                    Action::Width,
                ));
                rows.push(setting(
                    "Accent color",
                    format!("‹ {} ›", self.accent.name()),
                    Action::Accent,
                ));
                rows.push(gap());
                rows.push(heading("General"));
                rows.push(setting(
                    "Prefix key",
                    format!("Ctrl-{}", self.prefix),
                    Action::Prefix,
                ));
                rows.push(setting(
                    "Check for updates",
                    if menu.setup.updates {
                        on(config.update_check).into()
                    } else {
                        format!("{} · off {now}", on(config.update_check))
                    },
                    Action::Updates,
                ));
                rows.push(setting(
                    "Write a log file",
                    if menu.setup.log {
                        format!("{} · on {now}", on(config.log))
                    } else {
                        on(config.log).into()
                    },
                    Action::Log,
                ));
                "Settings · ↑↓ move · Enter change · Esc close"
            }
            Page::Pick(hosts) => {
                rows.push(heading("Where does the server run?"));
                for host in hosts {
                    rows.push(row(format!("ssh {host}"), Action::Host(host.clone())));
                }
                rows.push(row("Another SSH host…", Action::OtherHost));
                rows.push(row("This computer", Action::ThisComputer));
                "Add a machine · Enter choose · Esc back"
            }
            Page::Machine(form) => {
                let machines = config.machines();
                let text = |editor: &Editor, hint: &str, at: usize| {
                    let room = width.saturating_sub(label);
                    if menu.index == at && editor.is_empty() {
                        // What an empty field means matters most while in it.
                        let mark = if label == 6 { "" } else { "› " };
                        format!("{mark}▏{hint}")
                    } else if menu.index == at && label == 6 {
                        // The prompt mark would cost a third of the field.
                        let room = if width < 14 { width } else { room };
                        editor.display(room + 2).split_off("› ".len())
                    } else if menu.index == at {
                        editor.display(room)
                    } else if editor.is_empty() {
                        hint.to_owned()
                    } else {
                        view::middle(editor, room)
                    }
                };
                let narrow = label == 6;
                // With no room for both, the title names the selected field.
                let tiny = width < 14;
                let mut at = 0;
                let mut field = |name: &str, value: &str, field| {
                    let name = match field {
                        Field::Place if narrow => "Place",
                        Field::Host if narrow => "Host",
                        Field::Kind if narrow => "Type",
                        Field::Socket if narrow => "Sock",
                        _ => name,
                    };
                    let value = if narrow {
                        value.trim_matches([' ', '‹', '›', '(', ')'])
                    } else {
                        value
                    };
                    let text = if tiny && menu.index == at {
                        selected_name = Some(name.to_owned());
                        value.to_owned()
                    } else {
                        format!("{name:<label$}{value}")
                    };
                    at += 1;
                    let editor = match field {
                        Field::Name => Some(&form.name),
                        Field::Host => Some(&form.host),
                        Field::Socket => Some(&form.socket),
                        Field::Place | Field::Kind => None,
                    };
                    rows.push(Row {
                        full: editor
                            .filter(|e| e.width() + 3 > width.saturating_sub(label))
                            .map(|e| e.to_string())
                            .or_else(|| {
                                let hint = editor.is_some_and(|e| e.is_empty());
                                (hint && text.width() > width)
                                    .then(|| value.trim_start_matches(['›', ' ', '▏']).into())
                            }),
                        ..row(text, Action::Field(field))
                    });
                };
                let hint = format!("{} (automatic)", form.suggestion(&machines));
                field("Name", &text(&form.name, &hint, 0), Field::Name);
                let place = match (form.remote, narrow) {
                    (true, true) => "SSH",
                    (false, true) => "local",
                    (true, false) => "‹ over SSH ›",
                    (false, false) => "‹ this computer ›",
                };
                field("Location", place, Field::Place);
                let shift = usize::from(form.remote);
                if form.remote {
                    field("SSH host", &text(&form.host, "(required)", 2), Field::Host);
                }
                let kind = match form.kind {
                    Kind::Herdr if tiny => "herdr",
                    kind => kind.name(),
                };
                field("Server", &format!("‹ {kind} ›"), Field::Kind);
                let hint = "(find automatically)";
                field(
                    "Socket",
                    &text(&form.socket, hint, 3 + shift),
                    Field::Socket,
                );
                rows.push(gap());
                rows.push(row("Test connection", Action::Test));
                rows.push(row("Save", Action::Save));
                if form.original.is_some() {
                    rows.push(row("Remove this machine", Action::Remove));
                }
                let status = match (&form.test, &form.original) {
                    (Test::None, Some(m)) => {
                        let (text, style) = self.machine_status(menu, &m.name);
                        let replaced = menu.replaced(&m.name);
                        if replaced.is_empty() {
                            Some((format!("Now · {text}"), style))
                        } else {
                            let text = format!(
                                "This run uses {replaced} instead · {text}. Test uses the values above."
                            );
                            Some((text, style))
                        }
                    }
                    (Test::None, None) => None,
                    (Test::Running, _) => Some(("Connecting…".into(), Style::default())),
                    (Test::Passed, _) => Some((
                        format!("✓ Connected to {}", form.kind.name()),
                        Style::default().green(),
                    )),
                    (Test::Failed(reason), _) => {
                        Some((format!("✗ {reason}"), Style::default().yellow()))
                    }
                };
                if let Some((text, style)) = status {
                    footer.extend(wrapped(&text, width, style));
                }
                if matches!(&form.test, Test::Failed(reason) if reason.starts_with("SSH")) {
                    let host = form.host.trim();
                    footer.extend(wrapped(
                        &format!("Corral cannot answer SSH prompts. Check that this works without one: ssh {host}"),
                        width,
                        view::muted(),
                    ));
                }
                if form.original.is_some() {
                    "Edit machine · ↑↓ move · Esc back"
                } else {
                    "New machine · ↑↓ move · Esc back"
                }
            }
            Page::Remove(Machine { name, .. }) => {
                rows.extend(wrapped(
                    &format!("Remove {name} from Corral?"),
                    width,
                    Style::default().bold(),
                ));
                rows.extend(wrapped(
                    "Its server and terminals keep running.",
                    width,
                    view::muted(),
                ));
                rows.push(row("Cancel", Action::Back));
                rows.push(Row {
                    style: Style::default().yellow(),
                    ..row(format!("Yes, remove {name}"), Action::Confirm)
                });
                "Remove machine"
            }
            Page::Prefix => {
                let text = "Hold Ctrl and press the new letter";
                rows.extend(wrapped(text, width, Style::default().bold()));
                rows.push(note(
                    format!("Now Ctrl-{} · Esc cancel", self.prefix),
                    view::muted(),
                ));
                "Prefix key"
            }
        };
        // With no room for both, the title names the selected setting.
        if width < 14 {
            let choices = rows.iter_mut().filter(|r| r.action.is_some());
            for (i, row) in choices.enumerate() {
                if let Some((name, value)) = row.setting.take() {
                    if i == menu.index {
                        selected_name = Some(name);
                        row.text = value;
                    } else {
                        row.text = view::middle(&name, width);
                    }
                }
            }
        }
        // The list has little room for the reason. Show the selected one in full.
        let mut named = false;
        if matches!(menu.page, Page::Main)
            && let Some(Action::Machine(name) | Action::Extra(name)) = rows
                .iter()
                .filter_map(|r| r.action.as_ref())
                .nth(menu.index)
        {
            let server = self.machine_server(menu, name);
            if let Some(Connection::Disconnected(reason)) = server.map(|s| &s.connection) {
                footer = wrapped(&format!("{name} · {reason}"), width, view::muted());
                named = true;
            }
            if !config.machines().iter().any(|m| m.name == *name) {
                let text = "From the command line. Add it here to keep it.";
                footer.extend(wrapped(text, width, view::muted()));
            }
        }
        // Whatever the window cuts off is spelled out for the selected row.
        let selected = rows
            .iter()
            .filter(|r| r.action.is_some())
            .nth(menu.index)
            .filter(|_| !named);
        if let Some(row) = selected {
            // A text field scrolls with its cursor and brings its own copy.
            let field = matches!(
                row.action,
                Some(Action::Field(Field::Name | Field::Host | Field::Socket))
            );
            let full = row.full.clone().or_else(|| {
                (!field && row.text.trim_end().width() > width).then(|| row.text.clone())
            });
            if let Some(full) = full {
                footer.splice(0..0, wrapped(&full, width, view::muted()));
            }
        }
        if let Some(problem) = &menu.problem {
            footer = wrapped(problem, width, Style::default().yellow());
        }
        let title = match selected_name {
            Some(name) => name,
            None => title.into(),
        };
        (title, rows, footer)
    }
    fn settings_actions(&self) -> Vec<Action> {
        self.settings.as_ref().map_or_else(Vec::new, |menu| {
            let (_, rows, _) = self.settings_rows(menu, 62);
            rows.into_iter().filter_map(|r| r.action).collect()
        })
    }

    /// Say how to reach the rest of a message that does not fit.
    fn footer_hint(&self, title: &mut String, room: usize, keys: &str) {
        while title.width() + keys.width() + 2 > room
            && let Some((short, _)) = title.rsplit_once(" · ")
        {
            *title = short.into();
        }
        if title.width() + keys.width() + 2 <= room {
            title.push_str(" ·");
            title.push_str(keys);
        } else if title.width() + 2 <= room {
            title.push_str(" ↕");
        } else {
            *title = keys.trim().into();
        }
    }

    pub(super) fn draw_settings(&mut self, f: &mut Frame) {
        let Some(mut menu) = self.settings.take() else {
            return;
        };
        let area = f.area();
        let width = area.width.min(66);
        let room = usize::from(width - 4);
        let (mut title, rows, mut footer) = self.settings_rows(&menu, room);
        while title.width() > room
            && let Some((short, _)) = title.rsplit_once(" · ")
        {
            title = short.into();
        }
        menu.index = menu
            .index
            .min(rows.iter().filter(|r| r.action.is_some()).count().max(1) - 1);
        let height = area.height.min((rows.len() + footer.len()) as u16 + 2);
        // Always leave a line for the selected row.
        let inner = usize::from(height - 2);
        // A long message must leave room for the choices around the selection.
        let cap = if rows.len() + footer.len() <= inner {
            footer.len()
        } else {
            (inner * 2 / 3).clamp(1, inner - 1)
        };
        let hidden = footer.len().saturating_sub(cap);
        menu.scroll = menu.scroll.min(hidden);
        if hidden > 0 {
            footer.drain(..menu.scroll);
            footer.truncate(cap);
            let keys = match (menu.scroll > 0, menu.scroll < hidden) {
                (true, true) => " PgUp/PgDn",
                (true, false) => " PgUp",
                _ => " PgDn",
            };
            self.footer_hint(&mut title, room, keys);
        }
        let visible = inner - footer.len();
        let mut index = 0;
        let mut selected = 0;
        let mut hits = vec![];
        for (line, row) in rows.iter().enumerate() {
            let hit = row.action.is_some().then_some(index);
            if hit.is_some() {
                if index == menu.index {
                    selected = line;
                }
                index += 1;
            }
            hits.push(hit);
        }
        // Show the headings above the first choice, and keep one row of context.
        let skip = if menu.index == 0 && selected < visible {
            0
        } else {
            (selected + 2)
                .min(rows.len())
                .saturating_sub(visible)
                .min(selected)
        };
        let r = Rect::new(
            (area.width - width) / 2,
            (area.height - height) / 2,
            width,
            height,
        );
        self.panel(f, r, &title);
        menu.rows.clear();
        for (y, (row, hit)) in rows
            .iter()
            .zip(hits)
            .skip(skip)
            .take(visible)
            .chain(footer.iter().map(|row| (row, None)))
            .enumerate()
        {
            let line = Rect::new(r.x + 2, r.y + 1 + y as u16, r.width - 4, 1);
            let mut style = row.style;
            if hit == Some(menu.index) {
                style = self.accent().reversed();
                f.buffer_mut().set_style(line, self.label_style(style));
            }
            self.line(f, line, &row.text, style);
            if let Some(hit) = hit {
                menu.rows.push((line, hit));
            }
        }
        self.presented = true;
        self.settings = Some(menu);
    }

    fn settings_action(&self, index: usize) -> Option<Action> {
        self.settings_actions().into_iter().nth(index)
    }

    pub(super) fn settings_paste(&mut self, text: &str) {
        let Some(Action::Field(field)) = self
            .settings
            .as_ref()
            .and_then(|m| self.settings_action(m.index))
        else {
            return;
        };
        let menu = self.settings.as_mut().unwrap();
        if let Page::Machine(form) = &mut menu.page
            && let Some(editor) = form.editor(field)
        {
            editor.insert(text);
            form.test = Test::None;
            menu.cancel_test();
        }
    }

    pub(super) fn settings_mouse(&mut self, event: MouseEvent) {
        let last = self.settings_actions().len().saturating_sub(1);
        let Some(menu) = &mut self.settings else {
            return;
        };
        match event.kind {
            M::ScrollUp => menu.index = menu.index.saturating_sub(1),
            M::ScrollDown => menu.index = last.min(menu.index + 1),
            M::Down(MouseButton::Left) if self.presented => {
                let pos = Position::new(event.column, event.row);
                if let Some(&(_, index)) = menu.rows.iter().find(|(r, _)| r.contains(pos)) {
                    // A first click can add rows and move another choice
                    // under the pointer. A double click must not reach it.
                    let before = menu.clicked.take();
                    let Some(action) = self.settings_action(index) else {
                        return;
                    };
                    let menu = self.settings.as_mut().unwrap();
                    if let Some((at, first, time)) = before
                        && at == pos
                        && first != action
                        && time.elapsed() < Duration::from_millis(500)
                    {
                        // Still the same burst. A third click must not pass either.
                        menu.clicked = Some((at, first, Instant::now()));
                        return;
                    }
                    menu.clicked = Some((pos, action, Instant::now()));
                    menu.index = index;
                    // A click places the cursor in a text field.
                    if let Some(action) = self.settings_action(index)
                        && !matches!(
                            action,
                            Action::Field(Field::Name | Field::Host | Field::Socket)
                        )
                    {
                        self.settings_apply(action, true);
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn settings_key(&mut self, key: &input::Key) {
        let Some(menu) = &mut self.settings else {
            self.overlay = Overlay::None;
            return;
        };
        let shortcut = key.ui(true);
        if matches!(shortcut.code, K::PageUp | K::PageDown) {
            menu.scroll = if shortcut.code == K::PageUp {
                menu.scroll.saturating_sub(2)
            } else {
                menu.scroll + 2 // Clamped when drawn.
            };
            return;
        }
        menu.scroll = 0;
        if matches!(menu.page, Page::Prefix) {
            match shortcut.code {
                K::Esc => self.settings_main(Some(Action::Prefix)),
                // It cancels everywhere else, so never take it for a choice here.
                K::Char('c') if shortcut.modifiers == Mod::CONTROL => {
                    self.settings_main(Some(Action::Prefix));
                    self.settings.as_mut().unwrap().problem = Some(
                        "Ctrl-c cancels in menus. To use it anyway, set prefix = \"ctrl-c\" in config.toml"
                            .into(),
                    );
                }
                K::Char(c) if shortcut.modifiers == Mod::CONTROL => {
                    let value = format!("ctrl-{}", c.to_ascii_lowercase());
                    match config::prefix(&value) {
                        Ok(c) => {
                            if menu.edit(Edit::Set("prefix", value.into())) {
                                self.prefix = c;
                                self.settings_main(Some(Action::Prefix));
                            }
                        }
                        Err(e) => menu.problem = Some(e.to_string()),
                    }
                }
                _ => menu.problem = Some("Hold Ctrl together with a letter".into()),
            }
            return;
        }
        let index = menu.index;
        let actions = self.settings_actions();
        let last = actions.len().saturating_sub(1);
        let next = last.min(index + 1);
        let action = actions.into_iter().nth(index);
        let menu = self.settings.as_mut().unwrap();
        let mut code = Some(shortcut.code);
        if let Page::Machine(form) = &mut menu.page
            && let Some(Action::Field(field)) = action
            && let Some(editor) = form.editor(field)
        {
            let before = editor.to_string();
            code = editor.key(key, false);
            if before != **editor {
                form.test = Test::None;
                menu.cancel_test();
            }
        } else if shortcut.modifiers == Mod::CONTROL && shortcut.code == K::Char('c') {
            code = Some(K::Esc);
        } else if !(shortcut.modifiers - Mod::SHIFT).is_empty() {
            return;
        }
        let Some(code) = code else { return };
        let code = match code {
            K::Char('q') if matches!(menu.page, Page::Main) => K::Esc,
            other => other,
        };
        let text = matches!(
            action,
            Some(Action::Field(Field::Name | Field::Host | Field::Socket))
        );
        match code {
            K::Esc => {
                let back = match &menu.page {
                    Page::Main => {
                        self.overlay = Overlay::None;
                        if menu.restart_needed() && !self.local_demo {
                            let prefix = self.prefix;
                            self.notice(&format!(
                                "Changes apply after a restart · Ctrl-{prefix} m then r"
                            ));
                        }
                        return;
                    }
                    Page::Machine(form) => form
                        .original
                        .as_ref()
                        .map_or(Action::Add, |m| Action::Machine(m.name.clone())),
                    Page::Remove(m) => Action::Machine(m.name.clone()),
                    Page::Pick(_) | Page::Prefix => Action::Add,
                };
                self.settings_main(Some(back));
            }
            K::Up | K::BackTab => menu.index = index.saturating_sub(1),
            K::Tab if key.ui(false).modifiers.contains(Mod::SHIFT) => {
                menu.index = index.saturating_sub(1)
            }
            K::Down | K::Tab => menu.index = next,
            K::Enter if text => menu.index = next,
            K::Home if !text => menu.index = 0,
            K::End if !text => menu.index = last,
            K::Char('k') if !text => menu.index = index.saturating_sub(1),
            K::Char('j') if !text => menu.index = next,
            K::Char('r') if matches!(menu.page, Page::Main) => {
                if self.settings_action(0) == Some(Action::Restart) {
                    self.settings_apply(Action::Restart, true);
                }
            }
            K::Left | K::Right
                if matches!(
                    action,
                    Some(
                        Action::Sidebar
                            | Action::Width
                            | Action::Accent
                            | Action::Updates
                            | Action::Log
                            | Action::Field(_)
                    )
                ) =>
            {
                self.settings_apply(action.unwrap(), code == K::Right)
            }
            K::Enter | K::Char(' ') => {
                if let Some(action) = action {
                    self.settings_apply(action, true)
                }
            }
            _ => {}
        }
    }

    /// Return to the main page. Restarting is only ever selected on purpose,
    /// so a second Enter cannot trigger it.
    fn settings_main(&mut self, select: Option<Action>) {
        let Some(menu) = &mut self.settings else {
            return;
        };
        menu.open(Page::Main, 0);
        let first = self.settings_actions();
        if first.first() == Some(&Action::Restart) {
            self.settings.as_mut().unwrap().index = 1;
        }
        if let Some(action) = select {
            self.focus_settings(action);
        }
    }

    /// Select this action's row on the current page, if it is there.
    fn focus_settings(&mut self, action: Action) {
        let index = self.settings_actions().iter().position(|a| *a == action);
        if let (Some(index), Some(menu)) = (index, &mut self.settings) {
            menu.index = index;
        }
    }

    fn settings_apply(&mut self, action: Action, forward: bool) {
        let main = |app: &Self| {
            let menu = app.settings.as_ref();
            menu.is_some_and(|m| matches!(m.page, Page::Main))
        };
        let stay = main(self).then(|| action.clone());
        self.settings_perform(action, forward);
        self.adopt_settings();
        // Rows can move, for example after a change made in another window.
        if let Some(action) = stay
            && main(self)
        {
            self.focus_settings(action);
        }
    }

    fn settings_perform(&mut self, action: Action, forward: bool) {
        self.dirty = true;
        self.presented = false;
        let menu = self.settings.as_mut().unwrap();
        match action {
            Action::Restart => {
                // The file can change until the last moment. Never leave a
                // working session for a start that would fail.
                match Config::load(&menu.setup.path, &menu.setup.overrides) {
                    Ok(config) => menu.setup.config = config,
                    Err(e) => {
                        menu.problem = Some(format!("Cannot restart · {e:#}"));
                        return;
                    }
                }
                if !menu.restart_needed() {
                    menu.problem = Some("Nothing to apply · the file matches this run".into());
                } else if let Some(exe) = &menu.setup.exe {
                    self.restart = Some(exe.clone());
                    self.quit = true;
                }
            }
            Action::Machine(name) => {
                if let Some(m) = menu
                    .setup
                    .config
                    .machines()
                    .into_iter()
                    .find(|m| m.name == name)
                {
                    menu.open(Page::Machine(Box::new(Form::new(Some(m)))), 0);
                }
            }
            // Its message is in the footer whenever it is selected.
            Action::Extra(_) => {}
            Action::Add => {
                let hosts = config::ssh_hosts(&menu.setup.home);
                menu.open(Page::Pick(hosts), 0);
            }
            Action::Host(host) => {
                let mut form = Form::new(None);
                form.remote = true;
                form.host.insert(&host);
                menu.open(Page::Machine(Box::new(form)), 0);
                // Everything is filled in. Testing is the useful next step.
                self.focus_settings(Action::Test);
            }
            Action::OtherHost => {
                let mut form = Form::new(None);
                form.remote = true;
                menu.open(Page::Machine(Box::new(form)), 0);
                self.focus_settings(Action::Field(Field::Host));
            }
            Action::ThisComputer => menu.open(Page::Machine(Box::new(Form::new(None))), 0),
            Action::Sidebar => {
                self.show_sidebar(self.hide_sidebar);
            }
            Action::Width => {
                let (min, max) = (*WIDTHS.start(), *WIDTHS.end());
                let width = if forward {
                    self.sidebar.saturating_add(2)
                } else {
                    self.sidebar.saturating_sub(2)
                };
                self.set_sidebar_width(width.clamp(min, max));
            }
            Action::Accent => {
                let all = Accent::ALL;
                let at = all.iter().position(|a| *a == self.accent).unwrap_or(0);
                let step = if forward { 1 } else { all.len() - 1 };
                let accent = all[(at + step) % all.len()];
                if menu.edit(Edit::Set("accent", accent.name().into())) {
                    self.accent = accent;
                }
            }
            Action::Prefix => menu.open(Page::Prefix, 0),
            Action::Updates => {
                let value = !menu.setup.config.update_check;
                menu.edit(Edit::Set("update_check", value.into()));
            }
            Action::Log => {
                let value = !menu.setup.config.log;
                menu.edit(Edit::Set("log", value.into()));
            }
            Action::Field(field) => {
                if let Page::Machine(form) = &mut menu.page {
                    match field {
                        Field::Place => form.remote = !form.remote,
                        Field::Kind => {
                            form.kind = match form.kind {
                                Kind::Rex => Kind::Herdr,
                                Kind::Herdr => Kind::Rex,
                            }
                        }
                        _ => return,
                    }
                    form.test = Test::None;
                    menu.cancel_test();
                }
            }
            Action::Test => {
                let machines = menu.setup.config.machines();
                let Page::Machine(form) = &mut menu.page else {
                    return;
                };
                if form.test == Test::Running {
                    return;
                }
                menu.problem = None;
                menu.token += 1;
                // Resolve through the same code as startup.
                let connection = form.machine(&machines).and_then(|m| {
                    Config::only(&m)
                        .connections(&Overrides::default())
                        .map_err(|e| format!("{e:#}"))
                });
                match connection {
                    Err(e) => form.test = Test::Failed(e),
                    Ok(mut list) => {
                        form.test = Test::Running;
                        let (tx, token) = (menu.tx.clone(), menu.token);
                        menu.task = Some(tokio::spawn(async move {
                            let result = backend::check(list.remove(0)).await;
                            let _ = tx.send((token, result.map_err(|e| causes(&e))));
                        }));
                    }
                }
            }
            Action::Save => {
                let machines = menu.setup.config.machines();
                let Page::Machine(form) = &menu.page else {
                    return;
                };
                let original = form.original.clone();
                match form.machine(&machines) {
                    Err(e) => menu.problem = Some(e),
                    Ok(machine) => {
                        let name = machine.name.clone();
                        if menu.edit(Edit::Save(original, machine)) {
                            self.settings_main(Some(Action::Machine(name)));
                        }
                    }
                }
            }
            Action::Remove => {
                if let Page::Machine(form) = &menu.page
                    && let Some(m) = &form.original
                {
                    let machine = m.clone();
                    menu.open(Page::Remove(machine), 0);
                }
            }
            Action::Confirm => {
                if let Page::Remove(machine) = &menu.page {
                    let machine = machine.clone();
                    if menu.edit(Edit::Remove(machine)) {
                        self.settings_main(None);
                    }
                }
            }
            Action::Back => {
                if let Page::Remove(machine) = &menu.page {
                    let name = machine.name.clone();
                    self.settings_main(Some(Action::Machine(name)));
                }
            }
        }
    }

    fn set_sidebar_width(&mut self, width: u16) {
        // A width of zero used to be the only way to hide it. Keep it hidden.
        if self.hide_sidebar && !self.show_sidebar(false) {
            return;
        }
        if let Some(menu) = &mut self.settings
            && menu.edit(Edit::Set("sidebar_width", i64::from(width).into()))
        {
            self.sidebar = width;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    struct Rig {
        app: App,
        term: Terminal<TestBackend>,
        root: tempfile::TempDir,
    }
    impl Rig {
        fn new(text: &str, overrides: Overrides) -> Self {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("config.toml");
            std::fs::write(&path, text).unwrap();
            std::fs::create_dir(root.path().join(".ssh")).unwrap();
            std::fs::write(root.path().join(".ssh/config"), "Host mba\nHost vm\n").unwrap();
            let config = Config::read(&path).unwrap();
            let hosts = config.connections(&overrides).unwrap();
            let hosts = hosts
                .into_iter()
                .map(|c| Host {
                    id: c.name.clone(),
                    title: c.name,
                    capabilities: Cap::all(),
                })
                .collect();
            let mut app = App::new(hosts, 'b', config.sidebar_width);
            app.enable_settings(Setup {
                path,
                config,
                overrides,
                exe: Some("/corral".into()),
                home: root.path().into(),
                log: false,
                updates: true,
            });
            let term = Terminal::new(TestBackend::new(100, 30)).unwrap();
            Self { app, term, root }
        }
        fn screen(&mut self) -> String {
            self.term.draw(|f| self.app.draw(f)).unwrap();
            let buffer = self.term.backend().buffer();
            buffer
                .content
                .chunks(usize::from(buffer.area.width))
                .map(|row| row.iter().map(|c| c.symbol()).collect::<String>() + "\n")
                .collect()
        }
        fn press(&mut self, code: K, modifiers: Mod) {
            self.screen();
            self.app.input(Input::Key(KeyEvent::new(code, modifiers)));
        }
        fn keys(&mut self, codes: &[K]) {
            for &code in codes {
                self.press(code, Mod::NONE);
            }
        }
        fn open(&mut self) -> String {
            self.press(K::Char('b'), Mod::CONTROL);
            self.keys(&[K::Char('m')]);
            self.screen()
        }
        fn choose(&mut self, label: &str) -> String {
            for _ in 0..40 {
                let screen = self.screen();
                let menu = self.app.settings.as_ref().unwrap();
                let rows = self.app.settings_rows(menu, 62).1;
                let at = rows
                    .iter()
                    .filter(|r| r.action.is_some())
                    .position(|r| r.text.starts_with(label))
                    .unwrap_or_else(|| panic!("no {label:?} in {screen}"));
                match at.cmp(&menu.index) {
                    std::cmp::Ordering::Less => self.keys(&[K::Up]),
                    std::cmp::Ordering::Greater => self.keys(&[K::Down]),
                    std::cmp::Ordering::Equal => {
                        self.keys(&[K::Enter]);
                        return self.screen();
                    }
                }
            }
            panic!("cannot reach {label:?}")
        }
        fn saved(&self) -> Config {
            Config::read(&self.root.path().join("config.toml")).unwrap()
        }
        fn click(&mut self, label: &str) {
            let screen = self.screen();
            let (y, line) = screen
                .lines()
                .enumerate()
                .find(|(_, l)| l.contains(label))
                .unwrap();
            let x = line[..line.find(label).unwrap()].chars().count() + 1;
            self.app.input(Input::Mouse(MouseEvent {
                kind: M::Down(MouseButton::Left),
                column: x as u16,
                row: y as u16,
                modifiers: Mod::NONE,
            }));
        }
    }

    #[test]
    fn add_edit_and_remove_an_ssh_machine() {
        let mut rig = Rig::new("", Overrides::default());
        let screen = rig.open();
        assert!(screen.contains("herdr-core") && !screen.contains("Restart Corral"));
        let screen = rig.choose("+ Add a machine");
        assert!(screen.contains("ssh mba") && screen.contains("ssh vm"));
        let screen = rig.choose("ssh mba");
        assert!(screen.contains("mba (automatic)"), "{screen}");
        let screen = rig.choose("Save");
        assert!(screen.contains("Restart Corral to apply"), "{screen}");
        assert!(screen.contains("after restart"));
        // Another Enter opens the saved machine. It never restarts Corral.
        rig.keys(&[K::Enter]);
        assert!(rig.screen().contains("Edit machine") && !rig.app.quit);
        rig.keys(&[K::Esc, K::Esc]);
        rig.open();
        rig.keys(&[K::Enter, K::Esc]);
        assert!(!rig.app.quit);
        let saved = rig.saved();
        assert_eq!(saved.backends, ["herdr-core", "rex", "mba=rex"]);
        assert_eq!(saved.ssh["mba"], "mba");
        assert!(saved.sockets.is_empty());

        // A rename keeps its place. A second machine on the host gets its own name.
        rig.choose("mba");
        for _ in 0..3 {
            rig.keys(&[K::Backspace]);
        }
        for c in "laptop".chars() {
            rig.keys(&[K::Char(c)]);
        }
        rig.choose("Save");
        // Without a name an existing machine keeps the one it has.
        rig.choose("laptop");
        rig.press(K::Char('u'), Mod::CONTROL);
        rig.keys(&[K::Down]);
        assert!(rig.screen().contains("laptop (automatic)"));
        rig.choose("Save");
        rig.choose("+ Add a machine");
        rig.choose("ssh mba");
        rig.choose("Server");
        rig.choose("Save");
        rig.choose("+ Add a machine");
        let screen = rig.choose("ssh mba");
        assert!(screen.contains("mba-rex (automatic)"), "{screen}");
        rig.keys(&[K::Esc]);
        assert_eq!(
            rig.saved().backends,
            ["herdr-core", "rex", "laptop=rex", "mba=herdr-core"]
        );

        for name in ["laptop", "mba"] {
            rig.choose(name);
            let screen = rig.choose("Remove this machine");
            assert!(screen.contains(&format!("Remove {name} from Corral?")));
            // Enter on the first choice must never remove anything.
            rig.keys(&[K::Enter]);
            assert!(rig.saved().ssh.contains_key(name));
            rig.choose(name);
            rig.choose("Remove this machine");
            rig.choose("Yes, remove");
        }
        // Back to the machines this run started with, so nothing to restart.
        assert!(!rig.screen().contains("Restart Corral"));
        assert_eq!(rig.saved().backends, ["herdr-core", "rex"]);
    }

    #[test]
    fn appearance_applies_now_and_is_saved() {
        let mut rig = Rig::new("# note\n", Overrides::default());
        assert!(rig.screen().contains("corral"));
        rig.click("≡ Settings");
        assert!(rig.screen().contains("Machines"));
        rig.choose("Sidebar  ");
        assert!(rig.app.hide_sidebar && !rig.saved().sidebar);
        rig.choose("Sidebar  ");
        rig.keys(&[K::Esc]);
        for hidden in [true, false] {
            rig.press(K::Char('b'), Mod::CONTROL);
            rig.keys(&[K::Char('b')]);
            assert_eq!(
                (rig.app.hide_sidebar, rig.saved().sidebar),
                (hidden, !hidden)
            );
        }
        rig.open();
        rig.choose("Sidebar width");
        assert_eq!((rig.app.sidebar, rig.saved().sidebar_width), (26, 26));
        rig.keys(&[K::Left, K::Left]);
        assert_eq!((rig.app.sidebar, rig.saved().sidebar_width), (22, 22));
        // Rows added elsewhere must not move the selection to another setting.
        config::edit(
            &rig.root.path().join("config.toml"),
            &Overrides::default(),
            Edit::Save(
                None,
                Machine {
                    name: "new".into(),
                    ..Default::default()
                },
            ),
        )
        .unwrap();
        rig.keys(&[K::Right, K::Left]);
        assert_eq!(rig.saved().sidebar_width, 22);
        let index = rig.app.settings.as_ref().unwrap().index;
        assert!(rig.app.settings_action(index) == Some(Action::Width));
        let new = rig.saved().machines().pop().unwrap();
        rig.app.settings.as_mut().unwrap().edit(Edit::Remove(new));
        rig.app.focus_settings(Action::Width);
        assert!(!rig.screen().contains("fit here"));
        for _ in 0..8 {
            rig.keys(&[K::Right]);
        }
        assert!(rig.screen().contains("‹ 38 › · 33 fit here"));
        rig.click("Accent color");
        assert_eq!(rig.saved().accent, Accent::Blue);
        assert_eq!(rig.app.accent().fg, Some(ratatui::style::Color::Blue));

        rig.choose("Prefix key");
        rig.press(K::Char('i'), Mod::CONTROL);
        assert!(rig.screen().contains("indistinguishable"));
        rig.press(K::Char('c'), Mod::CONTROL);
        assert!(rig.app.prefix == 'b' && rig.screen().contains("cancels in menus"));
        rig.press(K::Char('a'), Mod::CONTROL);
        assert_eq!(rig.saved().prefix, "ctrl-b");
        rig.choose("Prefix key");
        rig.press(K::Char('a'), Mod::CONTROL);
        assert_eq!((rig.app.prefix, &*rig.saved().prefix), ('a', "ctrl-a"));
        assert!(!rig.screen().contains("Restart Corral"));

        rig.choose("Write a log file");
        assert!(rig.screen().contains("Restart Corral"));
        rig.choose("Write a log file");
        rig.click("Write a log file");
        assert!(rig.saved().log);
        // The restart rows moved the list. The second click is on another row.
        rig.screen();
        let (at, _, _) = rig.app.settings.as_ref().unwrap().clicked.clone().unwrap();
        for _ in 0..3 {
            rig.app.input(Input::Mouse(MouseEvent {
                kind: M::Down(MouseButton::Left),
                column: at.x,
                row: at.y,
                modifiers: Mod::NONE,
            }));
            rig.screen();
        }
        assert!(rig.saved().update_check && rig.saved().log);
        // The reason to restart can disappear before the key is pressed.
        let path = rig.root.path().join("config.toml");
        let changed = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, changed.replace("log = true", "log = false")).unwrap();
        rig.keys(&[K::Char('r')]);
        assert!(rig.screen().contains("Nothing to apply") && !rig.app.quit);
        std::fs::write(&path, changed).unwrap();
        rig.keys(&[K::Esc]);
        rig.press(K::Char('a'), Mod::CONTROL);
        rig.keys(&[K::Char('m'), K::Char('r')]);
        assert!(rig.app.quit && rig.app.restart.is_some());
        let text = std::fs::read_to_string(rig.root.path().join("config.toml")).unwrap();
        assert!(text.contains("# note"));
    }

    #[test]
    fn mistakes_are_explained_and_never_saved() {
        let mut rig = Rig::new("", Overrides::default());
        rig.open();
        rig.choose("+ Add a machine");
        rig.choose("Another SSH host");
        assert!(rig.screen().contains("▏(required)"));
        assert!(rig.choose("Save").contains("Enter the SSH host"));
        rig.choose("SSH host"); // Enter moves on from a text field.
        rig.keys(&[K::Up]);
        rig.app.input(Input::Paste("me@box".into()));
        assert!(!rig.screen().contains("Enter the SSH host"));
        rig.choose("Name");
        rig.keys(&[K::Up, K::Char('=')]);
        assert!(rig.choose("Test connection").contains("cannot contain ="));
        rig.choose("Name");
        rig.keys(&[K::Up, K::Backspace]);
        rig.choose("Socket");
        rig.keys(&[K::Up]);
        rig.app.input(Input::Paste("relative".into()));
        let screen = rig.choose("Save");
        assert!(
            screen.contains("Not saved") && screen.contains("absolute"),
            "{screen}"
        );
        assert_eq!(rig.saved(), Config::default());

        // The menu still opens and explains a file broken since startup.
        rig.keys(&[K::Esc, K::Esc]);
        std::fs::write(rig.root.path().join("config.toml"), "log = 3").unwrap();
        assert!(rig.open().contains("Invalid configuration"));
        assert!(rig.choose("Sidebar  ").contains("Not saved"));
        assert!(!rig.app.hide_sidebar);
    }

    #[test]
    fn command_line_connections_are_not_mixed_with_saved_ones() {
        let mut rig = Rig::new(
            "",
            Overrides {
                backends: vec!["only=rex".into()],
                ..Default::default()
            },
        );
        rig.app.event(0, Event::Connection(Connection::Connected));
        let screen = rig.open();
        assert!(screen.contains("uses --backend"));
        let only = screen
            .lines()
            .any(|l| l.contains("this computer") && l.contains("● connected"));
        assert!(only, "{screen}");
        let reason = "rex does not answer at /a/very/long/path/to/the/server.sock";
        rig.app.event(
            0,
            Event::Connection(Connection::Disconnected(reason.into())),
        );
        rig.choose("only");
        assert!(rig.screen().contains("From the command line"));
        rig.keys(&[K::Up, K::Down]);
        // Look at the message itself. The page behind shows the reason too.
        let menu = rig.app.settings.as_ref().unwrap();
        assert!(menu.problem.is_none());
        let footer = rig.app.settings_rows(menu, 200).2;
        assert!(
            footer[0].text.contains("only · rex does not answer")
                && footer[0].text.contains("/the/server.sock")
        );
        rig.choose("+ Add a machine");
        rig.choose("ssh vm");
        let screen = rig.choose("Save");
        assert!(!screen.contains("Restart Corral"), "{screen}");
        assert_eq!(rig.saved().ssh["vm"], "vm");

        // Saved values still apply to a machine that --backend selects.
        let mut rig = Rig::new(
            "",
            Overrides {
                backends: vec!["rex".into()],
                ..Default::default()
            },
        );
        rig.app.event(0, Event::Connection(Connection::Connected));
        rig.term = Terminal::new(TestBackend::new(40, 24)).unwrap();
        assert!(rig.open().contains("rex           ● connected"));
        rig.choose("rex");
        rig.choose("Socket");
        rig.keys(&[K::Up]);
        rig.app.input(Input::Paste("/new".into()));
        rig.choose("Save");
        assert_eq!(rig.saved().sockets["rex"], "/new");
        assert!(rig.screen().contains("Restart to apply"));
    }

    #[test]
    fn outside_changes_survive_and_block_an_unsafe_restart() {
        let mut rig = Rig::new("[sockets]\nrex = '/old'\n", Overrides::default());
        let path = rig.root.path().join("config.toml");
        rig.open();
        rig.choose("rex");
        std::fs::write(&path, "[sockets]\nrex = '/new'\n").unwrap();
        rig.choose("Server");
        assert!(rig.choose("Save").contains("changed outside this menu"));
        assert_eq!(rig.saved().sockets["rex"], "/new");
        rig.keys(&[K::Esc]);
        // An untouched path is saved exactly as it was, even with an odd name.
        std::fs::write(&path, "[sockets]\nrex = '/new '\n").unwrap();
        rig.keys(&[K::Esc]);
        rig.open();
        rig.choose("rex");
        rig.choose("Save");
        assert_eq!(rig.saved().sockets["rex"], "/new ");
        assert!(rig.choose("rex").contains("/new"));
        rig.keys(&[K::Esc]);
        rig.choose("Write a log file");
        std::fs::write(&path, "backends = ['oops']").unwrap();
        rig.keys(&[K::Char('r')]);
        assert!(rig.screen().contains("Cannot restart") && !rig.app.quit);
        rig.keys(&[K::Esc]);
        assert!(rig.open().contains("Invalid configuration"));
        rig.keys(&[K::Char('r')]);
        assert!(!rig.app.quit);
    }

    #[test]
    fn no_window_hides_the_text_of_the_selected_row() {
        let name = "a-machine-with-quite-a-long-name";
        let host = "someone@a-rather-long-host-name.example.org";
        let text = format!(
            "backends = ['rex', '{name}=herdr-core']\n[ssh]\n{name} = '{host}'\n[sockets]\n{name} = '/a/long/path/to/the/server.sock'\n"
        );
        let mut rig = Rig::new(&text, Overrides::default());
        std::fs::write(
            rig.root.path().join(".ssh/config"),
            format!("Host {host}\n"),
        )
        .unwrap();
        // The same, for a machine that only an option names.
        let only = "option-only-machine-with-a-long-name";
        let setup = &mut rig.app.settings.as_mut().unwrap().setup;
        setup.overrides.backends = vec!["rex".into(), format!("{only}=rex")];
        rig.open();
        for page in ["main", "add", name, "remove"] {
            match page {
                "add" => drop(rig.choose("+ Add a machine")),
                "remove" => drop(rig.choose("Remove this machine")),
                "main" => {}
                name => {
                    rig.keys(&[K::Esc]);
                    rig.app.focus_settings(Action::Machine(name.into()));
                    rig.keys(&[K::Enter]);
                }
            }
            for index in 0..rig.app.settings_actions().len() {
                rig.app.settings.as_mut().unwrap().index = index;
                for width in 8..=62 {
                    let menu = rig.app.settings.as_ref().unwrap();
                    let (title, rows, footer) = rig.app.settings_rows(menu, width);
                    let row = rows
                        .iter()
                        .filter(|r| r.action.is_some())
                        .nth(index)
                        .unwrap();
                    let below: String = footer.iter().map(|r| r.text.replace(' ', "")).collect();
                    let whole = |text: &str| below.contains(&text.replace(' ', ""));
                    let seen = match row.action.as_ref().unwrap() {
                        Action::Machine(name) | Action::Extra(name) => {
                            row.text.contains(&**name) || whole(name)
                        }
                        Action::Host(host) => row.text.width() <= width || whole(host),
                        Action::Field(Field::Host) => whole(host) || row.text.contains(host),
                        Action::Field(Field::Name) => whole(name) || row.text.contains(name),
                        Action::Field(Field::Socket) => {
                            whole("/to/the/server.sock") || row.text.contains("server.sock")
                        }
                        action @ (Action::Updates | Action::Width) if width >= 14 => {
                            let name = match action {
                                Action::Updates => "Check for updates",
                                _ => "Sidebar width",
                            };
                            row.text.starts_with(name) || whole(name)
                        }
                        _ => row.text.trim_end().width() <= width || whole(&row.text),
                    };
                    assert!(seen, "{page} {width} {title:?} {:?} {below:?}", row.text);
                }
                for (width, height) in [(12, 5), (17, 7), (31, 9), (70, 24)] {
                    rig.term = Terminal::new(TestBackend::new(width, height)).unwrap();
                    rig.screen();
                    let menu = rig.app.settings.as_ref().unwrap();
                    assert!(menu.rows.iter().any(|(_, at)| *at == index));
                }
            }
            rig.term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        }
    }

    #[test]
    fn a_window_too_narrow_for_the_sidebar_says_so() {
        let mut rig = Rig::new("", Overrides::default());
        assert!(!rig.open().contains("no room here"));
        rig.term = Terminal::new(TestBackend::new(50, 24)).unwrap();
        rig.screen();
        assert!(rig.screen().contains("shown · no room here"));
    }

    #[test]
    fn options_that_win_offer_no_restart() {
        let mut rig = Rig::new("", Overrides::default());
        let setup = &mut rig.app.settings.as_mut().unwrap().setup;
        (setup.log, setup.updates) = (true, false);
        assert!(rig.open().contains("on in this run"));
        rig.choose("Check for updates");
        let screen = rig.choose("Write a log file");
        assert!(!screen.contains("Restart Corral"), "{screen}");
        assert!(rig.saved().log && !rig.saved().update_check);
    }

    #[test]
    fn options_that_replace_saved_values_are_named() {
        let mut rig = Rig::new(
            "",
            Overrides {
                ssh: vec![("rex".into(), "vm".into())],
                sockets: vec![("rex".into(), "/r".into())],
                ..Default::default()
            },
        );
        let screen = rig.open();
        assert!(screen.contains("ssh vm") && screen.contains("uses --ssh or --socket"));
        let screen = rig.choose("rex");
        assert!(screen.contains("--ssh vm --socket /r instead"), "{screen}");
        assert!(screen.contains("Test uses the values"));
        // The option still wins after a restart, so there is nothing to apply.
        rig.choose("Location");
        rig.choose("SSH host");
        rig.keys(&[K::Up]);
        rig.app.input(Input::Paste("mba".into()));
        assert!(!rig.choose("Save").contains("Restart Corral"));
        assert_eq!(rig.saved().ssh["rex"], "mba");
    }

    #[test]
    fn unsaved_and_zero_width_sidebars_are_handled() {
        let mut rig = Rig::new("sidebar_width = 0\n", Overrides::default());
        assert!(rig.open().contains("hidden"));
        rig.choose("Sidebar width");
        assert!(!rig.saved().sidebar && rig.app.hide_sidebar);
        std::fs::write(rig.root.path().join("config.toml"), "sidebar_width = 0").unwrap();
        rig.app.sidebar = 0;
        rig.keys(&[K::Esc]);
        rig.press(K::Char('b'), Mod::CONTROL);
        rig.keys(&[K::Char('b')]);
        assert!(rig.screen().contains("≡ Settings"));
        assert_eq!(rig.saved().sidebar_width, 24);
        std::fs::write(rig.root.path().join("config.toml"), "log = 3").unwrap();
        rig.press(K::Char('b'), Mod::CONTROL);
        rig.keys(&[K::Char('b')]);
        let screen = rig.screen();
        assert!(screen.contains("for this run only") && rig.app.hide_sidebar);
        assert!(rig.open().contains("hidden · this run only"));
        rig.keys(&[K::Esc]);
        let path = rig.root.path().join("config.toml");
        std::fs::write(
            &path,
            "accent = 'red'\nprefix = 'ctrl-g'\nsidebar_width = 30",
        )
        .unwrap();
        assert!(rig.open().contains("hidden") && rig.app.sidebar == 30);
        assert!(rig.app.accent == Accent::Red && rig.app.prefix == 'g');
        rig.keys(&[K::Esc]);
        rig.app.prefix = 'b';
        std::fs::write(&path, "log = 3").unwrap();
        rig.keys(&[K::Esc]);
        // Errors stay in view wherever the selection is.
        rig.term = Terminal::new(TestBackend::new(60, 10)).unwrap();
        rig.open();
        assert!(rig.choose("Write a log file").contains("Not saved"));
        // Several keys can arrive before the next frame.
        for code in [K::End, K::Down, K::Up, K::End, K::Tab] {
            rig.app.input(Input::Key(KeyEvent::new(code, Mod::NONE)));
        }
        assert!(rig.screen().contains("Not saved"));
        let last = rig.app.settings_actions().len() - 1;
        assert_eq!(rig.app.settings.as_ref().unwrap().index, last);
    }

    #[test]
    fn stale_test_results_are_ignored_and_small_windows_stay_usable() {
        let mut rig = Rig::new("[ssh]\nrex = 'vm'\n", Overrides::default());
        rig.app.event(
            1,
            Event::Connection(Connection::Disconnected("SSH · refused".into())),
        );
        rig.open();
        assert!(!rig.screen().contains("rex · SSH · refused"));
        rig.keys(&[K::Down]);
        assert!(rig.screen().contains("rex · SSH · refused"));
        let screen = rig.choose("rex");
        assert!(screen.contains("Now · ○ SSH · refused"), "{screen}");
        let menu = rig.app.settings.as_mut().unwrap();
        let (tx, token) = (menu.tx.clone(), menu.token);
        tx.send((token, Err("SSH · Permission denied".into())))
            .unwrap();
        rig.app.poll_settings();
        let screen = rig.screen();
        assert!(screen.contains("✗ SSH · Permission denied") && screen.contains("ssh vm"));
        // After an edit the old connection's error no longer describes it.
        let running = rig.app.settings.as_ref().unwrap().setup.config.clone();
        rig.app
            .settings
            .as_mut()
            .unwrap()
            .setup
            .config
            .ssh
            .insert("rex".into(), "other".into());
        rig.app.settings.as_mut().unwrap().page = Page::Main;
        rig.app.focus_settings(Action::Machine("rex".into()));
        let menu = rig.app.settings.as_ref().unwrap();
        assert!(rig.app.settings_rows(menu, 62).2.is_empty());
        rig.app.settings.as_mut().unwrap().setup.config = running;
        rig.choose("rex");
        rig.choose("Server");
        tx.send((token, Ok(()))).unwrap();
        rig.app.poll_settings();
        assert!(!rig.screen().contains("✓"));

        // A long reason can be read to its end in any window.
        for value in ["shown", "24", "cyan", "Ctrl-b", "on", "off"] {
            let settings = [
                "Sidebar",
                "Sidebar width",
                "Accent color",
                "Prefix key",
                "Check for updates",
                "Write a log file",
            ];
            let at = ["shown", "24", "cyan", "Ctrl-b", "on", "off"]
                .iter()
                .position(|v| *v == value)
                .unwrap();
            let mut tiny = Rig::new("", Overrides::default());
            tiny.open();
            tiny.term = Terminal::new(TestBackend::new(12, 5)).unwrap();
            for _ in 0..3 + at {
                tiny.keys(&[K::Down]);
            }
            let screen = tiny.screen();
            assert!(
                screen.contains(&format!("│ {value:<6}")),
                "{} {screen}",
                settings[at]
            );
            assert!(screen.contains(&settings[at][..5]), "{screen}");
        }
        let reason = format!("SSH · {} THE-END", "long words ".repeat(90));
        tx.send((rig.app.settings.as_ref().unwrap().token, Err(reason)))
            .unwrap();
        rig.app.poll_settings();
        rig.term = Terminal::new(TestBackend::new(29, 7)).unwrap();
        assert!(rig.screen().contains("PgDn") && !rig.screen().contains("THE-END"));
        let mut seen = String::new();
        for _ in 0..90 {
            rig.keys(&[K::PageDown]);
            seen += &rig.screen();
        }
        assert!(seen.contains("THE-END") && rig.screen().contains("PgUp"));
        rig.term = Terminal::new(TestBackend::new(16, 12)).unwrap();
        rig.choose("SSH host");
        rig.keys(&[K::Up, K::Char('x')]);
        assert!(rig.screen().contains("vmx▏"), "{}", rig.screen());
        rig.term = Terminal::new(TestBackend::new(12, 5)).unwrap();
        let screen = rig.screen();
        assert!(
            screen.contains("vmx▏") && screen.contains("Host"),
            "{screen}"
        );
        rig.keys(&[K::Down]);
        let screen = rig.screen();
        assert!(
            screen.contains("Type") && screen.contains("herdr"),
            "{screen}"
        );
        rig.keys(&[K::Esc]);
        rig.term = Terminal::new(TestBackend::new(24, 22)).unwrap();
        let screen = rig.screen();
        for value in ["shown", "24", "cyan", "Ctrl-b", "refused", " on ", " off "] {
            assert!(screen.contains(value), "no {value:?} in {screen}");
        }

        for (width, height) in [(12, 5), (20, 6), (40, 9), (100, 12)] {
            rig.term = Terminal::new(TestBackend::new(width, height)).unwrap();
            rig.keys(&[K::Esc, K::Esc]);
            rig.open();
            for _ in 0..20 {
                rig.keys(&[K::Down]);
                rig.screen();
                let menu = rig.app.settings.as_ref().unwrap();
                assert!(menu.rows.iter().any(|(_, index)| *index == menu.index));
            }
        }
    }
}
