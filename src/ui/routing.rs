//! Bind commands and pane input to a concrete pane or a pending destination.
//! Resolve dependent actions in order after the destination has attached.
//! Never reinterpret queued keystrokes as commands in a different UI.
use super::*;

const OPEN: &[u8] = b"\x1b[200~";
const CLOSE: &[u8] = b"\x1b[201~";
const NATIVE_LIMIT: usize = 1024 * 1024 - 512;
const MAX_DESTINATIONS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Destination {
    Pending(u64),
    Pane(Id),
}

pub(super) enum Stroke {
    Then(u64, K),
    Rename(K, String),
    Key(input::Key),
    Start,
    Text(String),
    End,
    Abort,
}

#[derive(Default)]
struct Queue {
    bytes: usize,
    overflow: bool,
    // Commands after a creation/close depend on its first paint. Ordinary
    // switches to existing tabs still have independent input queues.
    first_paint: bool,
    strokes: Vec<(u64, Stroke)>,
}

// The RPC and the tree travel independently. Keep the first successor
// even if another tree (or explicit user navigation) races the reply.
struct PendingClose {
    origin: Id,
    target: Target,
    recent: Vec<Id>,
    acknowledged: bool,
    successor: Option<Option<Id>>,
}

#[derive(Default)]
pub(super) struct Routing {
    serial: u64,
    sequence: u64,
    destinations: HashMap<u64, usize>,
    closes: HashMap<u64, PendingClose>,
    pub(super) follow: Option<u64>,
    startup: Option<u64>,
    pub(super) discard_line: bool,
    held: HashMap<Destination, Queue>,
    pub(super) paste: Option<Destination>,
    native: HashMap<Id, String>,
    bracketed: HashSet<Id>,
    // Sending a marker and knowing that the peer accepted it are separate
    // events. Never infer the latter from a successful channel send.
    pending_open: HashMap<Id, usize>,
    acknowledged: HashSet<Id>,
    pub(super) uncertain: HashSet<Id>,
    pub(super) repair: HashSet<Id>,
    pub(super) blocked: HashSet<Id>,
    // The terminal may have changed modes before focus is lost. Capture
    // release encodings at press time, keyed by exact program incarnation.
    keys: HashMap<Id, HashMap<u32, Vec<u8>>>,
    releases: HashMap<Id, Vec<Request>>,
    pub(super) stale: HashMap<Id, String>,
}
impl Queue {
    fn incomplete_line(&self) -> bool {
        self.strokes
            .iter()
            .rev()
            .find_map(|(_, stroke)| match stroke {
                Stroke::Key(key) if key.kind != KeyEventKind::Release => {
                    Some(key.ui(false).code != K::Enter)
                }
                Stroke::Text(_) => Some(true),
                _ => None,
            })
            .unwrap_or(false)
    }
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
        let collecting = matches!(dst, Destination::Pane(id) if self.native.remove(id).is_some());
        if self.paste.as_ref() == Some(dst) {
            self.paste = None;
        }
        let Some(queue) = self.held.remove(dst) else {
            return collecting;
        };
        for (_, stroke) in queue.strokes {
            if let Stroke::Then(token, _) = stroke {
                self.destinations.remove(&token);
                self.discard(&Destination::Pending(token));
                if self.follow == Some(token) {
                    self.follow = None;
                }
            }
        }
        true
    }
    fn discard_pane(&mut self, id: &Id, focused: bool) -> bool {
        let dest = Destination::Pane(id.clone());
        if focused
            && self.follow.is_none()
            && self.held.get(&dest).is_some_and(Queue::incomplete_line)
        {
            self.discard_line = true;
        }
        self.discard(&dest)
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
        self.uncertain.remove(id);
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
        if uncertain {
            // An opening can reach the PTY even when its reply was lost.
            // Only the user can decide whether to inject a closing marker.
            self.uncertain.insert(id.clone());
        }
        active || uncertain
    }
}

impl App {
    pub(super) fn collecting_paste(&self) -> bool {
        !self.route.native.is_empty()
    }
    pub(super) fn uncertain_paste(&self) -> bool {
        self.focus
            .as_ref()
            .is_some_and(|id| self.route.uncertain.contains(id))
    }
    pub(super) fn resolve_paste(&mut self, close: bool) {
        let id = self.focus.clone().unwrap();
        self.route.uncertain.remove(&id);
        self.route.discard_line = false;
        if close {
            self.route.repair.insert(id);
        } else {
            self.notice("Resuming without a closing paste marker");
        }
        self.resolve_input(self.active);
    }
    pub fn paste_outstanding(&self) -> bool {
        !self.route.uncertain.is_empty()
            || !self.route.pending_open.is_empty()
            || !self.route.acknowledged.is_empty()
            || !self.route.repair.is_empty()
    }
    pub fn waiting_for_delivery(&self, i: usize) -> bool {
        let server = &self.servers[i];
        self.route.destinations.values().any(|&host| host == i)
            || self.route.outstanding().any(|id| {
                id.backend == server.host.id
                    && server.loaded
                    && !self.route.stale.contains_key(id)
                    && !self.route.uncertain.contains(id)
                    && !self.failed.contains_key(id)
            })
    }
    pub fn offline(&self, i: usize) -> bool {
        let server = &self.servers[i];
        matches!(
            server.connection,
            Connection::Disconnected(_) | Connection::Reconnecting
        ) || server.loaded
            && server.panes().any(|p| self.route.stale.contains_key(&p.id))
            && server
                .panes()
                .all(|p| p.id.exited || self.route.stale.contains_key(&p.id))
    }
    pub fn unsent_releases(&self) -> bool {
        !self.route.releases.is_empty()
    }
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
            if let Some(mut key) = queue
                .strokes
                .iter()
                .rev()
                .find_map(|(_, stroke)| match stroke {
                    Stroke::Key(k) if k.number == number && k.kind == KeyEventKind::Press => {
                        Some(k.clone())
                    }
                    _ => None,
                })
            {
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
    pub(super) fn reject_run(&mut self, reason: &str) {
        self.route.discard_line = true;
        self.notice(&format!("{reason} · input not sent · Return to resume"));
    }
    pub(super) fn begin_close(
        &mut self,
        target: &Target,
        session: Option<&Id>,
        expected: &HashSet<Id>,
    ) -> Option<u64> {
        let origin = self.focus.clone()?;
        let token = self.reserve_destination()?;
        self.closing.extend(expected.iter().cloned());
        self.route.closes.insert(
            token,
            PendingClose {
                origin,
                target: session
                    .cloned()
                    .map(Target::Session)
                    .unwrap_or_else(|| target.clone()),
                recent: self.position.recent.clone(),
                acknowledged: false,
                successor: None,
            },
        );
        Some(token)
    }
    pub(super) fn following_close(&self) -> bool {
        self.route
            .follow
            .is_some_and(|token| self.route.closes.contains_key(&token))
    }
    pub(super) fn closing_target(&self, i: usize, id: Option<&Id>) -> bool {
        self.route.closes.iter().any(|(token, close)| {
            self.route.destinations.get(token) == Some(&i)
                && close.successor.is_none()
                && (Some(&close.origin) == id
                    || matches!(&close.target,Target::Session(s) if Some(s) == id))
        })
    }
    pub(super) fn close_reply(&mut self, i: usize, token: u64, result: Result<(), String>) {
        if self.route.destinations.get(&token) != Some(&i) {
            return;
        }
        let Some(close) = self.route.closes.get_mut(&token) else {
            return;
        };
        if let Err(reason) = result {
            self.finish_close(i, token, Err(reason));
        } else {
            close.acknowledged = true;
            if let Some(next) = close.successor.take() {
                self.finish_close(i, token, Ok(next));
            }
        }
    }
    pub(super) fn close_tree(&mut self, i: usize, previous: &[Session], departed: Option<&Id>) {
        let server = &self.servers[i];
        let mut ready = Vec::new();
        for (&token, close) in &mut self.route.closes {
            if self.route.destinations.get(&token) != Some(&i)
                || close.successor.is_some()
                || close.target.terminals(&server.sessions).is_some()
            {
                continue;
            }
            let next = if departed == Some(&close.origin)
                || matches!(&close.target,Target::Session(s) if Some(s) == departed)
            {
                self.focus.clone()
            } else {
                server.fallback(previous, Some(&close.origin), &close.recent)
            };
            if close.acknowledged {
                ready.push((token, Ok(next)));
            } else {
                close.successor = Some(next);
            }
        }
        for (token, result) in ready {
            self.finish_close(i, token, result);
        }
    }
    fn finish_close(&mut self, i: usize, token: u64, result: Result<Option<Id>, String>) {
        let close = self.route.closes.remove(&token).unwrap();
        if let Some(ids) = close.target.terminals(&self.servers[i].sessions) {
            self.closing.retain(|id| !ids.contains(id));
        }
        if matches!(result, Ok(None)) && !self.route.held.contains_key(&Destination::Pending(token))
        {
            self.route.destinations.remove(&token);
            if self.route.follow == Some(token) {
                self.route.follow = None;
            }
            return;
        }
        let result = result.and_then(|id| id.ok_or_else(|| "No remaining pane".to_owned()));
        let dest = result
            .as_ref()
            .ok()
            .and_then(|id| self.servers.iter().position(|s| s.host.id == id.backend))
            .unwrap_or(i);
        self.route.destinations.insert(token, dest);
        self.resolve_destination(dest, token, result, true);
        if dest != i {
            self.resolve_input(dest);
        }
    }
    pub(super) fn reserve_destination(&mut self) -> Option<u64> {
        if self.route.destinations.len() >= MAX_DESTINATIONS {
            self.notice("Too many pending destinations");
            return None;
        }
        self.focus_guard = None;
        self.route.discard_line = false;
        self.route.serial += 1;
        let token = self.route.serial;
        self.route.destinations.insert(token, self.active);
        self.route.follow = Some(token);
        Some(token)
    }
    pub(super) fn pending_command(&mut self, key: K) -> bool {
        let destination = if let Some(token) = self.route.follow {
            Destination::Pending(token)
        } else if let Some(id) = &self.focus
            && self.route.held.contains_key(&Destination::Pane(id.clone()))
        {
            Destination::Pane(id.clone())
        } else {
            return false;
        };
        match key {
            key if matches!(key, K::Char('C' | 'c' | '%' | '"' | '|' | '-'))
                || Self::navigation(key)
                    && (self.route.follow.is_some()
                        || self
                            .route
                            .held
                            .get(&destination)
                            .is_some_and(|q| q.first_paint)) =>
            {
                if let Some(child) = self.reserve_destination() {
                    self.route_input(destination, Stroke::Then(child, key));
                }
            }
            K::Char(',' | '$' | 'r') => {
                let limits = self.servers[self.active].rename_limits;
                let limit = match key {
                    K::Char(',') => limits.tab,
                    K::Char('$') => limits.session,
                    _ => limits.pane,
                };
                self.overlay = Overlay::PendingRename(key, destination, Editor::pending(limit))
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
            if let Stroke::Then(token, _) = stroke {
                self.created(i, token, Err("Destination disappeared".to_owned()));
            } else {
                self.notice("Rename destination disappeared");
            }
            return;
        };
        match stroke {
            Stroke::Then(token, key) if self.route.destinations.contains_key(&token) => {
                if Self::navigation(key) {
                    let next = self.navigate(i, id, key).unwrap_or_else(|| id.clone());
                    self.created(i, token, Ok(next));
                    return;
                }
                let (cap, creation) = match key {
                    K::Char('C') => (Cap::CREATE_SESSION, Creation::Session),
                    K::Char('c') => (
                        Cap::CREATE_TAB,
                        Creation::Tab(session.id.clone(), Some(id.clone())),
                    ),
                    K::Char('%' | '|') => (Cap::SPLIT, Creation::Split(id.clone(), Axis::Columns)),
                    _ => (Cap::SPLIT, Creation::Split(id.clone(), Axis::Rows)),
                };
                if server.allows(id, cap)
                    && (cap != Cap::CREATE_TAB || server.allows(&session.id, cap))
                {
                    if cap == Cap::SPLIT {
                        self.zoomed.remove(&tab.id);
                    }
                    self.outbox.push((i, Request::Create(token, creation)));
                } else {
                    self.created(i, token, Err(server.restriction(cap).to_owned()));
                }
            }
            Stroke::Rename(key, name) => {
                let (cap, target) = match key {
                    K::Char(',') => (Cap::RENAME_TAB, Target::Tab(tab.id.clone())),
                    K::Char('$') => (Cap::RENAME_SESSION, Target::Session(session.id.clone())),
                    _ => (Cap::RENAME_PANE, Target::Pane(id.clone())),
                };
                let target_id = match &target {
                    Target::Session(id) | Target::Tab(id) | Target::Pane(id) => id,
                };
                if server.allows(id, cap) && server.allows(target_id, cap) {
                    let req = match target {
                        Target::Tab(tab) => {
                            Request::RenameTab(tab, name, HashSet::from([id.clone()]))
                        }
                        _ => Request::Rename(target, name),
                    };
                    self.outbox.push((i, req));
                } else {
                    self.notice(server.restriction(cap));
                }
            }
            _ => (),
        }
    }
    pub(super) fn create(&mut self, cap: Cap, creation: Creation) {
        if !self.supports(cap) {
            self.refused(cap);
            return;
        }
        let Some(token) = self.reserve_destination() else {
            return;
        };
        if cap == Cap::SPLIT
            && let Some(tab) = self.current().map(|(_, t)| t.id.clone())
        {
            self.zoomed.remove(&tab);
        }
        self.outbox
            .push((self.active, Request::Create(token, creation)));
    }
    pub(super) fn created(&mut self, i: usize, token: u64, result: Result<Id, String>) {
        self.resolve_destination(i, token, result, false);
    }
    fn resolve_destination(
        &mut self,
        i: usize,
        token: u64,
        result: Result<Id, String>,
        close: bool,
    ) {
        if self.route.destinations.get(&token) != Some(&i) {
            return;
        }
        self.route.destinations.remove(&token);
        let select = self.route.follow == Some(token);
        if select {
            self.route.follow = None;
        }
        let source = Destination::Pending(token);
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
                self.delivery_failed |= self.sending;
                let following = self.route.follow;
                let partial = self
                    .route
                    .held
                    .get(&source)
                    .is_none_or(Queue::incomplete_line);
                self.route.discard(&source);
                if self.route.follow.is_none()
                    && matches!(
                        self.overlay,
                        Overlay::PendingRename(..) | Overlay::Waiting(..)
                    )
                {
                    self.cancel_overlay("Destination unavailable");
                }
                self.forwarded.retain(|_, owner| *owner != source);
                let operation = if close { "Close" } else { "Creation" };
                let message = format!("{operation} failed · input not sent · {reason}");
                if select && (partial || close) || following != self.route.follow {
                    self.route.discard_line = true;
                }
                self.notice(&message);
                return;
            }
        };
        let target = Destination::Pane(id.clone());
        if self.route.paste.as_ref() == Some(&source) {
            self.route.paste = Some(target.clone());
        }
        // A detach immediately following a creation must still wait for
        // the new incarnation's first attachment, even without a keystroke.
        if !id.exited && server.locate(&id).is_some() && !self.ready.contains(&id) {
            self.route
                .held
                .entry(source.clone())
                .or_default()
                .first_paint = true;
        }
        if let Some(next) = self.route.held.remove(&source) {
            let queue = self.route.held.entry(target).or_default();
            queue.first_paint |= next.first_paint;
            queue.bytes += next.bytes;
            queue.overflow |= next.overflow
                || queue.bytes > INPUT_BYTES
                || queue.strokes.len() + next.strokes.len() > INPUT_REQUESTS;
            // Switch can select the eventual successor before the close
            // reply. Merge its newer input in original keystroke order.
            let merge = !queue.strokes.is_empty();
            queue.strokes.extend(next.strokes);
            if merge {
                queue.strokes.sort_unstable_by_key(|(seq, _)| *seq);
            }
        }
        // Intermediate panes have a logical focus even when no frame
        // is displayed between two queued navigation commands.
        if let Some((_, tab)) = server.locate(&id)
            && self.route.follow.is_some()
        {
            let tab_id = tab.id.clone();
            self.tab_history.insert(tab_id.clone(), id.clone());
            if let Some(tab) = self.servers[i]
                .sessions
                .iter_mut()
                .flat_map(|s| &mut s.tabs)
                .find(|t| t.id == tab_id)
            {
                tab.focused = Some(id.clone());
            }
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
            .destinations
            .iter()
            .filter_map(|(&token, &server)| (server == i).then_some(token))
            .collect();
        for token in tokens {
            let startup = self.route.startup == Some(token);
            if startup {
                self.route.startup = None;
            }
            let closing = self.route.closes.remove(&token).is_some();
            self.route.destinations.remove(&token);
            if self.route.follow == Some(token) {
                self.route.discard_line |= closing
                    || self
                        .route
                        .held
                        .get(&Destination::Pending(token))
                        .map_or(!startup, Queue::incomplete_line);
                self.route.follow = None;
            }
            lost |= self.route.discard(&Destination::Pending(token));
        }
        for p in self.servers[i].panes() {
            interrupted |= self.route.interrupt(&p.id);
            self.route.stale.remove(&p.id);
            lost |= self
                .route
                .discard_pane(&p.id, self.focus.as_ref() == Some(&p.id));
        }
        self.delivery_failed |= self.sending && (interrupted || lost);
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
            let lost = self
                .route
                .discard_pane(&id, self.focus.as_ref() == Some(&id));
            self.delivery_failed |= self.sending && (interrupted || lost);
            if interrupted {
                self.notice("Stale pane · paste may be incomplete");
            } else if lost {
                self.notice("Stale pane · queued input not sent");
            }
        } else {
            self.route.stale.remove(&id);
        }
    }
    pub(super) fn startup_ready(&mut self, i: usize) {
        if let Some(token) = self.route.startup
            && i == self.active
            && self.servers[i].loaded
        {
            self.route.startup = None;
            let result = self
                .focus
                .clone()
                .filter(|id| self.servers[i].locate(id).is_some())
                .ok_or_else(|| "No active pane".to_string());
            if result.is_err() {
                self.route.discard_line = self
                    .route
                    .held
                    .get(&Destination::Pending(token))
                    .is_some_and(Queue::incomplete_line);
            }
            if self.route.follow == Some(token) {
                self.route.follow = None;
            }
            self.created(i, token, result);
        }
    }
    pub(super) fn destination(&mut self) -> Option<Destination> {
        if let Some(token) = self.route.follow {
            return Some(Destination::Pending(token));
        }
        if let Some(id) = &self.focus {
            return Some(Destination::Pane(id.clone()));
        }
        if self.initial_selection
            && self.servers.len() == 1
            && !self.servers[0].loaded
            && matches!(
                self.servers[0].connection,
                Connection::Connecting | Connection::Connected
            )
            && let Some(token) = self.reserve_destination()
        {
            self.route.startup = Some(token);
            return Some(Destination::Pending(token));
        }
        if self.initial_selection {
            self.route.discard_line = true;
            self.notice("No active pane · ignoring this line until Return");
        } else {
            self.notice("No active pane");
        }
        None
    }
    fn check_input(&self, i: usize, id: &Id) -> Result<bool, String> {
        let server = &self.servers[i];

        if self.route.uncertain.contains(id) {
            return Err("Paste may be unfinished · input not sent".into());
        }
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
        // A pending close can resolve to this pane. Do not let direct
        // typing overtake earlier input until we know its destination.
        let preceding = self.route.closes.iter().any(|(token, close)| {
            let possible = match &close.successor {
                None => self.route.destinations.get(token) == Some(&i),
                Some(next) => next.as_ref() == Some(id),
            };
            possible && self.route.held.contains_key(&Destination::Pending(*token))
        });
        Ok(!preceding
            && !self.route.blocked.contains(id)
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
                    self.delivery_failed |= self.sending;
                    self.route.discard(&dest);
                    if let Stroke::Then(token, _) = stroke {
                        self.created(i, token, Err(reason));
                        return;
                    }
                    if self.focus_guard.is_none()
                        && self.focus.as_ref() == Some(id)
                        && self.route.follow.is_none()
                        && (matches!(stroke, Stroke::Start)
                            || matches!(&stroke,Stroke::Key(k)
                        if k.kind!=KeyEventKind::Release && !k.modifier_only() && k.ui(false).code!=K::Enter))
                    {
                        self.route.discard_line = true;
                    }
                    self.notice(&reason);
                    return;
                }
            }
        }
        let cost = std::mem::size_of::<(u64, Stroke)>()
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
            if let Stroke::Then(token, _) = stroke {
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
            if let Stroke::Then(token, _) = stroke {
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
        self.route.sequence += 1;
        queue.strokes.push((self.route.sequence, stroke));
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
            self.route.acknowledged.insert(id.clone());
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
        // A queued navigation can resolve to a pane already ready in
        // this same event. Drain its continuation before the next tty read.
        while let Some(id) = self.route.held.keys().find_map(|dest| {
            let Destination::Pane(id) = dest else {
                return None;
            };
            (id.backend == self.servers[i].host.id && !matches!(self.check_input(i, id), Ok(false)))
                .then(|| id.clone())
        }) {
            let dest = Destination::Pane(id.clone());
            match self.check_input(i, &id) {
                Ok(true) => {
                    let Some(queue) = self.route.held.remove(&dest) else {
                        continue;
                    };
                    if queue.overflow {
                        self.route.held.insert(dest.clone(), queue);
                        self.route.discard(&dest);
                        self.delivery_failed |= self.sending;
                        self.notice("Input queue full · queued input not sent");
                        continue;
                    }
                    for (_, stroke) in queue.strokes {
                        self.deliver(i, &id, stroke);
                    }
                }
                Ok(false) => (),
                Err(reason) => {
                    self.delivery_failed |= self.sending;
                    self.route
                        .discard_pane(&id, self.focus.as_ref() == Some(&id));
                    self.notice(&format!("Input not sent · {reason}"));
                }
            }
        }
        if i == self.active
            && let Overlay::PendingRename(key, Destination::Pane(id), field) = &mut self.overlay
            && !field.touched
            && !field.selected
            && let Some((s, t)) = self.servers[i].locate(id)
        {
            let name = match key {
                K::Char(',') => Some(t.title.as_str()),
                K::Char('$') => Some(s.title.as_str()),
                _ => t
                    .root
                    .panes()
                    .into_iter()
                    .find(|p| p.id == *id)
                    .map(|p| p.title.as_str()),
            };
            if let Some(name) = name {
                let limits = self.servers[i].rename_limits;
                let limit = match key {
                    K::Char(',') => limits.tab,
                    K::Char('$') => limits.session,
                    _ => limits.pane,
                };
                *field = Editor::select(name, limit);
            }
        }
        if let Overlay::Waiting(_, Destination::Pending(token))
        | Overlay::PendingRename(_, Destination::Pending(token), _) = &self.overlay
            && !self.route.destinations.contains_key(token)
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
    // If the whole bracketed paste is still local, send it in a single
    // stream frame. Only a start already flushed needs a separate ACK and
    // the recovery prompt in case of interruption.
    fn join_paste(&mut self, id: &Id) -> bool {
        let Some(count) = self.route.pending_open.get_mut(id) else {
            return false;
        };
        let [
            ..,
            (_, Request::Input(start, open)),
            (_, Request::Input(target, body)),
        ] = self.outbox.as_mut_slice()
        else {
            return false;
        };
        if start != id
            || target != id
            || open != OPEN
            || body.len() + OPEN.len() + CLOSE.len() > 65536
        {
            return false;
        }
        open.append(body);
        open.extend_from_slice(CLOSE);
        self.outbox.pop();
        *count -= 1;
        if *count == 0 {
            self.route.pending_open.remove(id);
        }
        true
    }
    fn refuse_paste(&mut self) {
        self.delivery_failed |= self.sending;
        self.notice("Paste exceeds Rex limit (about 1 MB encoded) · nothing pasted");
    }
    fn deliver(&mut self, i: usize, id: &Id, stroke: Stroke) {
        if self.servers[i].native_paste {
            match stroke {
                Stroke::Start => {
                    self.route.native.insert(id.clone(), String::new());
                    return;
                }
                Stroke::Text(chunk) => {
                    if let Some(text) = self.route.native.get_mut(id) {
                        if text.len() + chunk.len() <= NATIVE_LIMIT {
                            text.push_str(&chunk);
                        } else {
                            self.route.native.remove(id);
                            self.refuse_paste();
                        }
                    }
                    return;
                }
                Stroke::End => {
                    if let Some(text) = self.route.native.remove(id) {
                        // Include JSON escaping. Reserve space for Rex's
                        // envelope, session and block UUIDs and request ID.
                        // The client also checks the actual negotiated limit.
                        if serde_json::to_vec(&text).unwrap().len() > NATIVE_LIMIT {
                            self.refuse_paste();
                        } else if !text.is_empty() {
                            self.screens.get_mut(id).unwrap().bottom();
                            self.outbox.push((i, Request::Paste(id.clone(), text)));
                        }
                    }
                    return;
                }
                Stroke::Abort => {
                    self.route.native.remove(id);
                    self.delivery_failed = true;
                    self.notice("Interrupted paste · nothing pasted");
                    return;
                }
                _ => {}
            }
        }
        let screen = self.screens.get(id).unwrap();
        let modes = screen.modes();
        let scroll = match &stroke {
            Stroke::Key(k) => !k.modifier_only() && k.kind != KeyEventKind::Release,
            Stroke::Text(_) => true,
            _ => false,
        };
        let bytes = match stroke {
            Stroke::Then(..) | Stroke::Rename(..) => return self.dependent(i, id, stroke),
            Stroke::Key(mut key) => {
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
            Stroke::End | Stroke::Abort => {
                if !self.route.bracketed.remove(id) || self.join_paste(id) {
                    return;
                }
                CLOSE.to_vec()
            }
        };
        if bytes.is_empty() {
            return;
        }
        if scroll {
            self.screens.get_mut(id).unwrap().bottom();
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
