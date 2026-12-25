mod copy;
mod editor;
#[cfg(test)]
mod model;
use editor::Editor;
mod position;
mod routing;
use routing::{Destination, Routing, Stroke};
mod settings;
pub use settings::Setup;
mod update;
mod view;
use crate::{
    backend::{Capabilities as Cap, *},
    clean,
    graphics::Draw,
    input,
    layout::{Divider, Tiles},
    terminal::{CopyView, Screen},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use crossterm::event::{
    Event as Input, KeyCode as K, KeyEvent, KeyEventKind, KeyModifiers as Mod, MouseButton,
    MouseEvent, MouseEventKind as M,
};
use ratatui::layout::{Position, Rect};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::Duration,
};

use tokio::time::Instant;

struct Restore {
    old: Id,
    token: u64,
    new: Option<Id>,
}

pub struct Server {
    restore: Option<Restore>,
    host: Host,
    local_home: Option<String>,
    rename_limits: RenameLimits,
    native_paste: bool,
    divider_mode: DividerMode,
    divider_spans: Vec<(Id, u32)>,
    connection: Connection,
    sessions: Vec<Session>,
    duplicate_sessions: HashMap<Id, usize>,
    preferred: Option<Id>,
    loaded: bool,
    terminal_quirks: TerminalQuirks,
    turns: HashMap<Id, u64>,
    version: Option<u64>,
    next_version: Option<u64>,
    desktop: HashMap<Id, usize>,
    next_desktop: HashMap<Id, usize>,
    closing_sessions: HashMap<Id, Id>,
    next_closing_sessions: HashMap<Id, Id>,
    next_exits: HashSet<Id>,
    problem: Option<String>,
    limits: HashMap<Id, Cap>,
}

impl Server {
    fn session_label(&self, session: &Session) -> String {
        match self.duplicate_sessions.get(&session.id) {
            Some(n) => format!("session {n} · {}", session.title),
            None => session.title.clone(),
        }
    }
    fn panes(&self) -> impl Iterator<Item = &Pane> {
        self.sessions
            .iter()
            .flat_map(|s| &s.tabs)
            .flat_map(|t| t.root.panes())
    }
    fn locate(&self, id: &Id) -> Option<(&Session, &Tab)> {
        self.sessions.iter().find_map(|s| {
            s.tabs
                .iter()
                .find(|t| t.root.panes().iter().any(|p| &p.id == id))
                .map(|t| (s, t))
        })
    }
    fn allows(&self, id: &Id, c: Cap) -> bool {
        id.backend == self.host.id
            && self.supports(c)
            && !(id.exited && c.intersects(Cap::INPUT | Cap::RESIZE | Cap::FOCUS))
            && self.limits.get(id).is_none_or(|caps| caps.contains(c))
    }
    fn restriction(&self, cap: Cap) -> &'static str {
        if !self.host.capabilities.contains(cap) {
            "Unavailable on this backend"
        } else if cap.intersects(Cap::CLOSE_PANE | Cap::CLOSE_TAB | Cap::CLOSE_SESSION) {
            "Cannot close · unsupported desktop content"
        } else if cap.intersects(Cap::RENAME_PANE | Cap::RENAME_TAB | Cap::RENAME_SESSION) {
            "Cannot rename · unsupported desktop content"
        } else if cap == Cap::CREATE_TAB {
            "Cannot create tab · unsupported desktop content"
        } else if cap == Cap::SPLIT {
            "Cannot split · unsupported desktop content"
        } else if cap == Cap::DIVIDER {
            "Cannot resize · fixed divider"
        } else {
            "Unavailable on this item"
        }
    }
    fn supports(&self, c: Cap) -> bool {
        self.host.capabilities.contains(c)
            && (c == Cap::RECONNECT || matches!(self.connection, Connection::Connected))
    }
}
// The displayed name is a label, never an identity. Automatic shell title
// changes and reorderings must not invalidate a pending action.
fn same_address(a: &Id, b: &Id) -> bool {
    a.backend == b.backend && a.local == b.local
}
fn replaced(target: &Target, prior: &HashSet<Id>, new: &[Session]) -> bool {
    let Some(now) = target.terminals(new) else {
        return true;
    };
    // Compare with the terminals seen when opening the prompt, even if
    // the old and replacement layouts briefly coexisted in an update.
    (matches!(target, Target::Tab(_)) && !prior.is_empty() && prior.is_disjoint(&now))
        || prior
            .iter()
            .any(|p| now.iter().any(|q| same_address(p, q) && p != q))
}
struct Confirmation {
    target: Target,
    label: String,
    name: String,
    desktop: usize,
    closing_session: Option<Id>,
    expected: HashSet<Id>,
    version: Option<u64>,
}
impl Confirmation {
    fn closing_session<'a>(target: &Target, map: &'a HashMap<Id, Id>) -> Option<&'a Id> {
        match target {
            Target::Tab(id) | Target::Pane(id) => map.get(id),
            Target::Session(_) => None,
        }
    }
    fn valid(&self, tree: &[Session], map: &HashMap<Id, Id>) -> bool {
        self.target.terminals(tree).as_ref() == Some(&self.expected)
            && self.closing_session.as_ref() == Self::closing_session(&self.target, map)
    }
    fn desktop_count(target: &Target, server: &Server) -> usize {
        let id = match target {
            Target::Session(id) | Target::Tab(id) | Target::Pane(id) => id,
        };
        server.desktop.get(id).copied().unwrap_or_default()
    }
}
fn target_name<'a>(target: &Target, tree: &'a [Session]) -> Option<&'a str> {
    let mut tabs = tree.iter().flat_map(|s| &s.tabs);
    Some(match target {
        Target::Session(id) => &tree.iter().find(|s| &s.id == id)?.title,
        Target::Tab(id) => &tabs.find(|t| &t.id == id)?.title,
        Target::Pane(id) => {
            &tabs
                .flat_map(|t| t.root.panes())
                .find(|p| &p.id == id)?
                .title
        }
    })
}
#[derive(Clone)]
struct SwitchItem {
    score: (u8, usize),
    server: usize,
    target: Option<Id>,
    name: String,
    cwd: String,
    location: Option<(usize, usize, usize, String)>,
}
impl SwitchItem {
    fn points_to(&self, server: usize, target: Option<&Id>) -> bool {
        self.server == server && self.target.as_ref() == target
    }
}

enum Overlay {
    Update,
    Settings,
    None,
    Help(usize),
    Switch(Editor, usize),
    PendingRename(K, Destination, Editor),
    Waiting(K, Destination),
    Rename(Target, Editor, HashSet<Id>),
    Confirm(Confirmation),
    Cancelled(&'static str),
    Refused(String),
    Copy(CopyView),
}
struct Capture {
    id: Id,
    button: MouseButton,
    mode: Modes,
    bounds: Rect,
    origin: (u16, u16),
    last: MouseEvent,
}
impl Capture {
    fn report(&self, event: MouseEvent) -> Vec<u8> {
        let coord = |n: u16, start: u16, extent: u16, offset: u16| {
            n.saturating_sub(start).min(extent - 1) + 1 + offset
        };
        input::mouse(
            event,
            coord(
                event.column,
                self.bounds.x,
                self.bounds.width,
                self.origin.0,
            ),
            coord(event.row, self.bounds.y, self.bounds.height, self.origin.1),
            self.mode,
        )
    }
}
struct LegacyClose {
    key: input::Key,
    at: Instant,
    repeats: usize,
    target: Option<Id>,
}
struct FocusGuard {
    program_exited: bool,
    last: Instant,
    // Kitty reports physical releases. Legacy text and paste delimiters
    // have no release, so require a gap before a standalone Return.
    held: HashSet<u32>,
    unframed: Option<Instant>,
    text: bool,
    paste: bool,
    pasting: bool,
}
impl FocusGuard {
    fn expired(&self) -> bool {
        self.program_exited && !self.pasting && self.last.elapsed() >= Duration::from_millis(250)
    }
    fn paste(&mut self, ongoing: bool) {
        self.paste = true;
        self.pasting = ongoing;
        self.last = Instant::now();
        self.unframed = Some(self.last);
    }
    fn standalone(&self) -> bool {
        self.held.is_empty()
            && !self.pasting
            && self
                .unframed
                .is_none_or(|last| last.elapsed() >= Duration::from_millis(150))
    }
}
const REPEAT_GAP: Duration = Duration::from_millis(70);
pub struct App {
    pub palette_tx: Option<tokio::sync::watch::Sender<Palette>>,
    opening: HashMap<Id, usize>,
    ready: HashSet<Id>,
    failed: HashMap<Id, String>,
    route: Routing,
    servers: Vec<Server>,
    foreground: bool,
    looked: HashMap<Id, u64>,
    active: usize,
    focus: Option<Id>,
    pending_focus: Option<Id>,
    position: position::PositionState,
    initial_selection: bool,
    screens: HashMap<Id, Screen>,
    attached: HashMap<Id, Size>,
    hidden: VecDeque<Id>,
    pub outbox: Vec<(usize, Request)>,
    pub draws: Vec<Draw>,
    pub palette: crate::terminal::Palette,
    hyperlinks: HashMap<(u16, u16), alacritty_terminal::term::cell::Hyperlink>,
    underlines: HashMap<(u16, u16), u8>,
    pub cursor: Option<Cursor>,
    pub clipboard: Option<String>,
    pub quit: bool,
    pub sending: bool,
    pub show_sending: bool,
    pub delivery_failed: bool,
    pub paste_aborted: bool,
    quit_hint: bool,
    pub dirty: bool,
    pub kitty: bool,
    pub native_kitty: bool,
    pub cell: (u16, u16),
    pub local_demo: bool,
    prefix: char,
    pending: bool,
    numbered: Option<Instant>,
    forwarded: HashMap<u32, Destination>,
    pub enhanced_keyboard: bool,
    legacy_guard: Option<LegacyClose>,
    sidebar: u16,
    hide_sidebar: bool,
    zoomed: HashSet<Id>,
    tab_history: HashMap<Id, Id>,
    body: Rect,
    updates: Option<update::Updates>,
    settings: Option<settings::Settings>,
    settings_button: Rect,
    accent: crate::config::Accent,
    pub restart: Option<std::path::PathBuf>,
    overlay: Overlay,
    presented: bool,
    switch_lost: bool,
    focus_guard: Option<FocusGuard>,
    // herdr-core may publish a frozen final frame between exit and removal.
    exited_focus: Option<Id>,
    popup_offset: usize,
    overlay_keys: HashSet<u32>,
    tiles: Tiles,
    links: Vec<(Rect, usize, Option<Id>)>,
    selection_drag: Option<copy::Drag>,
    frozen: Option<Screen>,
    search: copy::Search,
    clicks: Option<(Id, Position, Instant, u8)>,
    drag: Option<Divider>,
    drag_preview: Option<u16>,
    closing: HashSet<Id>,
    captures: Vec<Capture>,
    tree_start: usize,
    reveal_selection: bool,
    tree_area: Rect,
    message: Option<(String, Instant)>,
}

impl App {
    pub fn for_backends(backends: &[Box<dyn Backend>], prefix: char, sidebar: u16) -> Self {
        let mut app = Self::new(backends.iter().map(|b| b.host()).collect(), prefix, sidebar);
        for (server, backend) in app.servers.iter_mut().zip(backends) {
            server.terminal_quirks = backend.terminal_quirks();
            server.rename_limits = backend.rename_limits();
            server.native_paste = backend.native_paste();
            server.divider_mode = backend.divider_mode();
        }
        app
    }
    pub fn set_local_home(&mut self, home: &str, local: impl Fn(&str) -> bool) {
        let home = home.trim_end_matches('/');
        for s in &mut self.servers {
            s.local_home = (home.starts_with('/') && local(&s.host.id)).then(|| home.to_owned());
        }
    }
    pub fn new(hosts: Vec<Host>, prefix: char, sidebar: u16) -> Self {
        let servers = hosts
            .into_iter()
            .map(|host| Server {
                restore: None,
                host,
                local_home: None,
                rename_limits: RenameLimits::default(),
                native_paste: false,
                divider_mode: DividerMode::Live,
                divider_spans: vec![],
                connection: Connection::Connecting,
                sessions: vec![],
                duplicate_sessions: HashMap::new(),
                preferred: None,
                loaded: false,
                terminal_quirks: TerminalQuirks::default(),
                turns: HashMap::new(),
                version: None,
                next_version: None,
                desktop: HashMap::new(),
                next_desktop: HashMap::new(),
                closing_sessions: HashMap::new(),
                next_closing_sessions: HashMap::new(),
                next_exits: HashSet::new(),
                problem: None,
                limits: HashMap::new(),
            })
            .collect();
        Self {
            servers,
            foreground: true,
            looked: HashMap::new(),
            active: 0,
            focus: None,
            pending_focus: None,
            position: position::PositionState::default(),
            initial_selection: true,
            screens: HashMap::new(),
            attached: HashMap::new(),
            hidden: VecDeque::new(),
            outbox: vec![],
            draws: vec![],
            palette: Default::default(),
            hyperlinks: HashMap::new(),
            underlines: HashMap::new(),
            cursor: None,
            clipboard: None,
            quit: false,
            sending: false,
            show_sending: false,
            delivery_failed: false,
            paste_aborted: false,
            quit_hint: false,
            dirty: true,
            kitty: false,
            native_kitty: false,
            cell: (8, 16),
            local_demo: false,
            prefix,
            pending: false,
            numbered: None,
            forwarded: HashMap::new(),
            enhanced_keyboard: false,
            legacy_guard: None,
            opening: HashMap::new(),
            ready: HashSet::new(),
            failed: HashMap::new(),
            route: Routing::default(),
            palette_tx: None,
            sidebar,
            hide_sidebar: false,
            zoomed: HashSet::new(),
            tab_history: HashMap::new(),
            body: Rect::new(0, 0, 80, 24),
            updates: None,
            settings: None,
            settings_button: Rect::default(),
            accent: Default::default(),
            restart: None,
            overlay: Overlay::None,
            presented: false,
            switch_lost: false,
            focus_guard: None,
            exited_focus: None,
            popup_offset: 0,
            overlay_keys: HashSet::new(),
            tiles: Tiles::default(),
            links: vec![],
            selection_drag: None,
            frozen: None,
            search: copy::Search::default(),
            clicks: None,
            drag: None,
            drag_preview: None,
            closing: HashSet::new(),
            captures: vec![],
            tree_start: 0,
            reveal_selection: true,
            tree_area: Rect::default(),
            message: None,
        }
    }
    fn supports(&self, c: Cap) -> bool {
        let Some(s) = self.servers.get(self.active) else {
            return false;
        };
        if c == Cap::DIVIDER {
            return self.tiles.dividers.iter().any(|d| s.allows(&d.id, c));
        }
        if c.intersects(Cap::RECONNECT | Cap::CREATE_SESSION) {
            return s.supports(c);
        }
        if c.intersects(Cap::CREATE_TAB | Cap::CLOSE_SESSION | Cap::RENAME_SESSION) {
            return self.selected_session().is_some_and(|session| {
                s.allows(&session.id, c) && self.focus.as_ref().is_none_or(|id| s.allows(id, c))
            });
        }
        self.current().is_some_and(|(_, tab)| {
            self.focus.as_ref().is_some_and(|id| s.allows(id, c))
                && (!c.intersects(Cap::CLOSE_TAB | Cap::RENAME_TAB) || s.allows(&tab.id, c))
        })
    }
    pub fn notice(&mut self, text: &str) {
        self.message = Some((
            clean(&view::middle(text, 512)),
            Instant::now() + Duration::from_secs(4),
        ));
        self.dirty = true
    }
    fn request(&mut self, cap: Cap, req: Request) {
        let allowed = match &req {
            Request::Input(id, _)
            | Request::Paste(id, _)
            | Request::Pointer(id, _)
            | Request::FocusReport(id, _)
            | Request::Focus(id) => {
                self.servers[self.active].allows(id, cap) && !self.input_blocked(id)
            }
            Request::Divider(id, _) => self.servers[self.active].allows(id, cap),
            _ => self.supports(cap),
        };
        if allowed {
            self.outbox.push((self.active, req))
        } else {
            self.refused(cap)
        }
    }
    fn refused(&mut self, cap: Cap) {
        let reason = self
            .servers
            .get(self.active)
            .map_or("No server selected", |s| s.restriction(cap));
        self.unavailable(reason);
    }
    fn unavailable(&mut self, fallback: &str) {
        if let Some(server) = self.servers.get(self.active)
            && matches!(
                server.connection,
                Connection::Disconnected(_) | Connection::Reconnecting
            )
        {
            self.notice(&format!(
                "{} is offline · Ctrl-{} R to reconnect",
                view::middle(&server.host.title, 24),
                self.prefix
            ));
            return;
        }
        let problem = self
            .servers
            .get(self.active)
            .and_then(|s| s.problem.clone());
        self.notice(problem.as_deref().unwrap_or(fallback))
    }
    fn current(&self) -> Option<(&Session, &Tab)> {
        let server = self.servers.get(self.active)?;
        if !server.loaded || !matches!(server.connection, Connection::Connected) {
            return None;
        }
        server.locate(self.focus.as_ref()?)
    }
    // An empty desktop space can still receive a new tab.
    fn selected_session(&self) -> Option<&Session> {
        self.current().map(|(s, _)| s).or_else(|| {
            self.servers
                .get(self.active)?
                .sessions
                .iter()
                .find(|s| s.tabs.is_empty() && Some(&s.id) == self.focus.as_ref())
        })
    }
    fn can_quit_empty(&self) -> bool {
        self.servers
            .iter()
            .all(|s| matches!(s.connection, Connection::Disconnected(_)))
    }
    pub fn focused_bell(&self) -> bool {
        self.foreground
            && matches!(self.overlay, Overlay::None)
            && self.screen().is_some_and(|s| s.bell && s.offset() == 0)
    }
    pub fn focused_id(&self) -> Option<&Id> {
        self.focus.as_ref()
    }
    fn screen(&self) -> Option<&Screen> {
        self.screens.get(self.focus.as_ref()?)
    }
    fn focused_mut(&mut self) -> Option<&mut Screen> {
        self.screens.get_mut(self.focus.as_ref()?)
    }
    fn focus_event(&mut self, on: bool) {
        if self.screen().is_some_and(|s| s.modes().focus)
            && let Some(id) = self.focus.clone()
            && self.attached.contains_key(&id)
            && !self.input_blocked(&id)
            && !self.hidden.contains(&id)
        {
            self.request(Cap::INPUT, Request::FocusReport(id, on))
        }
    }
    fn leave_destination(&mut self) {
        if let Some(token) = self.route.follow.take() {
            self.release_queued(&Destination::Pending(token));
        }
    }
    fn guard_focus(&mut self, program_exited: bool, pasting: bool) {
        self.route.discard_line = false;
        self.numbered = None;
        self.pending = false;
        self.legacy_guard = None;
        self.cancel_drag("focus changed");
        self.overlay_keys.clear();
        // A second disappearance must never weaken a guard already in force.
        let guard = self.focus_guard.get_or_insert_with(|| FocusGuard {
            program_exited,
            last: Instant::now(),
            held: HashSet::new(),
            unframed: None,
            text: false,
            paste: false,
            pasting: false,
        });
        guard.program_exited &= program_exited;
        if pasting {
            guard.paste(true);
        }
        guard.last = Instant::now();
    }
    fn expire_focus_guard(&mut self) {
        if self.focus_guard.as_ref().is_some_and(FocusGuard::expired) {
            self.focus_guard = None;
            self.dirty = true;
        }
    }
    fn discard_after_move(&mut self, key: &input::Key) -> bool {
        let Some(guard) = &mut self.focus_guard else {
            return false;
        };
        let shortcut = key.ui(true);
        if key.kind == KeyEventKind::Press
            && shortcut.modifiers.is_empty()
            && (shortcut.code == K::Esc || shortcut.code == K::Enter && guard.standalone())
        {
            self.focus_guard = None;
        } else {
            guard.last = Instant::now();
            guard.text = true;
            if self.enhanced_keyboard && key.enhanced && guard.held.len() < 256 {
                guard.held.insert(key.number);
            } else {
                guard.unframed = Some(guard.last);
            }
        }
        true
    }
    fn select(&mut self, server: usize, id: Option<Id>) {
        self.route.discard_line = false;
        self.focus_guard = None;
        self.leave_destination();
        self.set_selection(server, id, true)
    }
    fn restore_layer(&mut self) {
        let Some(old) = self.focus.clone().filter(|id| id.restore) else {
            return;
        };
        if self.servers[self.active].restore.is_some() {
            self.notice("Restore already in progress");
            return;
        }
        if !self.supports(Cap::FOCUS) {
            self.refused(Cap::FOCUS);
            return;
        }
        let Some(token) = self.reserve_destination() else {
            return;
        };
        self.servers[self.active].restore = Some(Restore {
            old: old.clone(),
            token,
            new: None,
        });
        self.outbox.push((self.active, Request::Focus(old)));
        self.message = None;
    }
    fn claim_focus(&mut self, id: Id) {
        if !id.restore && self.supports(Cap::FOCUS) {
            if self.attached.contains_key(&id) && !self.hidden.contains(&id) {
                self.pending_focus = None;
                self.request(Cap::FOCUS, Request::Focus(id));
            } else {
                self.pending_focus = Some(id)
            }
        }
    }
    fn set_selection(&mut self, server: usize, id: Option<Id>, explicit: bool) {
        self.exited_focus = None;
        self.cancel_drag("selection changed");
        self.reveal_selection = true;
        self.initial_selection &= !explicit && id.is_none();
        self.position.user_position |= explicit;
        if self.focus == id && self.active == server {
            // Re-selecting a pane explicitly also claims its size, even
            // when it was opened automatically at startup.
            if explicit && let Some(id) = id {
                self.claim_focus(id);
            }
            return;
        }
        if self.focus.is_some() {
            self.release_held();
            self.focus_event(false);
        }
        if explicit && !matches!(self.overlay, Overlay::Cancelled(_)) {
            self.overlay = Overlay::None;
        }
        self.active = server;
        if self.focus.as_ref().is_some_and(|old| old.restore)
            || id.as_ref().is_some_and(|next| next.restore)
        {
            self.message = None;
        }
        self.focus = id.clone();
        self.pending_focus = None;
        if !matches!(self.overlay, Overlay::Copy(_)) {
            self.frozen = None;
        }
        if let Some(id) = id {
            let recent = &mut self.position.recent;
            recent.retain(|old| *old != id);
            recent.insert(0, id.clone());
            for s in &mut self.servers[server].sessions {
                if let Some(t) = s
                    .tabs
                    .iter_mut()
                    .find(|t| t.root.panes().iter().any(|p| p.id == id))
                {
                    self.tab_history.insert(t.id.clone(), id.clone());
                    t.focused = Some(id.clone())
                }
            }
            if explicit {
                self.claim_focus(id);
            }
            if let Some(screen) = self.focused_mut() {
                screen.bell = false
            }
        }
        self.focus_event(true);
    }
    fn input_blocked(&self, id: &Id) -> bool {
        self.route.stale.contains_key(id)
            || self.route.repair.contains(id)
            || self.route.uncertain.contains(id)
            || self.route.blocked.contains(id)
    }
    pub fn event(&mut self, i: usize, event: Event) {
        // A switcher belongs to the user, not to either connection. Keep
        // the selected ID and query stable across other servers' updates.
        if matches!(event, Event::Tree(_) | Event::Connection(_))
            && let Overlay::Switch(query, index) = &self.overlay
        {
            let old = self.matches(query).get(*index).cloned();
            self.apply_event(i, event);
            if let Overlay::Switch(query, index) = &self.overlay {
                let items = self.matches(query);
                let had_selection = old.is_some();
                let new = old.and_then(|old| {
                    items
                        .iter()
                        .position(|item| item.points_to(old.server, old.target.as_ref()))
                });
                let next = new.unwrap_or_else(|| (*index).min(items.len().saturating_sub(1)));
                self.switch_lost |= had_selection && new.is_none();
                if let Overlay::Switch(_, selected) = &mut self.overlay {
                    *selected = next;
                }
            }
        } else {
            self.apply_event(i, event);
        }
        self.choose_initial(false);
        self.startup_ready(i);
        self.resolve_input(i);
    }
    fn apply_event(&mut self, i: usize, event: Event) {
        self.dirty = true;
        match event {
            Event::Connection(state) => {
                if !matches!(state, Connection::Connected) {
                    let name = &self.servers[i].host.id;
                    self.closing.retain(|id| &id.backend != name);
                    self.opening.retain(|id, _| &id.backend != name);
                    self.ready.retain(|id| &id.backend != name);
                    self.failed.retain(|id, _| &id.backend != name);
                    self.attached.retain(|id, _| &id.backend != name);
                    self.hidden.retain(|id| &id.backend != name);
                    self.screens
                        .retain(|id, _| id.exited || &id.backend != name);
                    if self.active == i {
                        if let Some(id) = self.focus.clone() {
                            self.interrupt_held(&id);
                        }
                        self.captures.clear();
                        self.cancel_selection();
                        self.pending_focus = None;
                        self.exited_focus = None;
                        self.cancel_drag("connection lost");
                        self.forwarded.clear();
                    }
                    self.servers[i].restore = None;
                    self.disconnected(i);
                    self.servers[i].problem = None;
                    self.servers[i].divider_spans.clear();
                    self.servers[i].limits.clear();
                    self.servers[i].loaded = false;
                    self.servers[i].turns.clear();
                    self.servers[i].version = None;
                    self.servers[i].next_version = None;
                    self.servers[i].desktop.clear();
                    self.servers[i].next_desktop.clear();
                    self.servers[i].closing_sessions.clear();
                    self.servers[i].next_closing_sessions.clear();
                    self.servers[i].next_exits.clear();
                    if self.active == i
                        && !matches!(
                            self.overlay,
                            Overlay::Switch(..) | Overlay::Update | Overlay::Settings
                        )
                    {
                        self.cancel_overlay("Backend disconnected");
                    }
                }
                self.servers[i].connection = state;
            }
            Event::TreeProblem(text) => {
                self.servers[i].problem = text.map(|s| clean(&s));
                if self.active == i
                    && self.servers[i].problem.is_some()
                    && matches!(
                        self.overlay,
                        Overlay::Confirm(_) | Overlay::Rename(..) | Overlay::PendingRename(..)
                    )
                {
                    self.cancel_overlay("Layout unavailable");
                    self.unavailable("Cannot change the layout");
                }
            }
            Event::Preferred(id) => {
                if self.initial_selection {
                    self.servers[i].preferred = id;
                }
            }
            Event::DeliveryProgress => {}
            Event::InputBlocked(id, blocked) => {
                if self.servers[i].locate(&id).is_some() {
                    if blocked {
                        self.route.blocked.insert(id);
                    } else {
                        self.route.blocked.remove(&id);
                    }
                }
            }
            Event::InputRejected(id, reason) => {
                if id.backend == self.servers[i].host.id {
                    self.notice(&format!("Input not sent · {reason}"));
                }
            }
            Event::Restoring(old, new) => {
                if let Some(restore) = &mut self.servers[i].restore
                    && restore.old == old
                    && new.backend == old.backend
                    && !new.restore
                {
                    restore.new = Some(new);
                }
            }
            Event::Error(text) => {
                if let Some(restore) = self.servers[i].restore.take() {
                    self.created(i, restore.token, Err(text.clone()));
                    self.notice(&format!("Restore failed · input not sent · {text}"));
                    return;
                }
                self.notice(&text);
            }
            Event::Closed(token, result) => self.close_reply(i, token, result),
            Event::Created(token, result) => self.created(i, token, result),
            Event::Stale(id, reason) => self.stale(i, id, reason),
            Event::PasteBoundary(id, open) => {
                if self.servers[i].locate(&id).is_some() {
                    self.route.boundary(id, open)
                }
            }
            Event::Limits(limits) => {
                self.servers[i].limits = limits;
                if self.active == i
                    && self
                        .drag
                        .as_ref()
                        .is_some_and(|d| !self.servers[i].allows(&d.id, Cap::DIVIDER))
                {
                    self.cancel_drag("fixed divider");
                }
                if i == self.active
                    && let Overlay::Confirm(prompt) = &self.overlay
                {
                    let cap = match prompt.target {
                        Target::Session(_) => Cap::CLOSE_SESSION,
                        Target::Tab(_) => Cap::CLOSE_TAB,
                        Target::Pane(_) => Cap::CLOSE_PANE,
                    };
                    if !self.supports(cap) {
                        self.cancel_overlay("Close no longer available");
                    }
                }
            }
            Event::Attached(id, status) => {
                if id.backend != self.servers[i].host.id {
                    return;
                }
                let Some(count) = self.opening.get_mut(&id) else {
                    return;
                };
                *count -= 1;
                if *count != 0 {
                    return;
                }
                self.opening.remove(&id);
                if !self.attached.contains_key(&id) || self.hidden.contains(&id) {
                    return;
                }
                match status {
                    Ok(()) => {
                        self.ready.insert(id);
                    }
                    Err(reason) => {
                        let reason = format!("Attach failed · {}", clean(&reason));
                        if matches!(&self.overlay,Overlay::Waiting(_,Destination::Pane(p))|Overlay::PendingRename(_,Destination::Pane(p),_) if p==&id)
                        {
                            self.cancel_overlay("Attach failed");
                        }
                        self.failed.insert(id, reason.clone());
                        self.notice(&reason);
                    }
                }
            }
            Event::Size(id, size) => {
                if id.backend == self.servers[i].host.id
                    && !id.exited
                    && self.attached.contains_key(&id)
                    && let Some(screen) = self.screens.get_mut(&id)
                {
                    screen.resize(size);
                    if self.focus.as_ref() == Some(&id)
                        && let Overlay::Copy(view) = &mut self.overlay
                        && let Some(copy) = &mut self.frozen
                    {
                        self.presented = false;
                        if !copy.resize_copy(size, view) {
                            view.row = view.row.min(copy.size.rows - 1);
                            view.column = view.column.min(copy.size.cols - 1);
                            view.anchor = None;
                            view.columns = None;
                            view.offscreen = 0;
                        }
                        self.search.refresh(copy);
                    }
                }
            }
            Event::Terminal(id, out) => {
                if id.backend != self.servers[i].host.id {
                    return;
                }
                if self.attached.contains_key(&id)
                    && let Some(screen) = self.screens.get_mut(&id)
                {
                    screen.quirks = self.servers[i].terminal_quirks;
                    let reply = screen.apply(out);
                    if !reply.is_empty()
                        && !self.route.stale.contains_key(&id)
                        && !self.route.repair.contains(&id)
                        && !self.route.uncertain.contains(&id)
                        && self.servers[i].allows(&id, Cap::INPUT)
                    {
                        self.outbox.push((i, Request::AutomaticInput(id, reply)))
                    }
                }
            }
            Event::ClosingSessions(map) => self.servers[i].next_closing_sessions = map,
            Event::DesktopContent(counts) => self.servers[i].next_desktop = counts,
            Event::TreeVersion(v) => self.servers[i].next_version = Some(v),
            Event::AgentTurns(turns) => self.servers[i].turns = turns,
            Event::ProgramExited(id) => {
                self.servers[i].next_exits.insert(id);
            }
            Event::Tree(mut sessions) => {
                let departed = (self.active == i).then(|| self.focus.clone()).flatten();
                let exits = std::mem::take(&mut self.servers[i].next_exits);
                let pasting = self.route.paste.is_some();
                let program_exited = departed
                    .as_ref()
                    .is_some_and(|id| exits.contains(id) || self.exited_focus.as_ref() == Some(id));
                let restored = self.servers[i].restore.take_if(|r| r.new.is_some());
                let follow_restore = restored.as_ref().is_some_and(|r| {
                    departed.as_ref() == Some(&r.old) && self.route.follow == Some(r.token)
                });
                // A pending destination already owns subsequent input.
                // Losing the old pane must not split that queued run.
                let requested = self.route.follow.is_some()
                    || self.closing_target(i, departed.as_ref())
                    || departed
                        .as_ref()
                        .is_some_and(|id| self.closing.contains(id));
                self.servers[i].turns.clear();
                if self.active == i {
                    if let Some(old) = &self.focus
                        && let Some(new) = sessions
                            .iter()
                            .flat_map(|s| &s.tabs)
                            .flat_map(|t| t.root.panes())
                            .map(|p| &p.id)
                            .find(|id| same_address(id, old))
                        && new != old
                    {
                        self.focus = Some(new.clone());
                        self.pending_focus = None;
                        self.forwarded.clear();
                        self.captures.clear();
                        self.cancel_drag("pane replaced");
                        if !new.exited && matches!(self.overlay, Overlay::Copy(..)) {
                            self.cancel_overlay("Selected program was replaced");
                        }
                    }
                    match &self.overlay {
                        Overlay::Waiting(_, Destination::Pane(id))
                        | Overlay::PendingRename(_, Destination::Pane(id), _)
                            if !sessions.iter().any(|s| {
                                s.tabs
                                    .iter()
                                    .any(|t| t.root.panes().iter().any(|p| p.id == *id))
                            }) =>
                        {
                            self.cancel_overlay("Command destination disappeared")
                        }
                        Overlay::Confirm(p)
                            if !p.valid(&sessions, &self.servers[i].next_closing_sessions) =>
                        {
                            self.cancel_overlay("Close target changed or disappeared")
                        }
                        Overlay::Rename(target, _, original)
                            if replaced(target, original, &sessions) =>
                        {
                            self.cancel_overlay("Rename target disappeared")
                        }
                        Overlay::Help(_) | Overlay::Copy(..)
                            if self.focus.as_ref().is_some_and(|id| {
                                !sessions.iter().any(|s| {
                                    &s.id == id
                                        || s.tabs
                                            .iter()
                                            .any(|t| t.root.panes().iter().any(|p| &p.id == id))
                                })
                            }) =>
                        {
                            self.cancel_overlay("Selected pane disappeared")
                        }
                        _ => {}
                    }
                }
                if i == self.active
                    && let Some(d) = &self.drag
                    && let Some(focus) = &self.focus
                {
                    let valid = sessions
                        .iter()
                        .flat_map(|s| &s.tabs)
                        .find(|t| t.root.panes().iter().any(|p| &p.id == focus))
                        .is_some_and(|t| {
                            let layout = Tiles::new(&t.root, self.body, focus, false);
                            layout.panes.iter().map(|(id, _)| id).eq(self
                                .tiles
                                .panes
                                .iter()
                                .map(|(id, _)| id))
                                && layout
                                    .dividers
                                    .iter()
                                    .any(|n| n.id == d.id && n.area == d.area && n.axis == d.axis)
                        });
                    if !valid {
                        self.cancel_drag("layout changed");
                    }
                }
                let server = &mut self.servers[i];
                let previous = std::mem::take(&mut server.sessions);
                let prev: HashSet<_> = previous
                    .iter()
                    .flat_map(|s| &s.tabs)
                    .flat_map(|t| t.root.panes())
                    .map(|p| p.id.clone())
                    .collect();
                let was_loaded = server.loaded;
                // Metadata refreshes can include a peer's older focus. Keep
                // the destination selected by this client's key sequence.
                self.tab_history.retain(|id, pane| {
                    if id.backend != server.host.id {
                        return true;
                    }
                    let Some(t) = sessions
                        .iter_mut()
                        .flat_map(|s| &mut s.tabs)
                        .find(|t| &t.id == id)
                    else {
                        return false;
                    };
                    if t.root.panes().iter().any(|p| p.id == *pane) {
                        t.focused = Some(pane.clone());
                        true
                    } else {
                        false
                    }
                });
                self.zoomed.retain(|id| {
                    id.backend != server.host.id
                        || sessions
                            .iter()
                            .flat_map(|s| &s.tabs)
                            .any(|t| &t.id == id && matches!(t.root, Layout::Split { .. }))
                });
                let mut counts = HashMap::new();
                for s in &sessions {
                    *counts.entry(clean(&s.title)).or_insert(0) += 1;
                }
                server.duplicate_sessions = sessions
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| counts[&clean(&s.title)] > 1)
                    .map(|(n, s)| (s.id.clone(), n + 1))
                    .collect();
                server.sessions = sessions;
                server.loaded = true;
                server.version = server.next_version.take();
                server.desktop = std::mem::take(&mut server.next_desktop);
                server.closing_sessions = std::mem::take(&mut server.next_closing_sessions);
                let panes: Vec<_> = server.panes().map(|p| p.id.clone()).collect();
                if panes.iter().any(|id| id.backend != server.host.id) {
                    server.sessions.clear();
                    self.notice("Invalid pane namespace");
                    return;
                }
                for id in prev.iter().filter(|id| !panes.contains(id)) {
                    self.closing.remove(id);
                    self.ready.remove(id);
                    self.failed.remove(id);
                    if let Some(screen) = self.screens.remove(id)
                        && let Some(ended) =
                            panes.iter().find(|new| new.exited && same_address(id, new))
                    {
                        self.screens.insert(ended.clone(), screen);
                    }
                    if self.route.removed(id) {
                        self.delivery_failed |= self.sending;
                        self.message = Some((
                            "Destination disappeared · queued input not sent".into(),
                            Instant::now() + Duration::from_secs(4),
                        ));
                    }
                    self.hidden.retain(|p| p != id);
                    if self.attached.remove(id).is_some() {
                        self.outbox.push((i, Request::Detach(id.clone())))
                    }
                }
                if self.local_demo
                    && was_loaded
                    && !prev.is_empty()
                    && panes.is_empty()
                    && matches!(self.overlay, Overlay::None)
                {
                    self.quit = true;
                }
                let lost = i == self.active
                    && self.focus.as_ref().is_none_or(|id| {
                        !panes.contains(id)
                            && !server
                                .sessions
                                .iter()
                                .any(|s| s.tabs.is_empty() && s.id == *id)
                    });
                self.position.recent.retain(|id| {
                    id.backend != server.host.id
                        || panes.contains(id)
                        || server
                            .sessions
                            .iter()
                            .any(|s| s.tabs.is_empty() && s.id == *id)
                });
                if lost && !self.initial_selection && !follow_restore {
                    // Prefer the last visit inside the surviving parent.
                    let local =
                        server.fallback(&previous, self.focus.as_ref(), &self.position.recent);
                    let last_session = server.sessions.is_empty() && !previous.is_empty();
                    let fallback = if last_session {
                        self.position.recent.iter().find_map(|id| {
                            let server = self.servers.iter().position(|s| {
                                s.loaded
                                    && s.host.id == id.backend
                                    && matches!(s.connection, Connection::Connected)
                                    && s.locate(id).is_some()
                            })?;
                            Some((server, Some(id.clone())))
                        })
                    } else {
                        None
                    };
                    let (index, target) = fallback.unwrap_or((i, local));
                    self.set_selection(index, target, false);
                }
                self.close_tree(i, &previous, departed.as_ref());
                if let Some(restore) = restored {
                    let new = restore.new.unwrap();
                    if !follow_restore && self.route.follow == Some(restore.token) {
                        self.leave_destination();
                    }
                    self.created(i, restore.token, Ok(new));
                }
                if !requested && departed.is_some() && self.focus != departed {
                    if let Some(id) = self.focus.as_ref().filter(|id| id.exited) {
                        self.exited_focus = departed
                            .as_ref()
                            .filter(|old| exits.contains(old) && same_address(old, id))
                            .map(|_| id.clone());
                        self.pending = false;
                        self.legacy_guard = None;
                    } else {
                        self.exited_focus = None;
                        // A new program at the same address is a replacement,
                        // even if the previous program exited normally.
                        let replaced = departed
                            .as_ref()
                            .zip(self.focus.as_ref())
                            .is_some_and(|(old, new)| same_address(old, new));
                        self.guard_focus(program_exited && !replaced, pasting);
                    }
                }
            }
        }
    }
    pub fn begin_detach(&mut self) {
        self.quit = false;
        self.sending = true;
        self.overlay = Overlay::None;
        self.pending = false;
        self.drag = None;
        if let Some(dest) = self.route.paste.take() {
            self.paste_aborted = self
                .servers
                .get(self.active)
                .is_some_and(|server| server.native_paste);
            self.route_input(dest, Stroke::Abort);
        }
        self.release_held();
    }
    pub fn detach_all(&mut self) {
        self.release_held();
        for (id, _) in self.attached.drain() {
            if let Some(i) = self.servers.iter().position(|s| s.host.id == id.backend) {
                self.outbox.push((i, Request::Detach(id)));
            }
        }
    }
    fn flush_legacy(&mut self) {
        if let Some(guard) = self.legacy_guard.take()
            && guard.repeats == 1
        {
            if self.focus == guard.target {
                self.outer(input::Outer::Key(guard.key));
            } else {
                self.notice("Destination changed · pending key not sent");
            }
        }
    }
    pub fn tick(&mut self) {
        self.expire_focus_guard();
        self.position_tick();
        if self.numbered.is_some_and(|until| Instant::now() >= until) {
            self.numbered = None;
            self.dirty = true;
        }
        if self.legacy_guard.as_ref().is_some_and(|g| {
            g.at.elapsed()
                >= if g.repeats == 0 {
                    Duration::from_secs(1)
                } else {
                    REPEAT_GAP
                }
        }) {
            self.flush_legacy();
        }
        if self
            .message
            .as_ref()
            .is_some_and(|(_, t)| Instant::now() >= *t)
        {
            self.message = None;
            self.dirty = true
        }
        for (id, screen) in &mut self.screens {
            let timeout = screen.timeout();
            if let Some(bytes) = timeout {
                self.dirty = true;
                if !bytes.is_empty()
                    && !self.route.repair.contains(id)
                    && !self.route.uncertain.contains(id)
                    && !self.route.stale.contains_key(id)
                    && let Some(i) = self.servers.iter().position(|s| s.allows(id, Cap::INPUT))
                {
                    self.outbox
                        .push((i, Request::AutomaticInput(id.clone(), bytes)))
                }
            }
        }
        self.scroll_drag();
    }
    fn zoomed(&self) -> bool {
        self.current()
            .is_some_and(|(_, t)| self.zoomed.contains(&t.id))
    }
    fn navigation(key: K) -> bool {
        matches!(
            key,
            K::Char('n' | 'p' | 'o' | 'O' | 'h' | 'j' | 'k' | 'l' | '0'..='9' | 'z')
                | K::Tab
                | K::BackTab
                | K::Left
                | K::Right
                | K::Up
                | K::Down
        )
    }
    // Use the authoritative layout, including a split or tab created since
    // the previous draw. Never use the last frame's (possibly zoomed) tiles.
    fn navigate(&mut self, server: usize, id: &Id, key: K) -> Option<Id> {
        let (session, tab) = self.servers[server].locate(id)?;
        let cycle = |items: Vec<Id>, back: bool| {
            if items.len() < 2 {
                return None;
            }
            let pos = items.iter().position(|p| p == id)?;
            let step = if back { items.len() - 1 } else { 1 };
            Some(items[(pos + step) % items.len()].clone())
        };
        match key {
            K::Char('z') => {
                if matches!(tab.root, Layout::Leaf(_)) {
                    return None;
                }
                self.position.user_position = true;
                if !self.zoomed.remove(&tab.id) {
                    self.zoomed.insert(tab.id.clone());
                }
                None // A local zoom toggle never claims focus.
            }
            K::Char('n' | 'p') => {
                let tabs = session
                    .tabs
                    .iter()
                    .filter_map(|t| {
                        if t.id == tab.id {
                            Some(id.clone())
                        } else {
                            tab_focus(t)
                        }
                    })
                    .collect();
                cycle(tabs, key == K::Char('p'))
            }
            K::Char(c @ '0'..='9') => {
                let Some(target) = (c as usize - '0' as usize)
                    .checked_sub(1)
                    .and_then(|n| session.tabs.get(n))
                else {
                    self.notice(&format!("No tab {c} in this session"));
                    return None;
                };
                if tab.id == target.id {
                    Some(id.clone())
                } else {
                    tab_focus(target)
                }
            }
            _ => {
                let next = if matches!(key, K::Char('o' | 'O') | K::Tab | K::BackTab) {
                    cycle(
                        tab.root.panes().iter().map(|p| p.id.clone()).collect(),
                        matches!(key, K::Char('O') | K::BackTab),
                    )
                } else {
                    Self::direction(&Tiles::new(&tab.root, self.body, id, false), id, key)
                }?;
                self.zoomed.remove(&tab.id);
                Some(next)
            }
        }
    }
    fn cancel_overlay(&mut self, reason: &'static str) {
        if !matches!(self.overlay, Overlay::None | Overlay::Cancelled(_)) {
            self.release_pointer();
            self.forwarded.clear();
            self.pending = false;
            self.cancel_drag(reason);
            self.overlay_keys.clear();
            self.presented = false;
            self.popup_offset = 0;
            self.frozen = None;
            self.selection_drag = None;
            self.overlay = Overlay::Cancelled(reason);
        }
    }
    fn target_label(&self, target: &Target) -> String {
        let server = &self.servers[self.active];
        let host = view::middle(&server.host.title, 14);
        for s in &server.sessions {
            if matches!(target,Target::Session(id) if *id==s.id) {
                return match server.duplicate_sessions.get(&s.id) {
                    Some(n) => format!("session {n} · {}", host),
                    None => format!("{} / session", host),
                };
            }
            for (ti, t) in s.tabs.iter().enumerate() {
                let tag = format!("tab {}", ti + 1);
                if matches!(target,Target::Tab(id) if *id==t.id) {
                    return format!(
                        "{tag} · {} / {}",
                        host,
                        view::middle(&server.session_label(s), 16)
                    );
                }
                if let Target::Pane(id) = target
                    && let Some(pi) = t.root.panes().iter().position(|p| p.id == *id)
                {
                    return format!(
                        "{tag} · pane {} · {} / {}",
                        pi + 1,
                        host,
                        view::middle(&server.session_label(s), 16)
                    );
                }
            }
        }
        "destination".into()
    }
    fn confirm(&mut self, target: Target) {
        let server = &self.servers[self.active];
        if let Some(expected) = target.terminals(&server.sessions) {
            let name = target_name(&target, &server.sessions).unwrap_or_default();
            let label = self.target_label(&target);
            let desktop = Confirmation::desktop_count(&target, server);
            self.overlay = Overlay::Confirm(Confirmation {
                closing_session: Confirmation::closing_session(&target, &server.closing_sessions)
                    .cloned(),
                desktop,
                target,
                label,
                name: name.to_owned(),
                expected,
                version: server.version,
            });
        }
    }
    fn rename(&mut self, target: Target, cap: Cap) {
        if self.supports(cap) {
            let name =
                target_name(&target, &self.servers[self.active].sessions).unwrap_or_default();
            let limits = self.servers[self.active].rename_limits;
            let limit = match target {
                Target::Session(_) => limits.session,
                Target::Tab(_) => limits.tab,
                Target::Pane(_) => limits.pane,
            };
            if let Some(original) = target.terminals(&self.servers[self.active].sessions) {
                self.overlay = Overlay::Rename(target, Editor::select(name, limit), original);
            }
        } else {
            self.refused(cap)
        }
    }
    fn resize_divider(&mut self, key: K) {
        let Some((_, rect)) = self
            .tiles
            .panes
            .iter()
            .find(|(id, _)| Some(id) == self.focus.as_ref())
        else {
            return;
        };
        let columns = matches!(key, K::Left | K::Right);
        let forward = matches!(key, K::Right | K::Down);
        let mut adjacent = self
            .tiles
            .dividers
            .iter()
            .rev()
            .filter(|d| {
                if columns {
                    d.axis == Axis::Columns
                        && d.area.y <= rect.y
                        && d.area.bottom() >= rect.bottom()
                        && (d.hit.x + 1 == rect.x || d.hit.x + 1 == rect.right())
                } else {
                    d.axis == Axis::Rows
                        && d.area.x <= rect.x
                        && d.area.right() >= rect.right()
                        && (d.hit.y + 1 == rect.y || d.hit.y + 1 == rect.bottom())
                }
            })
            .peekable();
        let any = adjacent.peek().is_some();
        let Some(d) = adjacent
            .filter(|d| self.servers[self.active].allows(&d.id, Cap::DIVIDER))
            .min_by_key(|d| {
                (if columns {
                    d.hit.x + 1 == rect.right()
                } else {
                    d.hit.y + 1 == rect.bottom()
                }) != forward
            })
        else {
            if any {
                self.refused(Cap::DIVIDER)
            } else {
                self.notice("No divider in this direction")
            }
            return;
        };
        // The two hit cells straddle the cut. Round the ratio up because
        // Tiles rounds down when mapping it back into columns or rows.
        let (cut, length) = if columns {
            (d.hit.x - d.area.x + 1, d.area.width)
        } else {
            (d.hit.y - d.area.y + 1, d.area.height)
        };
        let next = if forward { cut + 1 } else { cut - 1 };
        let ratio = (u32::from(next) * 1000)
            .div_ceil(u32::from(length))
            .clamp(50, 950) as u16;
        self.request(Cap::DIVIDER, Request::Divider(d.id.clone(), ratio));
    }
    fn command(&mut self, key: KeyEvent) {
        self.run_command(key);
        if matches!(key.code, K::Char('x' | 'X' | '&' | 'T'))
            && matches!(self.overlay, Overlay::None)
            && !key.modifiers.contains(Mod::CONTROL)
        {
            let reason = self
                .message
                .take()
                .map(|(text, _)| text)
                .unwrap_or_else(|| "No close target".into());
            self.overlay = Overlay::Refused(reason);
        }
    }
    fn run_command(&mut self, mut key: KeyEvent) {
        if key.code == K::Tab && key.modifiers.contains(Mod::SHIFT) {
            key.code = K::BackTab;
        }
        key.code = match key.code {
            K::Char('S') => K::Char('$'),
            K::Char('T') => K::Char('&'),
            K::Char('t') => K::Char(','),
            K::Char('i') => K::Char('['),
            K::Char('v') => K::Char('%'),
            other => other,
        };
        self.cancel_drag("keyboard command");
        self.presented = false;
        self.popup_offset = 0;
        self.overlay_keys.clear();
        self.pending = false;
        if key.modifiers.contains(Mod::CONTROL) {
            match key.code {
                K::Left | K::Right | K::Up | K::Down => return self.resize_divider(key.code),
                K::Char('c' | 'C') => return,
                _ => {}
            }
        }
        if matches!(
            key.code,
            K::Char(
                '?' | 'U'
                    | 'm'
                    | 'w'
                    | 's'
                    | 'f'
                    | ','
                    | '$'
                    | 'r'
                    | 'x'
                    | 'X'
                    | '&'
                    | '['
                    | 'c'
                    | 'C'
                    | '%'
                    | '"'
                    | '|'
                    | '-'
            ) | K::F(1)
                | K::PageUp
        ) {
            self.release_held();
        }
        if Self::navigation(key.code) && self.route.follow.is_some() {
            self.release_held();
        }
        if matches!(key.code, K::Char('x' | 'X' | '&' | 'r' | ',' | '$'))
            && self
                .servers
                .get(self.active)
                .is_some_and(|s| s.problem.is_some())
        {
            self.unavailable("Cannot change the layout");
            return;
        }
        if self.focus.as_ref().is_some_and(|id| id.restore) {
            if Self::navigation(key.code) {
                self.leave_destination();
            } else if matches!(
                key.code,
                K::Char(
                    'x' | 'X' | '&' | 'r' | ',' | '$' | '%' | '"' | '|' | '-' | 'c' | 'C' | '['
                ) | K::PageUp
            ) {
                self.notice("Minimised · Enter to restore");
                return;
            }
        }
        if self.pending_command(key.code) {
            return;
        }
        if key.code == K::Char('R') {
            self.leave_destination();
        }
        let focus = self.focus.clone().filter(|_| self.current().is_some());
        match key.code {
            K::Char('d') => self.quit = true,
            K::Char('q') => {
                self.numbered = Some(Instant::now() + Duration::from_secs(2));
                self.release_held();
            }
            K::Char(']' | '!') if self.uncertain_paste() => {
                self.resolve_paste(key.code == K::Char(']'))
            }
            K::Char('m') if self.settings.is_some() => self.open_settings(),
            K::Char('U') if self.updates.is_some() => self.overlay = Overlay::Update,
            K::Char('?') | K::F(1) => self.overlay = Overlay::Help(0),
            K::Char('w' | 's' | 'f') => {
                let index = self
                    .matches("")
                    .iter()
                    .position(|item| item.points_to(self.active, self.focus.as_ref()))
                    .unwrap_or_default();
                self.switch_lost = false;
                self.overlay = Overlay::Switch(Editor::default(), index);
            }
            K::Char('b') => self.toggle_sidebar(),
            k if Self::navigation(k) => {
                self.route.discard_line = false;
                self.focus_guard = None;
                if let Some(id) = focus
                    && let Some(target) = self.navigate(self.active, &id, k)
                {
                    self.select(self.active, Some(target))
                }
            }
            K::Char('R') => self.request(Cap::RECONNECT, Request::Reconnect),
            K::Char('C') => self.create(Cap::CREATE_SESSION, Creation::Session),
            K::Char('c') => {
                if let Some(s) = self.selected_session() {
                    self.create(Cap::CREATE_TAB, Creation::Tab(s.id.clone(), focus))
                } else {
                    self.create(Cap::CREATE_SESSION, Creation::Session)
                }
            }
            K::Char('%' | '"' | '|' | '-') => {
                if let Some(id) = focus {
                    let axis = if matches!(key.code, K::Char('%' | '|')) {
                        Axis::Columns
                    } else {
                        Axis::Rows
                    };
                    self.create(Cap::SPLIT, Creation::Split(id, axis))
                }
            }
            K::Char(',') => {
                if let Some((_, t)) = self.current() {
                    self.rename(Target::Tab(t.id.clone()), Cap::RENAME_TAB)
                }
            }
            K::Char('$') => {
                if let Some(s) = self.selected_session() {
                    self.rename(Target::Session(s.id.clone()), Cap::RENAME_SESSION)
                }
            }
            K::Char('r') => {
                if let Some(id) = focus {
                    self.rename(Target::Pane(id), Cap::RENAME_PANE)
                }
            }
            K::Char('x') if self.supports(Cap::CLOSE_PANE) => {
                if let Some(id) = focus {
                    self.confirm(Target::Pane(id))
                }
            }
            K::Char('&') if self.supports(Cap::CLOSE_TAB) => {
                if let Some((_, t)) = self.current() {
                    self.confirm(Target::Tab(t.id.clone()))
                }
            }
            K::Char('X') if self.supports(Cap::CLOSE_SESSION) => {
                if let Some(s) = self.selected_session() {
                    self.confirm(Target::Session(s.id.clone()))
                }
            }
            K::Char('x' | '&' | 'X') if self.selected_session().is_some() => {
                self.refused(match key.code {
                    K::Char('x') => Cap::CLOSE_PANE,
                    K::Char('&') => Cap::CLOSE_TAB,
                    _ => Cap::CLOSE_SESSION,
                });
            }
            K::Char('[') | K::PageUp => {
                self.search = copy::Search::default();
                self.frozen = self.screen().map(Screen::freeze);
                if let Some(screen) = &mut self.frozen {
                    let row = screen.cursor().map_or(0, |c| c.y.min(screen.size.rows - 1));
                    if key.code == K::PageUp {
                        screen.scroll(i32::from(screen.size.rows))
                    }
                    self.overlay = Overlay::Copy(CopyView {
                        row,
                        column: screen.cursor().map_or(0, |c| c.x.min(screen.size.cols - 1)),
                        ..Default::default()
                    })
                }
            }
            K::Esc => {}
            _ => self.unavailable("Command unavailable · ? for help after prefix"),
        }
    }
    fn direction(tiles: &Tiles, focus: &Id, k: K) -> Option<Id> {
        let (_, here) = tiles.panes.iter().find(|(id, _)| id == focus)?;
        let center = |r: &Rect| (i32::from(r.x + r.width / 2), i32::from(r.y + r.height / 2));
        let (x, y) = center(here);
        let best = tiles
            .panes
            .iter()
            .filter_map(|(id, r)| {
                let (a, b) = center(r);
                let horizontal = here.x < r.right() && r.x < here.right();
                let vertical = here.y < r.bottom() && r.y < here.bottom();
                let edge = match k {
                    K::Left | K::Char('h') if vertical => {
                        (here.x.checked_sub(r.right())?, (y - b).abs())
                    }
                    K::Right | K::Char('l') if vertical => {
                        (r.x.checked_sub(here.right())?, (y - b).abs())
                    }
                    K::Up | K::Char('k') if horizontal => {
                        (here.y.checked_sub(r.bottom())?, (x - a).abs())
                    }
                    K::Down | K::Char('j') if horizontal => {
                        (r.y.checked_sub(here.bottom())?, (x - a).abs())
                    }
                    _ => return None,
                };
                Some((edge, id))
            })
            .min_by_key(|(d, _)| *d);
        best.map(|(_, id)| id.clone())
    }
    fn overlay_key(&mut self, k: K) {
        match std::mem::replace(&mut self.overlay, Overlay::None) {
            Overlay::Help(mut pos) if !matches!(k, K::Esc | K::Enter | K::Char('q' | '?')) => {
                let delta = match k {
                    K::Up | K::Char('k') => -1,
                    K::Down | K::Char('j') => 1,
                    K::PageUp => -5,
                    K::PageDown | K::Char(' ') => 5,
                    K::Home => isize::MIN,
                    K::End => isize::MAX,
                    _ => 0,
                };
                pos = pos.saturating_add_signed(delta);
                self.overlay = Overlay::Help(pos)
            }
            Overlay::Confirm(prompt) if k == K::Char('y') => {
                let server = &self.servers[self.active];
                if !prompt.valid(&server.sessions, &server.closing_sessions) {
                    self.overlay = Overlay::Cancelled("Close target changed or disappeared");
                    return;
                }
                if prompt.desktop
                    != Confirmation::desktop_count(&prompt.target, &self.servers[self.active])
                {
                    self.reject_run("Desktop content changed, review and try again");
                    return;
                }
                let Confirmation {
                    target,
                    expected,
                    version,
                    ..
                } = prompt;
                let cap = match target {
                    Target::Pane(_) => Cap::CLOSE_PANE,
                    Target::Tab(_) => Cap::CLOSE_TAB,
                    Target::Session(_) => Cap::CLOSE_SESSION,
                };
                if !self.supports(cap) {
                    self.reject_run("Close no longer available");
                    return;
                }
                let Some(token) =
                    self.begin_close(&target, prompt.closing_session.as_ref(), &expected)
                else {
                    self.reject_run("Close unavailable");
                    return;
                };
                self.request(
                    cap,
                    Request::Close {
                        token,
                        closing_session: prompt.closing_session,
                        target,
                        expected,
                        version,
                    },
                )
            }
            Overlay::PendingRename(key, dest, name) => match k {
                K::Esc => {}
                K::Enter if !name.changed() => {}
                K::Enter if !name.over_limit() => {
                    self.route_input(dest, Stroke::Rename(key, name.trim().to_owned()));
                }
                _ => {
                    self.overlay = Overlay::PendingRename(key, dest, name);
                }
            },
            Overlay::Waiting(key, dest) if !matches!(k, K::Char('n') | K::Esc) => {
                self.overlay = Overlay::Waiting(key, dest)
            }
            Overlay::Rename(target, text, original) => match k {
                K::Esc => {}
                K::Enter if !text.changed() => {
                    if text
                        .external_change(target_name(&target, &self.servers[self.active].sessions))
                    {
                        self.notice("Name changed elsewhere · kept the newer name");
                    }
                }
                K::Enter if !text.over_limit() => {
                    if target_name(&target, &self.servers[self.active].sessions).is_none() {
                        self.overlay = Overlay::Cancelled("Rename target disappeared");
                        return;
                    }
                    let cap = match target {
                        Target::Session(_) => Cap::RENAME_SESSION,
                        Target::Tab(_) => Cap::RENAME_TAB,
                        Target::Pane(_) => Cap::RENAME_PANE,
                    };
                    let name = text.trim().to_owned();
                    let request = match target {
                        Target::Tab(id) => Request::RenameTab(id, name, original),
                        other => Request::Rename(other, name),
                    };
                    self.request(cap, request)
                }
                _ => self.overlay = Overlay::Rename(target, text, original),
            },
            Overlay::Switch(text, mut index) => {
                if matches!(k, K::Down | K::Up | K::Tab) {
                    self.switch_lost = false;
                }
                let matches = self.matches(&text);
                if !matches!(k, K::Left | K::Right) {
                    self.popup_offset = 0;
                }
                match k {
                    K::Left => self.popup_offset = self.popup_offset.saturating_sub(5),
                    K::Right => self.popup_offset = self.popup_offset.saturating_add(5),
                    K::Esc => return,
                    K::Enter => {
                        if !self.switch_lost
                            && let Some(item) = matches.get(index)
                        {
                            self.select(item.server, item.target.clone());
                            self.restore_layer();
                            return;
                        }
                        // A missing target never transfers ownership back to the pane.
                        self.notice("No selection · edit the search or choose a result");
                    }
                    K::Up => index = index.saturating_sub(1),
                    K::Down | K::Tab => index = (index + 1) % matches.len().max(1),
                    _ => index = 0,
                }
                self.overlay = Overlay::Switch(text, index)
            }
            Overlay::Copy(view) => self.copy_key(k, view),
            _ => {}
        }
    }
    fn matches(&self, query: &str) -> Vec<SwitchItem> {
        let mut items = vec![];
        let query = query.to_lowercase();
        for (i, server) in self.servers.iter().enumerate() {
            let mut add = |target: Option<Id>, name: String, path: &str, location| {
                let name = clean(&name);
                // Search the full path before applying display abbreviations.
                let lower = format!("{name}  {path}").to_lowercase();
                let rank = if query.is_empty()
                    || lower
                        .split(" / ")
                        .any(|part| part.split("  ").next() == Some(&query))
                {
                    0
                } else if lower.split(" / ").any(|part| part.starts_with(&query)) {
                    1
                } else if lower
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|word| word.starts_with(&query))
                {
                    2
                } else if lower.contains(&query) {
                    3
                } else {
                    4
                };
                let mut rest = lower.as_str();
                let mut score = 0;
                for c in query.chars() {
                    let Some(n) = rest.find(c) else { return };
                    score += n;
                    rest = &rest[n + c.len_utf8()..];
                }
                let cwd = server
                    .local_home
                    .as_deref()
                    .and_then(|home| path.strip_prefix(home))
                    .filter(|rest| rest.is_empty() || rest.starts_with('/'))
                    .map_or_else(|| path.to_owned(), |rest| format!("~{rest}"));
                items.push(SwitchItem {
                    score: (rank, score),
                    server: i,
                    target,
                    name,
                    cwd,
                    location,
                });
            };
            if !server.loaded || server.sessions.is_empty() {
                add(None, server.host.title.clone(), "", None);
                continue;
            }
            for (si, s) in server.sessions.iter().enumerate() {
                if s.tabs.is_empty() {
                    add(
                        Some(s.id.clone()),
                        format!(
                            "(empty) {} / {}",
                            server.host.title,
                            server.session_label(s)
                        ),
                        "",
                        None,
                    )
                }
                for (ti, t) in s.tabs.iter().enumerate() {
                    for (pi, p) in t.root.panes().iter().enumerate() {
                        add(
                            Some(p.id.clone()),
                            format!(
                                "{} / {} / tab {} · pane {} / {} / {}",
                                server.host.title,
                                server.session_label(s),
                                ti + 1,
                                pi + 1,
                                t.title,
                                p.title,
                            ),
                            p.cwd.as_deref().unwrap_or_default(),
                            Some((si, ti, pi, p.title.clone())),
                        )
                    }
                }
            }
        }
        items.sort_by_key(|t| t.score);
        items
    }
    fn interrupt_held(&mut self, id: &Id) {
        self.release_keys(id, true);
        if self.captures.iter().any(|c| &c.id == id) {
            self.finish_pointer(None, true);
        }
    }
    fn release_held(&mut self) {
        self.release_pointer();
        if let Some(token) = self.route.follow {
            self.release_queued(&Destination::Pending(token));
        }
        if let Some(id) = self.focus.clone() {
            self.release_keys(&id, false);
        }
    }
    fn release_pointer(&mut self) {
        self.finish_pointer(None, false);
    }
    fn finish_pointer(&mut self, button: Option<MouseButton>, interrupted: bool) {
        while let Some(n) = self
            .captures
            .iter()
            .position(|c| button.is_none_or(|b| c.button == b))
        {
            let capture = self.captures.remove(n);
            let data = capture.report(MouseEvent {
                kind: M::Up(capture.button),
                ..capture.last
            });
            if !data.is_empty() {
                self.release(
                    &capture.id,
                    Request::Pointer(capture.id.clone(), data),
                    interrupted,
                );
            }
        }
    }
    fn cancel_drag(&mut self, reason: &str) {
        if self.drag.take().is_some() {
            self.notice(&format!("Resize cancelled · {reason}"));
        }
    }
    fn mouse(&mut self, event: MouseEvent) {
        if self.selection_drag.is_some() && matches!(event.kind, M::Down(_)) {
            self.cancel_selection();
        }
        if self.selection_drag.is_some()
            && matches!(
                event.kind,
                M::Drag(MouseButton::Left) | M::Up(MouseButton::Left)
            )
        {
            self.move_selection(
                Position::new(event.column, event.row),
                matches!(event.kind, M::Up(_)),
            );
            return;
        }
        if matches!(event.kind, M::Down(_)) {
            self.choose_initial(true);
            self.leave_destination();
            self.initial_selection = false;
        }
        if let M::Drag(button) | M::Up(button) | M::Down(button) = event.kind
            && let Some(capture) = self.captures.iter_mut().find(|c| c.button == button)
        {
            capture.last = event;
            if matches!(event.kind, M::Drag(_)) {
                let data = capture.report(event);
                if !data.is_empty()
                    && self.servers[self.active].allows(&capture.id, Cap::INPUT)
                    && !self.route.blocked.contains(&capture.id)
                {
                    self.outbox
                        .push((self.active, Request::Pointer(capture.id.clone(), data)));
                }
                return;
            }
            self.finish_pointer(Some(button), false);
            if matches!(event.kind, M::Up(_)) {
                return;
            }
        }
        if matches!(self.overlay, Overlay::Help(_) | Overlay::Switch(..)) {
            if matches!(event.kind, M::ScrollUp | M::ScrollDown) {
                self.overlay_key(if event.kind == M::ScrollUp {
                    K::Up
                } else {
                    K::Down
                });
            }
            return;
        }
        if matches!(self.overlay, Overlay::Settings) {
            self.settings_mouse(event);
            return;
        }
        if matches!(event.kind, M::Drag(_) | M::Up(_)) && self.drag.is_none() {
            return; // A consumed press must never leak a stray release.
        }
        if !matches!(self.overlay, Overlay::None | Overlay::Copy(..)) {
            return;
        }
        let (x, y) = (event.column, event.row);
        let pos = Position::new(x, y);
        if self.tree_area.contains(pos) && matches!(event.kind, M::ScrollUp | M::ScrollDown) {
            self.tree_start = if event.kind == M::ScrollUp {
                self.tree_start.saturating_sub(3)
            } else {
                self.tree_start.saturating_add(3)
            };
            return;
        }
        if let Some(d) = &self.drag {
            // Only the captured button can move or finish this drag. A
            // batched hover report or a secondary button is unrelated.
            if matches!(
                event.kind,
                M::Drag(MouseButton::Left) | M::Up(MouseButton::Left)
            ) {
                let ratio = d.ratio(x, y);
                if matches!(event.kind, M::Drag(_))
                    && self.servers[self.active].divider_mode != DividerMode::Live
                {
                    self.drag_preview = Some(ratio);
                    return;
                }
                let request = Request::Divider(d.id.clone(), ratio);
                if matches!(event.kind, M::Up(_)) {
                    self.drag = None;
                }
                self.request(Cap::DIVIDER, request);
                return;
            }
            if !matches!(event.kind, M::Down(MouseButton::Left)) {
                return;
            }
            self.cancel_drag("new press");
        }
        if matches!(event.kind, M::Down(MouseButton::Left)) {
            if self.settings_button.contains(pos) {
                self.command(KeyEvent::new(K::Char('m'), Mod::NONE));
                return;
            }
            if let Some((_, i, id)) = self.links.iter().find(|(r, _, _)| r.contains(pos)) {
                self.select(*i, id.clone());
                return;
            }
            if let Some(d) = self
                .tiles
                .dividers
                .iter()
                .rev()
                .find(|d| d.hit.contains(pos))
            {
                if self.servers[self.active].allows(&d.id, Cap::DIVIDER) {
                    self.drag_preview = None;
                    self.drag = Some(d.clone());
                } else {
                    self.refused(Cap::DIVIDER);
                }
                return;
            }
        }
        let Some((id, r)) = self
            .tiles
            .panes
            .iter()
            .find(|(_, r)| r.contains(pos))
            .cloned()
        else {
            return;
        };
        if matches!(event.kind, M::Down(_))
            && !(matches!(self.overlay, Overlay::Copy(_)) && self.focus.as_ref() == Some(&id))
        {
            self.select(self.active, Some(id.clone()))
        }
        if x == r.x || y == r.y || x + 1 >= r.right() || y + 1 >= r.bottom() {
            return;
        }
        if id.restore {
            if matches!(event.kind, M::Down(MouseButton::Left)) {
                self.restore_layer();
            }
            return;
        }
        let blocked = self.input_blocked(&id);
        if self.route.blocked.contains(&id) && matches!(event.kind, M::Down(_)) {
            self.notice("Input paused · mouse press not sent");
            return;
        }
        let screen =
            if matches!(self.overlay, Overlay::Copy(..)) && self.focus.as_ref() == Some(&id) {
                self.frozen.as_mut()
            } else {
                self.screens.get_mut(&id)
            };
        let Some(s) = screen else { return };
        let mode = s.modes();
        if matches!(event.kind, M::Down(MouseButton::Left))
            && (mode.mouse == Mouse::Off
                || event.modifiers.contains(Mod::SHIFT)
                || matches!(self.overlay, Overlay::Copy(_)))
        {
            self.begin_selection(id, r, pos);
            return;
        }
        let can_report = !blocked
            && self.ready.contains(&id)
            && !self.hidden.contains(&id)
            && self.servers[self.active].allows(&id, Cap::INPUT);
        if can_report
            && mode.mouse != Mouse::Off
            && !event.modifiers.contains(Mod::SHIFT)
            && matches!(self.overlay, Overlay::None)
        {
            let (ox, oy) = view::origin(s, r.width.saturating_sub(2), r.height.saturating_sub(2));
            let data = if let M::Down(button) = event.kind {
                let capture = Capture {
                    id: id.clone(),
                    button,
                    mode,
                    bounds: Rect::new(
                        r.x + 1,
                        r.y + 1,
                        (r.width - 2).min(s.size.cols),
                        (r.height - 2).min(s.size.rows),
                    ),
                    origin: (ox, oy),
                    last: event,
                };
                let data = capture.report(event);
                if !data.is_empty() {
                    self.captures.push(capture);
                }
                data
            } else {
                input::mouse(
                    event,
                    (x - r.x + ox).min(s.size.cols),
                    (y - r.y + oy).min(s.size.rows),
                    mode,
                )
            };
            if !data.is_empty() {
                self.request(Cap::INPUT, Request::Pointer(id, data))
            }
        } else if matches!(event.kind, M::ScrollUp | M::ScrollDown) {
            if can_report
                && mode.alternate
                && mode.alternate_scroll
                && mode.mouse == Mouse::Off
                && !event.modifiers.contains(Mod::SHIFT)
                && matches!(self.overlay, Overlay::None)
            {
                let code = if event.kind == M::ScrollUp {
                    K::Up
                } else {
                    K::Down
                };
                let data = input::key(KeyEvent::new(code, Mod::NONE), mode).repeat(3);
                self.request(Cap::INPUT, Request::Input(id, data));
            } else {
                let old = s.offset() as i32;
                s.scroll(if event.kind == M::ScrollUp { 3 } else { -3 });
                if let Overlay::Copy(view) = &mut self.overlay {
                    // Scrolling the viewport must not move either endpoint
                    // of a marked range, including partial rows after reflow.
                    if self.focus.as_ref() == Some(&id) && view.anchor.is_some() {
                        let target = i32::from(view.row) + view.offscreen - old + s.offset() as i32;
                        view.row = target.clamp(0, i32::from(s.size.rows) - 1) as u16;
                        view.offscreen = target - i32::from(view.row);
                    }
                }
            }
        }
    }
    pub fn needs_frame(&self, event: &input::Outer) -> bool {
        if self.presented {
            return false;
        }
        let input::Outer::Key(k) = event else {
            return false;
        };
        if k.kind != KeyEventKind::Press {
            return false;
        }
        let code = k.ui(true).code;
        match self.overlay {
            Overlay::Confirm(_) => code == K::Char('y'),
            Overlay::Rename(..) | Overlay::Switch(..) => code == K::Enter,
            Overlay::Settings => matches!(code, K::Enter | K::Char(' ' | 'r')),
            Overlay::Update => matches!(code, K::Char('s' | 'l' | 'u' | 'r')),
            Overlay::Copy(..) => matches!(code, K::Enter | K::Char('y')),
            _ => false,
        }
    }
    pub fn outer(&mut self, event: input::Outer) {
        use input::Outer;
        if self.sending {
            if let Outer::Key(k) = event
                && k.kind == KeyEventKind::Press
                && !k.modifier_only()
            {
                let shortcut = k.ui(true);
                self.quit |= self.pending && matches!(shortcut.code, K::Char('d'));
                self.pending = is_prefix(shortcut, self.prefix);
            }
            return;
        }
        if let Outer::Palette(data) = event {
            if self.palette.record(&data).is_some() {
                for screen in self.screens.values_mut() {
                    screen.set_palette(self.palette.clone());
                }
                if let Some(tx) = &self.palette_tx {
                    tx.send_replace(self.palette.clone());
                }
            }
            return;
        }
        if let Some(g) = &mut self.legacy_guard {
            if let Outer::Key(k) = &event
                && k == &g.key
                && g.target == self.focus
                && (g.repeats == 0 || g.at.elapsed() < REPEAT_GAP)
            {
                g.repeats = g.repeats.saturating_add(1);
                g.at = Instant::now();
                return;
            }
            self.flush_legacy();
        }
        self.dirty = true;
        match event {
            Outer::Palette(_) => unreachable!(),
            Outer::GraphicsSupported => self.kitty = true,
            Outer::KittyVersion => self.native_kitty = true,
            Outer::Key(k) => self.handle_key(k),
            Outer::Event(e) => self.input(e),
            Outer::PasteStart => {
                self.choose_initial(true);
                self.route.paste = None;
                self.expire_focus_guard();
                if let Some(guard) = &mut self.focus_guard
                    && matches!(self.overlay, Overlay::None | Overlay::Cancelled(_))
                {
                    guard.paste(true);
                    return;
                }
                if self.focus.as_ref().is_some_and(|id| id.restore)
                    && self.route.follow.is_none()
                    && matches!(self.overlay, Overlay::None)
                {
                    self.notice("Paste not sent · Enter to restore");
                    return;
                }
                if matches!(self.overlay, Overlay::None)
                    && !self.pending
                    && !self.route.discard_line
                    && let Some(dest) = self.destination()
                {
                    self.position.user_position = true;
                    self.route.paste = Some(dest.clone());
                    self.route_input(dest, Stroke::Start);
                }
            }
            Outer::Paste(text) => {
                if let Some(dest) = self.route.paste.clone() {
                    self.route_input(dest, Stroke::Text(text));
                } else if matches!(self.overlay, Overlay::Copy(_))
                    && let Some(field) = &mut self.search.field
                {
                    field.insert(&text);
                } else if matches!(self.overlay, Overlay::Settings) {
                    self.settings_paste(&text);
                } else if let Overlay::Switch(s, _)
                | Overlay::Rename(_, s, _)
                | Overlay::PendingRename(_, _, s) = &mut self.overlay
                {
                    s.insert(&text);
                    if let Overlay::Switch(_, index) = &mut self.overlay {
                        self.switch_lost = false;
                        *index = 0;
                        self.popup_offset = 0;
                    }
                }
            }
            Outer::PasteEnd => {
                if let Some(guard) = &mut self.focus_guard
                    && guard.pasting
                {
                    guard.paste(false);
                }
                if let Some(dest) = self.route.paste.take() {
                    self.route_input(dest, Stroke::End);
                }
            }
        }
    }
    fn edit_overlay(&mut self, key: &input::Key) {
        if matches!(self.overlay, Overlay::Settings) {
            return self.settings_key(key);
        }
        let action = match &mut self.overlay {
            Overlay::Rename(_, field, _) | Overlay::PendingRename(_, _, field) => {
                field.key(key, false)
            }
            Overlay::Switch(field, index) => {
                let before = field.to_string();
                let action = field.key(key, true);
                if before != **field {
                    self.switch_lost = false;
                    *index = 0;
                    self.popup_offset = 0;
                }
                action
            }
            Overlay::Copy(_) => {
                let k = key.ui(true);
                if self.search.field.is_some()
                    && !(k.code == K::Char('c') && k.modifiers == Mod::CONTROL)
                {
                    self.edit_search(key);
                    return;
                }
                Some(match k.code {
                    K::Left if k.modifiers.intersects(Mod::ALT | Mod::CONTROL) => K::Char('b'),
                    K::Right if k.modifiers.intersects(Mod::ALT | Mod::CONTROL) => K::Char('w'),
                    K::Char('c') if k.modifiers == Mod::CONTROL => K::Esc,
                    other => other,
                })
            }
            _ => Some(key.ui(true).code),
        };
        if let Some(code) = action {
            self.overlay_key(code);
        }
    }
    fn handle_key(&mut self, key: input::Key) {
        self.expire_focus_guard();
        if let Some(guard) = &mut self.focus_guard {
            if key.kind == KeyEventKind::Release {
                guard.held.remove(&key.number);
            } else if key.kind == KeyEventKind::Repeat {
                self.discard_after_move(&key);
            }
        }
        // Only a fresh press can transfer ownership. In particular a repeat
        // following an Enter that dismissed an overlay is never a new key.
        if key.kind == KeyEventKind::Release {
            self.overlay_keys.remove(&key.number);
        } else if !key.modifier_only() {
            self.choose_initial(true);
        }
        if key.kind == KeyEventKind::Repeat && self.overlay_keys.contains(&key.number) {
            if matches!(
                self.overlay,
                Overlay::Help(_)
                    | Overlay::Copy(..)
                    | Overlay::Rename(..)
                    | Overlay::Switch(..)
                    | Overlay::Settings
            ) {
                self.edit_overlay(&key);
            }
            return;
        }
        if key.kind != KeyEventKind::Press {
            let owner = if key.kind == KeyEventKind::Release {
                self.forwarded.remove(&key.number)
            } else {
                self.forwarded.get(&key.number).cloned()
            };
            if let Some(dest) = owner
                && (key.kind == KeyEventKind::Release || matches!(self.overlay, Overlay::None))
            {
                self.route_input(dest, Stroke::Key(key))
            }
            return;
        }
        self.cancel_selection();
        self.overlay_keys.remove(&key.number);
        self.forwarded.remove(&key.number);
        let legacy = !self.enhanced_keyboard && !key.enhanced;
        let in_overlay = !matches!(self.overlay, Overlay::None);
        let shortcut = key.ui(true);
        if key.modifier_only() && (self.pending || !matches!(self.overlay, Overlay::None)) {
            return;
        }
        if !key.modifier_only()
            && self
                .numbered
                .take()
                .is_some_and(|until| Instant::now() < until)
        {
            if let K::Char(c @ '0'..='9') = shortcut.code {
                let pane = self.current().and_then(|(_, t)| {
                    t.root
                        .panes()
                        .get((c.to_digit(10)? as usize).checked_sub(1)?)
                        .map(|p| p.id.clone())
                });
                if let Some(id) = pane {
                    self.select(self.active, Some(id));
                } else {
                    self.notice(&format!("No pane {c} in this tab"));
                }
                return;
            }
            if shortcut.code == K::Esc {
                return;
            }
        }
        if matches!(self.overlay, Overlay::Copy(_))
            && self.search.field.is_none()
            && (self.pending || is_prefix(shortcut, self.prefix))
        {
            self.overlay = Overlay::None;
            self.frozen = None;
            self.search = copy::Search::default();
        }
        if !matches!(self.overlay, Overlay::None) {
            if !self.presented
                && match self.overlay {
                    Overlay::Confirm(_) => shortcut.code == K::Char('y'),
                    Overlay::Rename(..) | Overlay::Switch(..) | Overlay::Settings => {
                        shortcut.code == K::Enter
                    }
                    Overlay::Copy(..) => matches!(shortcut.code, K::Enter | K::Char('y')),
                    _ => false,
                }
            {
                return;
            }
            match self.overlay {
                Overlay::Update => self.update_key(shortcut),
                Overlay::Refused(_) => {
                    self.overlay = Overlay::None;
                    if is_prefix(shortcut, self.prefix) {
                        self.pending = true;
                    } else if !matches!(shortcut.code, K::Esc | K::Enter | K::Char('n')) {
                        self.reject_run("Close refused");
                    }
                }
                Overlay::Cancelled(_) => {
                    self.discard_after_move(&key);
                    match shortcut.code {
                        K::Up | K::PageUp => {
                            self.popup_offset = self.popup_offset.saturating_sub(1)
                        }
                        K::Down | K::PageDown => {
                            self.popup_offset = self.popup_offset.saturating_add(1)
                        }
                        _ => {}
                    }
                    if shortcut.modifiers.is_empty() && matches!(shortcut.code, K::Esc | K::Enter) {
                        self.overlay = Overlay::None
                    }
                }
                Overlay::Confirm(_) => {
                    if shortcut.modifiers.is_empty()
                        && matches!(shortcut.code, K::Char('y' | 'n') | K::Esc)
                    {
                        self.overlay_key(shortcut.code)
                    }
                }
                _ => {
                    self.edit_overlay(&key);
                    if !matches!(self.overlay, Overlay::None)
                        && self.overlay_keys.len() < 256
                        && !matches!(shortcut.code, K::Enter | K::Esc)
                    {
                        self.overlay_keys.insert(key.number);
                    }
                }
            }
            if matches!(self.overlay, Overlay::None) {
                self.overlay_keys.clear();
            }
        } else if self.pending && !is_prefix(shortcut, self.prefix) {
            self.command(shortcut)
        } else if !self.pending && is_prefix(shortcut, self.prefix) {
            self.pending = true;
            self.message = None;
            return;
        } else if self.quit_hint
            && self.can_quit_empty()
            && shortcut.code == K::Char('q')
            && shortcut.modifiers.is_empty()
        {
            self.quit = true
        } else {
            self.pending = false;
            if self.discard_after_move(&key) {
                return;
            }
            if self.route.discard_line {
                if matches!(shortcut.code, K::Enter | K::Esc) {
                    self.route.discard_line = false;
                    self.message = None;
                } else if self.message.is_none() {
                    self.notice("Input ignored · retype the command after Return");
                }
                return;
            }
            if self.focus.as_ref().is_some_and(|id| id.restore) && self.route.follow.is_none() {
                if shortcut.code == K::Enter && shortcut.modifiers.is_empty() {
                    self.restore_layer();
                } else if !key.modifier_only() {
                    self.notice("Input not sent · Enter to restore");
                }
                return;
            }
            if let Some(dest) = self.destination() {
                self.position.user_position |= !key.modifier_only();
                if (self.enhanced_keyboard
                    || key.enhanced
                    || self.screen().is_some_and(|s| s.modes().keyboard & 2 != 0))
                    && self.forwarded.len() < 256
                {
                    self.forwarded.insert(key.number, dest.clone());
                }
                self.route_input(dest, Stroke::Key(key));
            } else if shortcut.code == K::Enter {
                self.route.discard_line = false;
            }
            return;
        }
        if legacy && in_overlay && matches!(self.overlay, Overlay::None) {
            self.legacy_guard = Some(LegacyClose {
                key,
                at: Instant::now(),
                repeats: 0,
                target: self.focus.clone(),
            });
        }
    }
    pub fn input(&mut self, event: Input) {
        self.dirty = true;
        match event {
            Input::Key(key) => self.outer(input::Outer::Key(key.into())),
            Input::Mouse(event) => self.mouse(event),
            Input::Paste(text) => {
                self.outer(input::Outer::PasteStart);
                self.outer(input::Outer::Paste(text));
                self.outer(input::Outer::PasteEnd);
            }
            Input::FocusGained => {
                self.foreground = true;
                self.focus_event(true)
            }
            Input::FocusLost => {
                self.cancel_selection();
                self.cancel_drag("window lost focus");
                self.foreground = false;
                self.release_held();
                self.focus_event(false);
            }
            Input::Resize(..) => {
                self.clicks = None;
                self.presented = false;
                self.release_pointer();
                self.reveal_selection = true;
                self.cancel_drag("window resized");
            }
        }
    }
}
fn session_focus(session: &Session) -> Id {
    session
        .tabs
        .first()
        .and_then(tab_focus)
        .unwrap_or_else(|| session.id.clone())
}
fn tab_focus(tab: &Tab) -> Option<Id> {
    tab.focused
        .clone()
        .filter(|id| tab.root.panes().iter().any(|p| &p.id == id))
        .or_else(|| tab.root.panes().first().map(|p| p.id.clone()))
}
fn is_prefix(key: KeyEvent, prefix: char) -> bool {
    key.modifiers == Mod::CONTROL
        && matches!(key.code,K::Char(c) if c.eq_ignore_ascii_case(&prefix))
}
