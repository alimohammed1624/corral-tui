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
    time::{Duration, Instant},
};

pub struct Server {
    host: Host,
    connection: Connection,
    sessions: Vec<Session>,
    loaded: bool,
    version: Option<u64>,
    next_version: Option<u64>,
    desktop: HashMap<Id, usize>,
    next_desktop: HashMap<Id, usize>,
    problem: Option<String>,
    limits: HashMap<Id, Cap>,
}

impl Server {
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
fn replaced(target: &Target, old: &[Session], new: &[Session]) -> bool {
    let Some(now) = target.terminals(new) else {
        return true;
    };
    target.terminals(old).is_some_and(|prior| {
        prior
            .iter()
            .any(|p| now.iter().any(|q| same_address(p, q) && p != q))
    })
}
struct Confirmation {
    target: Target,
    label: String,
    desktop: usize,
    expected: HashSet<Id>,
    version: Option<u64>,
}
impl Confirmation {
    fn valid(&self, tree: &[Session]) -> bool {
        self.target.terminals(tree).as_ref() == Some(&self.expected)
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
// Follow only additions inside the requested parent. Navigation and
// typing revoke this intent even while a server is still handling the RPC.
enum Follow {
    Session,
    Tab(Id),
    Split(Id),
}
enum Overlay {
    None,
    Help(usize),
    Switch(String, usize),
    Rename(Target, String),
    Confirm(Confirmation),
    Cancelled(&'static str),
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
const REPEAT_GAP: Duration = Duration::from_millis(70);
pub struct App {
    pub palette_tx: Option<tokio::sync::watch::Sender<Palette>>,
    opening: HashMap<Id, usize>,
    ready: HashSet<Id>,
    failed: HashMap<Id, String>,
    deferred: Option<(Id, Vec<input::Outer>)>,
    servers: Vec<Server>,
    active: usize,
    focus: Option<Id>,
    pending_focus: Option<Id>,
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
    quit_hint: bool,
    pub dirty: bool,
    pub kitty: bool,
    pub cell: (u16, u16),
    pub local_demo: bool,
    prefix: char,
    pending: bool,
    forwarded: HashSet<u32>,
    pub enhanced_keyboard: bool,
    legacy_guard: Option<LegacyClose>,
    paste: Option<(usize, Id, bool)>,
    sidebar: u16,
    hide_sidebar: bool,
    zoom: bool,
    overlay: Overlay,
    presented: bool,
    popup_offset: usize,
    overlay_keys: HashSet<u32>,
    tiles: Tiles,
    links: Vec<(Rect, usize, Option<Id>)>,
    drag: Option<Divider>,
    capture: Option<Capture>,
    tree_start: usize,
    reveal_selection: bool,
    tree_area: Rect,
    message: Option<(String, Instant)>,
    waiting: Option<(usize, Follow)>,
}

impl App {
    pub fn new(hosts: Vec<Host>, prefix: char, sidebar: u16) -> Self {
        let servers = hosts
            .into_iter()
            .map(|host| Server {
                host,
                connection: Connection::Connecting,
                sessions: vec![],
                loaded: false,
                version: None,
                next_version: None,
                desktop: HashMap::new(),
                next_desktop: HashMap::new(),
                problem: None,
                limits: HashMap::new(),
            })
            .collect();
        Self {
            servers,
            active: 0,
            focus: None,
            pending_focus: None,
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
            quit_hint: false,
            dirty: true,
            kitty: false,
            cell: (8, 16),
            local_demo: false,
            prefix,
            pending: false,
            forwarded: HashSet::new(),
            enhanced_keyboard: false,
            legacy_guard: None,
            opening: HashMap::new(),
            ready: HashSet::new(),
            failed: HashMap::new(),
            deferred: None,
            palette_tx: None,
            paste: None,
            sidebar,
            hide_sidebar: false,
            zoom: false,
            overlay: Overlay::None,
            presented: false,
            popup_offset: 0,
            overlay_keys: HashSet::new(),
            tiles: Tiles::default(),
            links: vec![],
            drag: None,
            capture: None,
            tree_start: 0,
            reveal_selection: true,
            tree_area: Rect::default(),
            message: None,
            waiting: None,
        }
    }
    fn supports(&self, c: Cap) -> bool {
        let Some(s) = self.servers.get(self.active) else {
            return false;
        };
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
        self.message = Some((clean(text), Instant::now() + Duration::from_secs(4)));
        self.dirty = true
    }
    fn request(&mut self, cap: Cap, req: Request) {
        let allowed = match &req {
            Request::Input(id, _)
            | Request::Pointer(id, _)
            | Request::Focus(id)
            | Request::FocusReport(id, _)
            | Request::Split(id, _) => self.servers[self.active].allows(id, cap),
            _ => self.supports(cap),
        };
        if allowed {
            let follow = match &req {
                Request::CreateSession => Some(Follow::Session),
                Request::CreateTab(session) => Some(Follow::Tab(session.clone())),
                Request::Split(id, _) => self.servers[self.active]
                    .locate(id)
                    .map(|(_, tab)| Follow::Split(tab.id.clone())),
                _ => None,
            };
            if let Some(follow) = follow {
                self.waiting = Some((self.active, follow));
            }
            self.outbox.push((self.active, req))
        } else {
            self.unavailable("Unavailable on this backend")
        }
    }
    fn unavailable(&mut self, fallback: &str) {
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
            && !self.hidden.contains(&id)
        {
            self.request(Cap::INPUT, Request::FocusReport(id, on))
        }
    }
    fn select(&mut self, server: usize, id: Option<Id>) {
        self.waiting = None;
        self.set_selection(server, id, true)
    }
    fn set_selection(&mut self, server: usize, id: Option<Id>, explicit: bool) {
        self.reveal_selection = true;
        self.initial_selection &= !explicit && id.is_none();
        if self.focus == id && self.active == server {
            if explicit
                && let Some(id) = id
                && self.supports(Cap::FOCUS)
                && self.attached.contains_key(&id)
                && !self.hidden.contains(&id)
            {
                self.request(Cap::FOCUS, Request::Focus(id));
            }
            return;
        }
        self.release_pointer();
        self.forwarded.clear();
        self.focus_event(false);
        if let Some(s) = self.focused_mut() {
            s.bottom()
        }
        if explicit && !matches!(self.overlay, Overlay::Cancelled(_)) {
            self.overlay = Overlay::None;
        }
        self.active = server;
        self.focus = id.clone();
        self.pending_focus = None;
        if let Some(id) = id {
            for s in &mut self.servers[server].sessions {
                if let Some(t) = s
                    .tabs
                    .iter_mut()
                    .find(|t| t.root.panes().iter().any(|p| p.id == id))
                {
                    t.focused = Some(id.clone())
                }
            }
            if explicit && self.supports(Cap::FOCUS) {
                if self.attached.contains_key(&id) && !self.hidden.contains(&id) {
                    self.request(Cap::FOCUS, Request::Focus(id))
                } else {
                    self.pending_focus = Some(id)
                }
            }
            if let Some(screen) = self.focused_mut() {
                screen.bell = false
            }
        }
        self.focus_event(true);
    }
    // A tty read can include navigation and a whole following command.
    // Stop reading at the next read boundary, and retain this read's tail
    // unencoded until the destination's actual terminal modes are known.
    pub fn waiting_for_input(&self) -> bool {
        self.deferred.is_some()
    }
    fn defer(&mut self, event: input::Outer) -> bool {
        let Some(id) = self.focus.clone() else {
            self.notice("No active pane");
            return true;
        };
        if id.exited {
            self.notice("Program has ended");
            return true;
        }
        if let Some(reason) = self.failed.get(&id).cloned() {
            self.notice(&reason);
            return true;
        }
        if !self.supports(Cap::INPUT) {
            self.unavailable("Input unavailable");
            return true;
        }
        if self.ready.contains(&id) && !self.hidden.contains(&id) {
            return false;
        }
        self.deferred = Some((id, vec![event]));
        true
    }
    fn resolve_input(&mut self) {
        let Some((id, _)) = &self.deferred else {
            return;
        };
        if Some(id) != self.focus.as_ref() || !self.servers[self.active].loaded {
            self.deferred = None;
            self.notice("Destination disappeared · queued input not sent");
        } else if let Some(reason) = self.failed.get(id).cloned() {
            self.deferred = None;
            self.notice(&format!("Input not sent · {reason}"));
        } else if self.ready.contains(id) && !self.hidden.contains(id) {
            let (_, events) = self.deferred.take().unwrap();
            for event in events {
                self.outer(event)
            }
        }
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
                let new = old.and_then(|(_, host, id, _)| {
                    items
                        .iter()
                        .position(|(_, i, target, _)| *i == host && *target == id)
                });
                let next = new.unwrap_or_else(|| (*index).min(items.len().saturating_sub(1)));
                self.presented &= new.is_some();
                if let Overlay::Switch(_, selected) = &mut self.overlay {
                    *selected = next;
                }
            }
        } else {
            self.apply_event(i, event);
        }
        self.resolve_input();
    }
    fn apply_event(&mut self, i: usize, event: Event) {
        self.dirty = true;
        match event {
            Event::Connection(state) => {
                if !matches!(state, Connection::Connected) {
                    let name = &self.servers[i].host.id;
                    self.opening.retain(|id, _| &id.backend != name);
                    self.ready.retain(|id| &id.backend != name);
                    self.failed.retain(|id, _| &id.backend != name);
                    self.attached.retain(|id, _| &id.backend != name);
                    self.hidden.retain(|id| &id.backend != name);
                    self.screens
                        .retain(|id, _| id.exited || &id.backend != name);
                    if self.active == i {
                        self.capture = None;
                        self.pending_focus = None;
                        self.drag = None;
                        self.forwarded.clear();
                    }
                    if matches!(self.waiting,Some((j,_)) if j==i) {
                        self.waiting = None;
                    }
                    if self.paste_backend() == Some(i) {
                        self.paste = None
                    }
                    self.servers[i].problem = None;
                    self.servers[i].limits.clear();
                    self.servers[i].loaded = false;
                    self.servers[i].version = None;
                    self.servers[i].next_version = None;
                    self.servers[i].desktop.clear();
                    self.servers[i].next_desktop.clear();
                    if self.active == i && !matches!(self.overlay, Overlay::Switch(..)) {
                        self.cancel_overlay("Backend disconnected");
                    }
                }
                self.servers[i].connection = state;
            }
            Event::TreeProblem(text) => {
                self.servers[i].problem = text.map(|s| clean(&s));
            }
            Event::Error(text) => {
                if matches!(self.waiting,Some((j,_)) if j==i) {
                    self.waiting = None;
                }
                self.notice(&text)
            }
            Event::Limits(limits) => {
                self.servers[i].limits = limits;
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
                    if self.focus.as_ref() == Some(&id)
                        && let Overlay::Copy(view) = &mut self.overlay
                    {
                        self.presented = false;
                        if !screen.resize_copy(size, view) {
                            self.cancel_overlay("Selection evicted from scrollback");
                        }
                    } else {
                        screen.resize(size);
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
                    let reply = if self.focus.as_ref() == Some(&id)
                        && let Overlay::Copy(view) = &mut self.overlay
                    {
                        let (reply, valid) = screen.track_copy(view, |s| s.apply(out));
                        if !valid {
                            self.cancel_overlay("Selection evicted from scrollback");
                        }
                        reply
                    } else {
                        screen.apply(out)
                    };
                    if !reply.is_empty() && self.servers[i].allows(&id, Cap::INPUT) {
                        self.outbox.push((i, Request::AutomaticInput(id, reply)))
                    }
                }
            }
            Event::DesktopContent(counts) => self.servers[i].next_desktop = counts,
            Event::TreeVersion(v) => self.servers[i].next_version = Some(v),
            Event::Tree(sessions) => {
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
                        self.capture = None;
                        self.drag = None;
                        if !new.exited && matches!(self.overlay, Overlay::Copy(..)) {
                            self.cancel_overlay("Selected program was replaced");
                        }
                    }
                    match &self.overlay {
                        Overlay::Confirm(p) if !p.valid(&sessions) => {
                            self.cancel_overlay("Close target changed or disappeared")
                        }
                        Overlay::Rename(target, _)
                            if replaced(target, &self.servers[i].sessions, &sessions) =>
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
                let server = &mut self.servers[i];
                let previous = self
                    .focus
                    .as_ref()
                    .and_then(|id| server.locate(id))
                    .map(|(s, t)| (s.id.clone(), t.id.clone()));
                let prev: HashSet<_> = server.panes().map(|p| p.id.clone()).collect();
                let was_loaded = server.loaded;
                let new = self
                    .waiting
                    .as_ref()
                    .filter(|(j, _)| *j == i && i == self.active)
                    .and_then(|(_, follow)| {
                        sessions.iter().find_map(|session| match follow {
                            Follow::Session
                                if !server.sessions.iter().any(|s| s.id == session.id) =>
                            {
                                Some(session_focus(session))
                            }
                            Follow::Tab(sid) if *sid == session.id => session
                                .tabs
                                .iter()
                                .find(|tab| {
                                    !server
                                        .sessions
                                        .iter()
                                        .flat_map(|s| &s.tabs)
                                        .any(|old| old.id == tab.id)
                                })
                                .and_then(tab_focus),
                            Follow::Split(tid) => {
                                session.tabs.iter().find(|t| t.id == *tid).and_then(|t| {
                                    t.root
                                        .panes()
                                        .into_iter()
                                        .find(|p| !prev.contains(&p.id))
                                        .map(|p| p.id.clone())
                                })
                            }
                            _ => None,
                        })
                    });
                server.sessions = sessions;
                server.loaded = true;
                server.version = server.next_version.take();
                server.desktop = std::mem::take(&mut server.next_desktop);
                let panes: Vec<_> = server.panes().map(|p| p.id.clone()).collect();
                if panes.iter().any(|id| id.backend != server.host.id) {
                    server.sessions.clear();
                    self.notice("Invalid pane namespace");
                    return;
                }
                for id in prev.iter().filter(|id| !panes.contains(id)) {
                    self.ready.remove(id);
                    self.failed.remove(id);
                    if let Some(screen) = self.screens.remove(id)
                        && let Some(ended) =
                            panes.iter().find(|new| new.exited && same_address(id, new))
                    {
                        self.screens.insert(ended.clone(), screen);
                    }
                    if self
                        .paste
                        .as_ref()
                        .is_some_and(|(_, target, _)| target == id)
                    {
                        self.paste = None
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
                    return;
                }
                let lost = i == self.active
                    && self.focus.as_ref().is_none_or(|id| {
                        !panes.contains(id)
                            && !server
                                .sessions
                                .iter()
                                .any(|s| s.tabs.is_empty() && s.id == *id)
                    });
                if matches!(self.waiting,Some((j,_)) if j==i)
                    && !matches!(self.overlay, Overlay::None)
                {
                    self.waiting = None;
                }
                if self.waiting.is_some() && new.is_some() {
                    self.waiting = None;
                    self.select(i, new);
                } else if lost || self.initial_selection && !panes.is_empty() {
                    // Prefer a surviving sibling, then the same session.
                    let target = previous
                        .and_then(|(sid, tid)| {
                            let session = server.sessions.iter().find(|s| s.id == sid)?;
                            session
                                .tabs
                                .iter()
                                .find(|t| t.id == tid)
                                .and_then(tab_focus)
                                .or_else(|| Some(session_focus(session)))
                        })
                        .or_else(|| {
                            server
                                .sessions
                                .iter()
                                .flat_map(|s| &s.tabs)
                                .next()
                                .and_then(tab_focus)
                        })
                        .or_else(|| server.sessions.first().map(session_focus));
                    self.set_selection(i, target, false);
                }
            }
        }
    }
    pub fn detach_all(&mut self) {
        self.release_pointer();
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
        let mut evicted = false;
        for (id, screen) in &mut self.screens {
            let timeout = if self.focus.as_ref() == Some(id)
                && let Overlay::Copy(view) = &mut self.overlay
            {
                let (result, valid) = screen.track_copy(view, Screen::timeout);
                evicted = !valid;
                result
            } else {
                screen.timeout()
            };
            if let Some(bytes) = timeout {
                self.dirty = true;
                if !bytes.is_empty()
                    && let Some(i) = self.servers.iter().position(|s| s.allows(id, Cap::INPUT))
                {
                    self.outbox
                        .push((i, Request::AutomaticInput(id.clone(), bytes)))
                }
            }
        }
        if evicted {
            self.cancel_overlay("Selection evicted from scrollback");
        }
    }
    fn send(&mut self, bytes: Vec<u8>) {
        if !bytes.is_empty()
            && let Some(id) = self.focus.clone()
        {
            if let Some((i, Request::Input(target, data))) = self.outbox.last_mut()
                && *i == self.active
                && target == &id
                && data.len() + bytes.len() <= 65536
            {
                data.extend(bytes);
            } else {
                self.request(Cap::INPUT, Request::Input(id, bytes))
            }
        }
    }
    fn cycle(&mut self, delta: isize, panes: bool) {
        if let Some((session, tab)) = self.current() {
            let list: Vec<_> = if panes {
                tab.root.panes().iter().map(|p| p.id.clone()).collect()
            } else {
                session.tabs.iter().filter_map(tab_focus).collect()
            };
            let current = if panes {
                self.focus.clone()
            } else {
                tab_focus(tab)
            };
            if let Some(n) = list.iter().position(|p| Some(p) == current.as_ref()) {
                self.select(
                    self.active,
                    Some(
                        list[(n as isize + delta).rem_euclid(list.len() as isize) as usize].clone(),
                    ),
                );
            }
        }
    }
    fn cancel_overlay(&mut self, reason: &'static str) {
        if !matches!(self.overlay, Overlay::None | Overlay::Cancelled(_)) {
            self.release_pointer();
            self.forwarded.clear();
            self.pending = false;
            self.drag = None;
            self.overlay_keys.clear();
            self.presented = false;
            self.popup_offset = 0;
            self.overlay = Overlay::Cancelled(reason);
        }
    }
    fn confirm(&mut self, target: Target) {
        let server = &self.servers[self.active];
        if let Some(expected) = target.terminals(&server.sessions) {
            let label = target_name(&target, &server.sessions)
                .unwrap_or_default()
                .to_owned();
            let desktop = Confirmation::desktop_count(&target, server);
            self.overlay = Overlay::Confirm(Confirmation {
                desktop,
                target,
                label,
                expected,
                version: server.version,
            });
        }
    }
    fn rename(&mut self, target: Target, cap: Cap) {
        if self.supports(cap) {
            self.overlay = Overlay::Rename(target, String::new());
        } else {
            self.unavailable("Rename unavailable")
        }
    }
    fn command(&mut self, key: KeyEvent) {
        self.presented = false;
        self.popup_offset = 0;
        self.overlay_keys.clear();
        self.pending = false;
        let focus = self.focus.clone().filter(|_| self.current().is_some());
        match key.code {
            K::Char('d' | 'q') => self.quit = true,
            K::Char('?') | K::F(1) => self.overlay = Overlay::Help(0),
            K::Char('w' | 's' | 'f') => self.overlay = Overlay::Switch(String::new(), 0),
            K::Char('b') => self.hide_sidebar = !self.hide_sidebar,
            K::Char('z') => self.zoom = !self.zoom,
            K::Char('R') => self.request(Cap::RECONNECT, Request::Reconnect),
            K::Char('C') => self.request(Cap::CREATE_SESSION, Request::CreateSession),
            K::Char('c') => {
                if let Some(s) = self.selected_session() {
                    self.request(Cap::CREATE_TAB, Request::CreateTab(s.id.clone()))
                } else {
                    self.request(Cap::CREATE_SESSION, Request::CreateSession)
                }
            }
            K::Char('%' | '"' | '|' | '-') => {
                if let Some(id) = focus {
                    let axis = if matches!(key.code, K::Char('%' | '|')) {
                        Axis::Columns
                    } else {
                        Axis::Rows
                    };
                    self.zoom = false;
                    self.request(Cap::SPLIT, Request::Split(id, axis))
                }
            }
            K::Char('n') => self.cycle(1, false),
            K::Char('p') => self.cycle(-1, false),
            K::Char('o') | K::Tab => self.cycle(1, true),
            K::Left | K::Up | K::Right | K::Down | K::Char('h' | 'j' | 'k' | 'l') => {
                self.direction(key.code)
            }
            K::Char(c @ '0'..='9') => {
                if let Some((s, _)) = self.current()
                    && let Some(t) = s.tabs.get((c as usize - '0' as usize).saturating_sub(1))
                {
                    self.select(self.active, tab_focus(t))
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
            K::Char('&' | 'X')
                if self.selected_session().is_some()
                    && self.servers[self.active].supports(if key.code == K::Char('&') {
                        Cap::CLOSE_TAB
                    } else {
                        Cap::CLOSE_SESSION
                    }) =>
            {
                self.notice("Cannot close · unsupported desktop content");
            }
            K::Char('[') | K::PageUp => {
                if let Some(screen) = self.focused_mut() {
                    let row = screen.cursor().map_or(0, |c| c.y.min(screen.size.rows - 1));
                    if key.code == K::PageUp {
                        screen.scroll(i32::from(screen.size.rows))
                    }
                    self.overlay = Overlay::Copy(CopyView {
                        row,
                        ..Default::default()
                    })
                }
            }
            K::Esc => {}
            _ => self.unavailable("Command unavailable · ? for help after prefix"),
        }
    }
    fn direction(&mut self, k: K) {
        let Some((_, here)) = self
            .tiles
            .panes
            .iter()
            .find(|(id, _)| Some(id) == self.focus.as_ref())
        else {
            return;
        };
        let center = |r: &Rect| (i32::from(r.x + r.width / 2), i32::from(r.y + r.height / 2));
        let (x, y) = center(here);
        let best = self
            .tiles
            .panes
            .iter()
            .filter_map(|(id, r)| {
                let (a, b) = center(r);
                let (along, cross) = match k {
                    K::Left | K::Char('h') => (x - a, y - b),
                    K::Right | K::Char('l') => (a - x, y - b),
                    K::Up | K::Char('k') => (y - b, x - a),
                    _ => (b - y, x - a),
                };
                (along > 0).then_some((along + cross.abs() * 2, id))
            })
            .min_by_key(|(d, _)| *d);
        if let Some((_, id)) = best {
            self.select(self.active, Some(id.clone()))
        } else if self.zoom {
            self.cycle(1, true)
        }
    }
    fn copy_key(&mut self, k: K, view: CopyView) {
        let CopyView {
            mut row,
            mut anchor,
            columns,
        } = view;
        let Some(s) = self.focused_mut() else { return };
        let max = s.size.rows - 1;
        row = row.min(max);
        let location = i32::from(row) - s.offset() as i32;
        match k {
            K::Esc | K::Char('q' | ']') => {
                s.bottom();
                return;
            }
            K::Char('k') | K::Up => {
                if row > 0 {
                    row -= 1
                } else {
                    s.scroll(1)
                }
            }
            K::Char('j') | K::Down => {
                if row < max {
                    row += 1
                } else {
                    s.scroll(-1)
                }
            }
            K::Char('u') | K::PageUp => s.scroll(i32::from(max.max(1))),
            K::Char('d') | K::PageDown => s.scroll(-i32::from(max.max(1))),
            K::Char('g') | K::Home => {
                s.scroll(100000);
                row = 0
            }
            K::Char('G') | K::End => {
                s.bottom();
                row = max
            }
            K::Char(' ' | 'v') => {
                anchor = if anchor.is_some() {
                    None
                } else {
                    Some(location)
                }
            }
            K::Char('y') | K::Enter => {
                let text = s.copy_text(anchor.unwrap_or(location), location, columns);
                s.bottom();
                self.clipboard = Some(STANDARD.encode(text));
                self.notice("Copied via OSC 52");
                return;
            }
            _ => {}
        }
        self.overlay = Overlay::Copy(CopyView {
            row,
            anchor,
            columns: if anchor == view.anchor && i32::from(row) - s.offset() as i32 == location {
                columns
            } else {
                None
            },
        });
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
                if !prompt.valid(&self.servers[self.active].sessions) {
                    self.overlay = Overlay::Cancelled("Close target changed or disappeared");
                    return;
                }
                if prompt.desktop
                    != Confirmation::desktop_count(&prompt.target, &self.servers[self.active])
                {
                    self.notice("Desktop content changed, review and try again");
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
                self.request(
                    cap,
                    Request::Close {
                        target,
                        expected,
                        version,
                    },
                )
            }
            Overlay::Rename(target, mut text) => match k {
                K::Esc => {}
                K::Enter if !text.trim().is_empty() => {
                    if target_name(&target, &self.servers[self.active].sessions).is_none() {
                        self.overlay = Overlay::Cancelled("Rename target disappeared");
                        return;
                    }
                    let cap = match target {
                        Target::Session(_) => Cap::RENAME_SESSION,
                        Target::Tab(_) => Cap::RENAME_TAB,
                        Target::Pane(_) => Cap::RENAME_PANE,
                    };
                    self.request(cap, Request::Rename(target, clean(text.trim())))
                }
                _ => {
                    edit(&mut text, k);
                    self.overlay = Overlay::Rename(target, text)
                }
            },
            Overlay::Switch(mut text, mut index) => {
                let matches = self.matches(&text);
                if !matches!(k, K::Left | K::Right) {
                    self.popup_offset = 0;
                }
                match k {
                    K::Left => self.popup_offset = self.popup_offset.saturating_sub(5),
                    K::Right => self.popup_offset = self.popup_offset.saturating_add(5),
                    K::Esc => return,
                    K::Enter => {
                        if let Some((_, i, id, _)) = matches.get(index) {
                            self.select(*i, id.clone())
                        }
                        return;
                    }
                    K::Up => index = index.saturating_sub(1),
                    K::Down | K::Tab => index = (index + 1) % matches.len().max(1),
                    _ => {
                        edit(&mut text, k);
                        index = 0
                    }
                }
                self.overlay = Overlay::Switch(text, index)
            }
            Overlay::Copy(view) => self.copy_key(k, view),
            _ => {}
        }
    }
    fn matches(&self, query: &str) -> Vec<(usize, usize, Option<Id>, String)> {
        let mut items = vec![];
        let query = query.to_lowercase();
        for (i, server) in self.servers.iter().enumerate() {
            let mut add = |id: Option<Id>, name: String| {
                let name = clean(&name);
                let lower = name.to_lowercase();
                let mut rest = lower.as_str();
                let mut score = 0;
                for c in query.chars() {
                    let Some(n) = rest.find(c) else { return };
                    score += n;
                    rest = &rest[n + c.len_utf8()..];
                }
                items.push((score, i, id, name));
            };
            if !server.loaded || server.sessions.is_empty() {
                add(None, server.host.title.clone());
                continue;
            }
            for s in &server.sessions {
                if s.tabs.is_empty() {
                    add(
                        Some(s.id.clone()),
                        format!("{} / {}", server.host.title, s.title),
                    )
                }
                for t in &s.tabs {
                    for p in t.root.panes() {
                        add(
                            Some(p.id.clone()),
                            format!(
                                "{} / {} / {} / {}  {}",
                                server.host.title,
                                s.title,
                                t.title,
                                p.title,
                                p.cwd.as_deref().unwrap_or_default()
                            ),
                        )
                    }
                }
            }
        }
        items.sort_by_key(|t| t.0);
        items
    }
    fn release_pointer(&mut self) {
        if let Some(capture) = self.capture.take() {
            let data = capture.report(MouseEvent {
                kind: M::Up(capture.button),
                ..capture.last
            });
            if !data.is_empty() {
                self.request(Cap::INPUT, Request::Pointer(capture.id, data));
            }
        }
    }
    fn mouse(&mut self, event: MouseEvent) {
        if matches!(event.kind, M::Down(_) | M::ScrollUp | M::ScrollDown) {
            self.waiting = None;
            self.initial_selection = false;
        }
        if let Some(capture) = &mut self.capture {
            match event.kind {
                M::Drag(button) | M::Up(button) if button == capture.button => {
                    capture.last = event;
                    if matches!(event.kind, M::Up(_)) {
                        self.release_pointer();
                    } else {
                        let data = capture.report(event);
                        if !data.is_empty()
                            && self.servers[self.active].allows(&capture.id, Cap::INPUT)
                        {
                            self.outbox
                                .push((self.active, Request::Pointer(capture.id.clone(), data)))
                        }
                    }
                    return;
                }
                M::Down(_) => self.release_pointer(),
                _ => {}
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
        if let Some(d) = self.drag.clone() {
            if matches!(event.kind, M::Drag(_) | M::Up(_)) {
                self.request(Cap::DIVIDER, Request::Divider(d.id.clone(), d.ratio(x, y)))
            }
            if !matches!(event.kind, M::Drag(_)) {
                self.drag = None
            }
            return;
        }
        if matches!(event.kind, M::Down(MouseButton::Left)) {
            if let Some((_, i, id)) = self.links.iter().find(|(r, _, _)| r.contains(pos)) {
                self.select(*i, id.clone());
                return;
            }
            if self.supports(Cap::DIVIDER)
                && let Some(d) = self
                    .tiles
                    .dividers
                    .iter()
                    .rev()
                    .find(|d| d.hit.contains(pos))
            {
                self.drag = Some(d.clone());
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
        if matches!(event.kind, M::Down(_)) {
            self.select(self.active, Some(id.clone()))
        }
        if x == r.x || y == r.y || x + 1 >= r.right() || y + 1 >= r.bottom() {
            return;
        }
        let Some(s) = self.screens.get_mut(&id) else {
            return;
        };
        let mode = s.modes();
        let can_report = self.ready.contains(&id)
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
                    self.capture = Some(capture);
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
                s.scroll(if event.kind == M::ScrollUp { 3 } else { -3 });
                if let Overlay::Copy(view) = &mut self.overlay {
                    view.columns = None;
                }
            }
        }
    }
    pub fn paste_backend(&self) -> Option<usize> {
        self.paste.as_ref().map(|(i, _, _)| *i)
    }
    pub fn outer(&mut self, event: input::Outer) {
        use input::Outer;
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
        if let Some((_, tail)) = &mut self.deferred {
            tail.push(event);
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
            if let Some((_, tail)) = &mut self.deferred {
                tail.push(event);
                return;
            }
        }
        self.dirty = true;
        match event {
            Outer::Palette(_) => unreachable!(),
            Outer::Key(k) => self.handle_key(k),
            Outer::Event(e) => self.input(e),
            Outer::PasteStart => {
                self.waiting = None;
                self.initial_selection = false;
                self.paste = None;
                if matches!(self.overlay, Overlay::None)
                    && !self.pending
                    && self.defer(Outer::PasteStart)
                {
                    return;
                }
                if matches!(self.overlay, Overlay::None)
                    && !self.pending
                    && self.supports(Cap::INPUT)
                    && let (Some(id), Some(screen)) = (self.focus.clone(), self.screen())
                {
                    let bracket = screen.modes().bracketed_paste;
                    self.paste = Some((self.active, id, bracket));
                    if bracket {
                        self.send(b"\x1b[200~".to_vec())
                    }
                }
            }
            Outer::Paste(text) => {
                if let Some((i, id, bracket)) = &self.paste {
                    let data = if *bracket {
                        text.replace(['\x1b', '\u{9b}'], "").into_bytes()
                    } else {
                        input::paste(&text, Modes::default())
                    };
                    if !data.is_empty() {
                        self.outbox.push((*i, Request::Input(id.clone(), data)))
                    }
                } else if let Overlay::Switch(s, _) | Overlay::Rename(_, s) = &mut self.overlay {
                    s.extend(clean(&text).chars().take(200usize.saturating_sub(s.len())));
                }
            }
            Outer::PasteEnd => {
                if let Some((i, id, true)) = self.paste.take() {
                    self.outbox
                        .push((i, Request::Input(id, b"\x1b[201~".to_vec())))
                }
            }
        }
    }
    fn edit_overlay(&mut self, key: &input::Key) {
        if matches!(self.overlay, Overlay::Rename(..) | Overlay::Switch(..)) {
            if key.text.is_empty() {
                self.overlay_key(key.ui(false).code)
            } else {
                for c in key.text.chars() {
                    self.overlay_key(K::Char(c));
                }
            }
        } else {
            self.overlay_key(key.ui(true).code)
        }
    }
    fn handle_key(&mut self, key: input::Key) {
        // Only a fresh press can transfer ownership. In particular a repeat
        // following an Enter that dismissed an overlay is never a new key.
        if key.kind == KeyEventKind::Release {
            self.overlay_keys.remove(&key.number);
        } else if !key.modifier_only() {
            self.waiting = None;
            self.initial_selection = false;
        }
        if key.kind == KeyEventKind::Repeat && self.overlay_keys.contains(&key.number) {
            if matches!(
                self.overlay,
                Overlay::Help(_) | Overlay::Copy(..) | Overlay::Rename(..) | Overlay::Switch(..)
            ) {
                self.edit_overlay(&key);
            }
            return;
        }
        if key.kind != KeyEventKind::Press {
            let owned = if key.kind == KeyEventKind::Release {
                self.forwarded.remove(&key.number)
            } else {
                self.forwarded.contains(&key.number)
            };
            if owned
                && (key.kind == KeyEventKind::Release || matches!(self.overlay, Overlay::None))
                && let Some(s) = self.screen()
            {
                self.send(key.encode(s.modes()))
            }
            return;
        }
        self.overlay_keys.remove(&key.number);
        self.forwarded.remove(&key.number);
        let legacy = !self.enhanced_keyboard && !key.enhanced;
        let in_overlay = !matches!(self.overlay, Overlay::None);
        let shortcut = key.ui(true);
        if key.modifier_only() && (self.pending || !matches!(self.overlay, Overlay::None)) {
            return;
        }
        if !matches!(self.overlay, Overlay::None) {
            if !self.presented
                && match self.overlay {
                    Overlay::Confirm(_) => shortcut.code == K::Char('y'),
                    Overlay::Rename(..) | Overlay::Switch(..) => shortcut.code == K::Enter,
                    Overlay::Copy(..) => matches!(shortcut.code, K::Enter | K::Char('y')),
                    _ => false,
                }
            {
                return;
            }
            match self.overlay {
                Overlay::Cancelled(_) => {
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
            if !self.focus.as_ref().is_some_and(|id| {
                self.ready.contains(id)
                    && !id.exited
                    && !self.hidden.contains(id)
                    && self.servers[self.active].allows(id, Cap::INPUT)
            }) && self.defer(input::Outer::Key(key.clone()))
            {
                return;
            }
            self.pending = false;
            if let Some(s) = self.focused_mut() {
                s.bottom();
                let modes = s.modes();
                if (self.enhanced_keyboard || key.enhanced || modes.keyboard & 2 != 0)
                    && self.forwarded.len() < 256
                {
                    self.forwarded.insert(key.number);
                }
                self.send(key.encode(modes));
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
            Input::FocusGained => self.focus_event(true),
            Input::FocusLost => {
                self.release_pointer();
                self.focus_event(false);
            }
            Input::Resize(..) => {
                self.presented = false;
                self.release_pointer();
                self.reveal_selection = true;
                self.drag = None;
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
fn edit(text: &mut String, k: K) {
    match k {
        K::Backspace => {
            text.pop();
        }
        K::Char(c) if !c.is_control() && text.len() < 200 => text.push(c),
        _ => {}
    }
}
