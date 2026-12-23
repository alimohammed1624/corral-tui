//! Bind commands and pane input to a concrete pane or to a creation token.
//! Resolve dependent actions in order after the destination has attached.
//! Never reinterpret queued keystrokes as commands in a different UI.
use super::*;

const OPEN: &[u8] = b"\x1b[200~";
const CLOSE: &[u8] = b"\x1b[201~";
const MAX_DESTINATIONS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Destination {
    Creating(u64),
    Pane(Id),
}

pub(super) enum Stroke {
    Create(u64, K),
    Rename(K, String),
    Key(input::Key),
    Start,
    Text(String),
    End,
}

#[derive(Default)]
struct Queue {
    bytes: usize,
    overflow: bool,
    strokes: Vec<Stroke>,
}

#[derive(Default)]
pub(super) struct Routing {
    serial: u64,
    creations: HashMap<u64, usize>,
    pub(super) follow: Option<u64>,
    held: HashMap<Destination, Queue>,
    pub(super) paste: Option<Destination>,
    bracketed: HashSet<Id>,
    // Sending a marker and knowing that the peer accepted it are separate
    // events. Never infer the latter from a successful channel send.
    pending_open: HashMap<Id, usize>,
    acknowledged: HashSet<Id>,
    pub(super) repair: HashSet<Id>,
    pub(super) blocked: HashSet<Id>,
    // The terminal may have changed modes before focus is lost. Capture
    // release encodings at press time, keyed by exact program incarnation.
    keys: HashMap<Id, HashMap<u32, Vec<u8>>>,
    releases: HashMap<Id, Vec<Request>>,
    pub(super) stale: HashMap<Id, String>,
}
impl Routing {
    pub(super) fn pinned(&self, id: &Id) -> bool {
        self.held.contains_key(&Destination::Pane(id.clone()))
            || self.releases.contains_key(id)
            || self.paste.as_ref() == Some(&Destination::Pane(id.clone()))
    }
    pub(super) fn outstanding(&self) -> impl Iterator<Item = &Id> {
        self.held
            .keys()
            .filter_map(|dest| match dest {
                Destination::Pane(id) => Some(id),
                _ => None,
            })
            .chain(self.releases.keys())
    }
    fn discard(&mut self, dst: &Destination) -> bool {
        if self.paste.as_ref() == Some(dst) {
            self.paste = None;
        }
        let Some(queue) = self.held.remove(dst) else {
            return false;
        };
        for stroke in queue.strokes {
            if let Stroke::Create(token, _) = stroke {
                self.creations.remove(&token);
                self.discard(&Destination::Creating(token));
                if self.follow == Some(token) {
                    self.follow = None;
                }
            }
        }
        true
    }
    pub(super) fn removed(&mut self, id: &Id) -> bool {
        self.keys.remove(id);
        self.releases.remove(id);
        self.blocked.remove(id);
        self.stale.remove(id);
        self.bracketed.remove(id);
        self.pending_open.remove(id);
        self.acknowledged.remove(id);
        self.repair.remove(id);
        self.discard(&Destination::Pane(id.clone()))
    }
    pub(super) fn boundary(&mut self, id: Id, open: bool) {
        if open {
            if let Some(count) = self.pending_open.get_mut(&id) {
                *count -= 1;
                if *count == 0 {
                    self.pending_open.remove(&id);
                }
                self.acknowledged.insert(id);
            }
        } else {
            self.acknowledged.remove(&id);
            self.repair.remove(&id);
        }
    }
    // Input already in a PTY cannot be undone. Discard the unsent tail and
    // remember the exact incarnation for a possible closing marker.
    fn interrupt(&mut self, id: &Id) -> bool {
        let active = self.paste.as_ref() == Some(&Destination::Pane(id.clone()));
        if active {
            self.paste = None;
        }
        self.blocked.remove(id);
        self.bracketed.remove(id);
        let uncertain = self.pending_open.remove(id).is_some();
        if self.acknowledged.contains(id) {
            self.repair.insert(id.clone());
            return true;
        }
        active || uncertain
    }
}

impl App {
    pub fn waiting_for_input(&self) -> bool {
        !self.route.held.is_empty()
    }

    // The press might still be waiting for replay, so its keyboard
    // mode is not known yet. Queue the corresponding release beside it.
    pub(super) fn release_queued(&mut self, dest: &Destination) {
        let Some(queue) = self.route.held.get(dest) else {
            return;
        };
        let mut releases = vec![];
        for (&number, owner) in &self.forwarded {
            if owner != dest {
                continue;
            }
            if let Some(mut key) = queue.strokes.iter().rev().find_map(|stroke| match stroke {
                Stroke::Key(k) if k.number == number && k.kind == KeyEventKind::Press => {
                    Some(k.clone())
                }
                _ => None,
            }) {
                key.kind = KeyEventKind::Release;
                releases.push(key);
            }
        }
        for key in releases {
            self.forwarded.remove(&key.number);
            self.route_input(dest.clone(), Stroke::Key(key));
        }
    }
    pub(super) fn release_keys(&mut self, id: &Id, interrupted: bool) {
        let dest = Destination::Pane(id.clone());
        if !interrupted {
            self.release_queued(&dest);
        }
        self.forwarded.retain(|_, d| d != &dest);
        for (_, bytes) in self.route.keys.remove(id).unwrap_or_default() {
            self.release(id, Request::Input(id.clone(), bytes), interrupted);
        }
    }
    pub(super) fn release(&mut self, id: &Id, req: Request, interrupted: bool) {
        if interrupted || self.input_blocked(id) {
            self.route.releases.entry(id.clone()).or_default().push(req);
        } else {
            self.outbox.push((self.active, req));
        }
    }
    fn reserve_creation(&mut self) -> Option<u64> {
        if self.route.creations.len() >= MAX_DESTINATIONS {
            self.notice("Too many pending creations");
            return None;
        }
        self.route.serial += 1;
        let token = self.route.serial;
        self.route.creations.insert(token, self.active);
        self.route.follow = Some(token);
        Some(token)
    }
    pub(super) fn pending_command(&mut self, key: K) -> bool {
        let destination = if let Some(token) = self.route.follow {
            Destination::Creating(token)
        } else if let Some(id) = &self.focus
            && self.route.held.contains_key(&Destination::Pane(id.clone()))
        {
            Destination::Pane(id.clone())
        } else {
            return false;
        };
        match key {
            K::Char('C' | 'c' | '%' | '"' | '|' | '-') => {
                if let Some(child) = self.reserve_creation() {
                    if !matches!(key, K::Char('C' | 'c')) {
                        self.zoom = false;
                    }
                    self.route_input(destination, Stroke::Create(child, key));
                }
            }
            K::Char(',' | '$' | 'r') => {
                self.overlay = Overlay::PendingRename(key, destination, String::new())
            }
            K::Char('x' | 'X' | '&' | '[') | K::PageUp => {
                self.overlay = Overlay::Waiting(key, destination)
            }
            _ => return false,
        }
        true
    }
    // Resolve names from the returned pane, even when navigation has
    // moved to a different tab or server since the command was typed.
    fn dependent(&mut self, i: usize, id: &Id, stroke: Stroke) {
        let server = &self.servers[i];
        let Some((session, tab)) = server.locate(id) else {
            if let Stroke::Create(token, _) = stroke {
                self.created(i, token, Err("Destination disappeared".to_owned()));
            } else {
                self.notice("Rename destination disappeared");
            }
            return;
        };
        match stroke {
            Stroke::Create(token, key) if self.route.creations.contains_key(&token) => {
                let (cap, creation) = match key {
                    K::Char('C') => (Cap::CREATE_SESSION, Creation::Session),
                    K::Char('c') => (Cap::CREATE_TAB, Creation::Tab(session.id.clone())),
                    K::Char('%' | '|') => (Cap::SPLIT, Creation::Split(id.clone(), Axis::Columns)),
                    _ => (Cap::SPLIT, Creation::Split(id.clone(), Axis::Rows)),
                };
                if server.allows(id, cap) {
                    self.outbox.push((i, Request::Create(token, creation)));
                } else {
                    self.created(i, token, Err("Unavailable on this pane".to_owned()));
                }
            }
            Stroke::Rename(key, name) => {
                let (cap, target) = match key {
                    K::Char(',') => (Cap::RENAME_TAB, Target::Tab(tab.id.clone())),
                    K::Char('$') => (Cap::RENAME_SESSION, Target::Session(session.id.clone())),
                    _ => (Cap::RENAME_PANE, Target::Pane(id.clone())),
                };
                if server.allows(id, cap) {
                    self.outbox.push((i, Request::Rename(target, name)));
                } else {
                    self.notice("Rename unavailable");
                }
            }
            _ => (),
        }
    }
    pub(super) fn create(&mut self, cap: Cap, creation: Creation) {
        if !self.supports(cap) {
            self.unavailable("Unavailable on this backend");
            return;
        }
        let Some(token) = self.reserve_creation() else {
            return;
        };
        self.outbox
            .push((self.active, Request::Create(token, creation)));
    }
    pub(super) fn created(&mut self, i: usize, token: u64, result: Result<Id, String>) {
        if self.route.creations.get(&token) != Some(&i) {
            return;
        }
        self.route.creations.remove(&token);
        let select = self.route.follow == Some(token);
        if select {
            self.route.follow = None;
        }
        let source = Destination::Creating(token);
        let server = &self.servers[i];
        let result = result.and_then(|id| {
            if id.backend == server.host.id
                && (server.locate(&id).is_some()
                    || server
                        .sessions
                        .iter()
                        .any(|s| s.id == id && s.tabs.is_empty()))
            {
                Ok(id)
            } else {
                Err("Destination disappeared".to_owned())
            }
        });
        let id = match result {
            Ok(id) => id,
            Err(reason) => {
                self.route.discard(&source);
                if self.route.follow.is_none()
                    && matches!(
                        self.overlay,
                        Overlay::PendingRename(..) | Overlay::Waiting(..)
                    )
                {
                    self.overlay = Overlay::None;
                }
                self.forwarded.retain(|_, owner| *owner != source);
                self.notice(&format!("Creation failed · input not sent · {reason}"));
                return;
            }
        };
        let target = Destination::Pane(id.clone());
        if self.route.paste.as_ref() == Some(&source) {
            self.route.paste = Some(target.clone());
        }
        if let Some(mut queue) = self.route.held.remove(&source) {
            if let Some(other) = self.route.held.remove(&target) {
                queue.overflow |= other.overflow;
                queue.bytes += other.bytes;
                queue.strokes.extend(other.strokes);
            }
            self.route.held.insert(target, queue);
        }
        let keys: Vec<_> = self
            .forwarded
            .iter()
            .filter_map(|(&k, d)| (*d == source).then_some(k))
            .collect();
        if select && i == self.active {
            let overlay = std::mem::replace(&mut self.overlay, Overlay::None);
            self.select(i, Some(id.clone()));
            self.overlay = overlay;
            if let Overlay::PendingRename(_, dest, _) | Overlay::Waiting(_, dest) =
                &mut self.overlay
                && *dest == source
            {
                *dest = Destination::Pane(id.clone());
            }
        }
        for number in keys {
            self.forwarded.insert(number, Destination::Pane(id.clone()));
        }
    }
    pub(super) fn disconnected(&mut self, i: usize) {
        let mut lost = false;
        let mut interrupted = false;
        let tokens: Vec<_> = self
            .route
            .creations
            .iter()
            .filter_map(|(&token, &server)| (server == i).then_some(token))
            .collect();
        for token in tokens {
            self.route.creations.remove(&token);
            if self.route.follow == Some(token) {
                self.route.follow = None;
            }
            lost |= self.route.discard(&Destination::Creating(token));
        }
        for p in self.servers[i].panes() {
            interrupted |= self.route.interrupt(&p.id);
            self.route.stale.remove(&p.id);
            lost |= self.route.discard(&Destination::Pane(p.id.clone()));
        }
        if interrupted {
            self.notice("Connection lost · paste may be incomplete");
        } else if lost {
            self.notice("Connection lost · queued input not sent");
        }
    }
    pub(super) fn stale(&mut self, i: usize, id: Id, reason: Option<String>) {
        if self.servers[i].locate(&id).is_none() {
            return;
        }
        if let Some(reason) = reason {
            self.route.stale.insert(id.clone(), clean(&reason));
            self.interrupt_held(&id);
            if self.focus.as_ref() == Some(&id) {
                self.forwarded.clear();
            }
            let interrupted = self.route.interrupt(&id);
            let lost = self.route.discard(&Destination::Pane(id));
            if interrupted {
                self.notice("Stale pane · paste may be incomplete");
            } else if lost {
                self.notice("Stale pane · queued input not sent");
            }
        } else {
            self.route.stale.remove(&id);
        }
    }
    pub(super) fn destination(&mut self) -> Option<Destination> {
        if let Some(token) = self.route.follow {
            return Some(Destination::Creating(token));
        }
        if let Some(id) = &self.focus {
            return Some(Destination::Pane(id.clone()));
        }
        self.notice("No active pane");
        None
    }
    fn check_input(&self, i: usize, id: &Id) -> Result<bool, String> {
        let server = &self.servers[i];

        if id.exited {
            return Err("Program has ended".into());
        }
        if let Some(reason) = self.route.stale.get(id) {
            return Err(format!("Stale pane · input not sent · {reason}"));
        }
        if let Some(reason) = self.failed.get(id) {
            return Err(reason.clone());
        }
        if !server.loaded || !server.allows(id, Cap::INPUT) || server.locate(id).is_none() {
            return Err(server
                .problem
                .clone()
                .unwrap_or_else(|| "Input unavailable".into()));
        }
        Ok(!self.route.blocked.contains(id)
            && self.ready.contains(id)
            && !self.hidden.contains(id)
            && !self.route.repair.contains(id))
    }
    pub(super) fn route_input(&mut self, dest: Destination, stroke: Stroke) {
        if let Destination::Pane(id) = &dest {
            let i = self
                .servers
                .iter()
                .position(|s| s.host.id == id.backend)
                .unwrap();
            match self.check_input(i, id) {
                Ok(true) => return self.deliver(i, id, stroke),
                Ok(false) => (),
                Err(reason) => {
                    self.route.discard(&dest);
                    if let Stroke::Create(token, _) = stroke {
                        self.created(i, token, Err(reason));
                        return;
                    }
                    self.notice(&reason);
                    return;
                }
            }
        }
        let cost = std::mem::size_of::<Stroke>()
            + match &stroke {
                Stroke::Text(s) | Stroke::Rename(_, s) => s.len(),
                Stroke::Key(k) => k.text.len(),
                _ => 0,
            };
        if self
            .route
            .held
            .get(&dest)
            .is_some_and(|queue| queue.overflow)
        {
            if let Stroke::Create(token, _) = stroke {
                self.created(self.active, token, Err("Input queue full".into()));
            }
            self.notice("Input queue full · input not sent");
            return;
        }
        if self
            .route
            .held
            .get(&dest)
            .is_some_and(|q| q.bytes + cost > INPUT_BYTES || q.strokes.len() >= INPUT_REQUESTS)
            || cost > INPUT_BYTES
            || (!self.route.held.contains_key(&dest) && self.route.held.len() >= MAX_DESTINATIONS)
        {
            self.route.discard(&dest);
            if let Stroke::Create(token, _) = stroke {
                self.created(self.active, token, Err("Input queue full".into()));
            }
            if self.route.held.len() < MAX_DESTINATIONS {
                // Never execute the tail of a command whose beginning was
                // discarded. Resume this destination only after attachment.
                self.route.held.entry(dest).or_default().overflow = true;
            }
            self.notice("Input queue full · queued input not sent");
            return;
        }
        let queue = self.route.held.entry(dest).or_default();
        queue.bytes += cost;
        queue.strokes.push(stroke);
    }

    pub(super) fn resolve_input(&mut self, i: usize) {
        let server = &self.servers[i];
        let repairs: Vec<_> = self
            .route
            .repair
            .iter()
            .filter(|id| {
                server.allows(id, Cap::INPUT)
                    && self.ready.contains(id)
                    && !self.hidden.contains(id)
                    && !self.route.stale.contains_key(id)
            })
            .cloned()
            .collect();
        for id in repairs {
            self.route.repair.remove(&id);
            self.outbox.push((i, Request::Input(id, CLOSE.to_vec())));
            self.notice("Incomplete paste · closing bracketed paste before input");
        }
        let releases: Vec<_> = self
            .route
            .releases
            .keys()
            .filter(|id| {
                id.backend == self.servers[i].host.id && matches!(self.check_input(i, id), Ok(true))
            })
            .cloned()
            .collect();
        for id in releases {
            self.outbox.extend(
                self.route
                    .releases
                    .remove(&id)
                    .unwrap()
                    .into_iter()
                    .map(|req| (i, req)),
            );
        }
        let pending: Vec<_> = self
            .route
            .outstanding()
            .filter(|id| {
                id.backend == self.servers[i].host.id
                    && self
                        .route
                        .held
                        .contains_key(&Destination::Pane((*id).clone()))
            })
            .cloned()
            .collect();
        for id in pending {
            let dest = Destination::Pane(id.clone());
            match self.check_input(i, &id) {
                Ok(true) => {
                    let Some(queue) = self.route.held.remove(&dest) else {
                        continue;
                    };
                    if queue.overflow {
                        self.notice("Input queue full · queued input not sent");
                        continue;
                    }
                    for stroke in queue.strokes {
                        self.deliver(i, &id, stroke);
                    }
                }
                Ok(false) => (),
                Err(reason) => {
                    self.route.discard(&dest);
                    self.notice(&format!("Input not sent · {reason}"));
                }
            }
        }
        if let Overlay::Waiting(_, Destination::Creating(token))
        | Overlay::PendingRename(_, Destination::Creating(token), _) = &self.overlay
            && !self.route.creations.contains_key(token)
        {
            self.cancel_overlay("Creation failed");
        }
        if i == self.active
            && let Overlay::Waiting(key, Destination::Pane(id)) = &self.overlay
            && self.focus.as_ref() == Some(id)
            && matches!(self.check_input(i, id), Ok(true))
        {
            let key = *key;
            self.overlay = Overlay::None;
            self.command(KeyEvent::new(key, Mod::NONE));
        }
    }
    fn deliver(&mut self, i: usize, id: &Id, stroke: Stroke) {
        let screen = self.screens.get_mut(id).unwrap();
        let modes = screen.modes();
        let bytes = match stroke {
            Stroke::Create(..) | Stroke::Rename(..) => return self.dependent(i, id, stroke),
            Stroke::Key(mut key) => {
                screen.bottom();
                if key.kind == KeyEventKind::Release
                    && let Some(held) = self.route.keys.get_mut(id)
                {
                    held.remove(&key.number);
                }
                let bytes = key.encode(modes);
                if key.kind == KeyEventKind::Press && !bytes.is_empty() && modes.keyboard & 2 != 0 {
                    key.kind = KeyEventKind::Release;
                    let release = key.encode(modes);
                    if !release.is_empty()
                        && self.forwarded.get(&key.number) == Some(&Destination::Pane(id.clone()))
                    {
                        self.route
                            .keys
                            .entry(id.clone())
                            .or_default()
                            .insert(key.number, release);
                    }
                }
                bytes
            }
            Stroke::Start => {
                if !modes.bracketed_paste {
                    return;
                }
                self.route.bracketed.insert(id.clone());
                *self.route.pending_open.entry(id.clone()).or_default() += 1;
                OPEN.to_vec()
            }
            Stroke::Text(text) => {
                if self.route.bracketed.contains(id) {
                    text.replace(['\x1b', '\u{9b}'], "").into_bytes()
                } else {
                    input::paste(&text, Modes::default())
                }
            }
            Stroke::End => {
                if !self.route.bracketed.remove(id) {
                    return;
                }
                CLOSE.to_vec()
            }
        };
        if bytes.is_empty() {
            return;
        }
        if !matches!(bytes.as_slice(), OPEN | CLOSE)
            && let Some((j, Request::Input(target, data))) = self.outbox.last_mut()
            && *j == i
            && target == id
            && !matches!(data.as_slice(), OPEN | CLOSE)
            && data.len() + bytes.len() <= 65536
        {
            data.extend(bytes);
        } else {
            self.outbox.push((i, Request::Input(id.clone(), bytes)));
        }
    }
}
