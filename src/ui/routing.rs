//! Claim UI commands immediately. Only pane input waits for creation and
//! replay, without interpreting those keystrokes again in a different UI.
use super::*;

const OPEN: &[u8] = b"\x1b[200~";
const CLOSE: &[u8] = b"\x1b[201~";
const MAX_DESTINATIONS: usize = 32;
const QUEUE_BYTES: usize = 4 << 20;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Destination {
    Creating(u64),
    Pane(Id),
}

pub(super) enum Stroke {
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
    pub(super) stale: HashMap<Id, String>,
}
impl Routing {
    pub(super) fn pinned(&self, id: &Id) -> bool {
        self.held.contains_key(&Destination::Pane(id.clone()))
            || self.paste.as_ref() == Some(&Destination::Pane(id.clone()))
    }
    pub(super) fn outstanding(&self) -> impl Iterator<Item = &Id> {
        self.held.keys().filter_map(|dest| match dest {
            Destination::Pane(id) => Some(id),
            _ => None,
        })
    }
    fn discard(&mut self, dst: &Destination) -> bool {
        if self.paste.as_ref() == Some(dst) {
            self.paste = None;
        }
        self.held.remove(dst).is_some()
    }
    pub(super) fn removed(&mut self, id: &Id) -> bool {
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

    pub(super) fn create(&mut self, cap: Cap, creation: Creation) {
        if !self.supports(cap) {
            self.unavailable("Unavailable on this backend");
            return;
        }
        if self.route.creations.len() >= MAX_DESTINATIONS {
            self.notice("Too many pending creations");
            return;
        }
        self.route.serial += 1;
        let token = self.route.serial;
        self.route.creations.insert(token, self.active);
        self.route.follow = Some(token);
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
        if select && i == self.active && matches!(self.overlay, Overlay::None) {
            self.select(i, Some(id.clone()));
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
            if self.capture.as_ref().is_some_and(|c| c.id == id) {
                self.capture = None;
            }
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
        Ok(self.ready.contains(id) && !self.hidden.contains(id) && !self.route.repair.contains(id))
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
                    self.notice(&reason);
                    return;
                }
            }
        }
        let cost = std::mem::size_of::<Stroke>()
            + match &stroke {
                Stroke::Text(s) => s.len(),
                Stroke::Key(k) => k.text.len(),
                _ => 0,
            };
        if self
            .route
            .held
            .get(&dest)
            .is_some_and(|queue| queue.overflow)
        {
            return;
        }
        if self.route.held.values().map(|q| q.bytes).sum::<usize>() + cost > QUEUE_BYTES
            || (!self.route.held.contains_key(&dest) && self.route.held.len() >= MAX_DESTINATIONS)
        {
            self.route.discard(&dest);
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
        let pending: Vec<_> = self
            .route
            .outstanding()
            .filter(|id| id.backend == self.servers[i].host.id)
            .cloned()
            .collect();
        for id in pending {
            let dest = Destination::Pane(id.clone());
            match self.check_input(i, &id) {
                Ok(true) => {
                    let queue = self.route.held.remove(&dest).unwrap();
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
    }
    fn deliver(&mut self, i: usize, id: &Id, stroke: Stroke) {
        let screen = self.screens.get_mut(id).unwrap();
        let modes = screen.modes();
        let bytes = match stroke {
            Stroke::Key(key) => {
                screen.bottom();
                key.encode(modes)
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
