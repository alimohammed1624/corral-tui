//! Restore exact identities only. Neither server metadata nor terminal text
//! belongs in this file, and a missing or stale file must never prevent startup.
use super::*;
use serde::{Deserialize, Serialize};
use std::{fs, io::Read, os::unix::fs::OpenOptionsExt, path::PathBuf};

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Key {
    local: String,
    incarnation: Option<(u64, Option<u32>)>,
    exited: bool,
}
impl From<&Id> for Key {
    fn from(id: &Id) -> Self {
        Self {
            local: id.local.clone(),
            incarnation: id.incarnation,
            exited: id.exited,
        }
    }
}
#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Saved {
    connection: String,
    kind: String,
    session: Key,
    tab: Option<Key>,
    pane: Option<Key>,
    #[serde(default)]
    zoomed: bool,
}
impl Saved {
    fn find(&self, server: &Server) -> Option<Id> {
        // A pane can move without changing identity. Its previous parent
        // is only a fallback if the exact incarnation is no longer present.
        if let Some(pane) = &self.pane
            && let Some(p) = server.panes().find(|p| Key::from(&p.id) == *pane)
        {
            return Some(p.id.clone());
        }
        let session = server
            .sessions
            .iter()
            .find(|s| Key::from(&s.id) == self.session)?;
        let tab = session
            .tabs
            .iter()
            .find(|t| self.tab.as_ref() == Some(&Key::from(&t.id)));
        let Some(tab) = tab else {
            return session.tabs.first().and_then(tab_focus);
        };
        tab_focus(tab)
    }
}

#[derive(Default)]
pub(super) struct PositionState {
    // Newest first across all connections. IDs carry their namespace.
    pub(super) recent: Vec<Id>,
    saved: Option<Saved>,
    kinds: Vec<String>,
    dir: Option<PathBuf>,
    deadline: Option<Instant>,
    checkpoint: Option<Instant>,
    acted: bool,
    restore_by: Option<Instant>,
    pub(super) user_position: bool,
}
const FILE: &str = "position.json";
const MAX: u64 = 16384;

impl App {
    pub fn restore_position(&mut self, dir: PathBuf, specs: &[String]) {
        if self.local_demo {
            return;
        }
        self.position.kinds = specs
            .iter()
            .map(|s| s.split_once('=').map_or(s.as_str(), |(_, k)| k).to_owned())
            .collect();
        self.position.saved = (|| {
            let file = fs::File::options()
                .read(true)
                .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW)
                .open(dir.join(FILE))
                .ok()?;
            let meta = file.metadata().ok()?;
            if !meta.is_file() || meta.len() > MAX {
                return None;
            }
            serde_json::from_reader::<_, Saved>(file.take(MAX)).ok()
        })();
        self.position.dir = Some(dir);
        self.position.checkpoint = Some(Instant::now() + Duration::from_secs(15));
        if let Some(i) = self.saved_server() {
            self.active = i;
            self.position.restore_by = Some(Instant::now() + Duration::from_secs(10));
        }
    }
    fn restore_zoom(&mut self, i: usize, id: &Id) {
        if let Some(saved) = &self.position.saved
            && saved.zoomed
            && let Some((_, tab)) = self.servers[i].locate(id)
            && matches!(tab.root, Layout::Split { .. })
            && (saved.pane.as_ref() == Some(&Key::from(id))
                || saved.tab.as_ref() == Some(&Key::from(&tab.id)))
        {
            self.zoomed.insert(tab.id.clone());
        }
    }
    fn saved_server(&self) -> Option<usize> {
        let saved = self.position.saved.as_ref()?;
        self.servers
            .iter()
            .zip(&self.position.kinds)
            .position(|(server, kind)| server.host.id == saved.connection && kind == &saved.kind)
    }
    pub fn save_position(&mut self) {
        if self.local_demo
            || self.initial_selection
            || self.focus.as_ref().is_some_and(|id| id.restore)
            || (!self.position.user_position && self.position.saved.is_some())
        {
            return;
        }
        let Some(dir) = &self.position.dir else {
            return;
        };
        let Some(session) = self.selected_session() else {
            return;
        };
        let Some(kind) = self.position.kinds.get(self.active) else {
            return;
        };
        let tab = self.current().map(|(_, t)| Key::from(&t.id));
        let saved = Saved {
            connection: self.servers[self.active].host.id.clone(),
            kind: kind.clone(),
            session: Key::from(&session.id),
            pane: tab.as_ref().and(self.focus.as_ref()).map(Key::from),
            tab,
            zoomed: self.zoomed(),
        };
        if fs::create_dir_all(dir).is_err() {
            return;
        }
        let Ok(mut file) = tempfile::NamedTempFile::new_in(dir) else {
            return;
        };
        if serde_json::to_writer(file.as_file_mut(), &saved).is_ok()
            && file.as_file().metadata().is_ok_and(|m| m.len() <= MAX)
        {
            if self.position.user_position {
                let _ = file.persist(dir.join(FILE));
            } else {
                // A passive first visit may create a preference, but must
                // never replace one written by another client.
                let _ = file.persist_noclobber(dir.join(FILE));
            }
        }
    }
    pub(super) fn position_tick(&mut self) {
        self.choose_initial(false);
        if self
            .position
            .checkpoint
            .is_some_and(|at| Instant::now() >= at)
        {
            self.position.checkpoint = Some(Instant::now() + Duration::from_secs(15));
            self.save_position();
        }
    }
    // Wait only when a higher-priority candidate is still connecting.
    // A keystroke commits the current choice immediately. Never jump back.
    pub(super) fn choose_initial(&mut self, acted: bool) {
        if acted {
            self.position.restore_by = None;
        }
        if !self.initial_selection {
            if let Some(deadline) = self.position.restore_by {
                if Instant::now() >= deadline {
                    self.position.restore_by = None;
                } else if let Some(i) = self.saved_server()
                    && self.servers[i].loaded
                    && let Some(id) = self
                        .position
                        .saved
                        .as_ref()
                        .and_then(|s| s.find(&self.servers[i]))
                {
                    self.position.restore_by = None;
                    self.restore_zoom(i, &id);
                    self.set_selection(i, Some(id), false);
                    self.dirty = true;
                }
            }
            return;
        }
        let loaded = |s: &Server| s.loaded && matches!(s.connection, Connection::Connected);
        let pending = |s: &Server| {
            !s.loaded && matches!(s.connection, Connection::Connecting | Connection::Connected)
        };
        let saved = self.saved_server();
        let live = self
            .servers
            .iter()
            .position(|s| loaded(s) && s.panes().next().is_some());
        let first = live
            .or_else(|| {
                self.servers
                    .iter()
                    .position(|s| loaded(s) && !s.sessions.is_empty())
            })
            .or_else(|| self.servers.iter().position(loaded));
        let Some(first) = first else {
            self.position.acted |= acted;
            return;
        };
        let restored = saved
            .filter(|&i| loaded(&self.servers[i]))
            .and_then(|i| Some((i, self.position.saved.as_ref()?.find(&self.servers[i])?)));
        let wait = restored.is_none()
            && (saved.is_some_and(|i| pending(&self.servers[i]))
                || self.servers[..first].iter().any(pending)
                || live.is_none() && self.servers.iter().any(pending));
        if !acted
            && wait
            && Instant::now()
                < *self
                    .position
                    .deadline
                    .get_or_insert_with(|| Instant::now() + Duration::from_millis(250))
        {
            return;
        }
        let (i, target) = if let Some((i, id)) = restored {
            self.restore_zoom(i, &id);
            (i, Some(id))
        } else {
            let i = if self.position.acted
                && loaded(&self.servers[self.active])
                && self.servers[self.active].panes().next().is_some()
            {
                self.active
            } else {
                first
            };
            let server = &self.servers[i];
            let target = server
                .preferred
                .clone()
                .filter(|id| server.locate(id).is_some())
                .or_else(|| {
                    server
                        .sessions
                        .iter()
                        .flat_map(|s| &s.tabs)
                        .find_map(tab_focus)
                })
                .or_else(|| server.sessions.first().map(session_focus));
            (i, target)
        };
        if saved.is_some_and(|i| loaded(&self.servers[i])) {
            self.position.restore_by = None;
        }
        // An empty screen is provisional while a slower server connects.
        // Commit it on user action, just like any other startup choice.
        if self.active != i || self.focus != target {
            self.set_selection(i, target, false);
            self.dirty = true;
        }
        self.initial_selection = !acted && live.is_none() && self.servers.iter().any(pending);
    }
}

impl Server {
    /// Match the last visit at each level. With no history use the
    /// neighbouring item at the removed item's position, then the one before.
    pub(super) fn fallback(
        &self,
        old: &[Session],
        focus: Option<&Id>,
        recent: &[Id],
    ) -> Option<Id> {
        let si = old
            .iter()
            .position(|s| {
                Some(&s.id) == focus
                    || s.tabs
                        .iter()
                        .any(|t| t.root.panes().iter().any(|p| Some(&p.id) == focus))
            })
            .unwrap_or(0);
        if let Some(before) = old.get(si)
            && let Some(s) = self.sessions.iter().find(|s| s.id == before.id)
        {
            let ti = before
                .tabs
                .iter()
                .position(|t| t.root.panes().iter().any(|p| Some(&p.id) == focus))
                .unwrap_or(0);
            if let Some(prev) = before.tabs.get(ti)
                && let Some(t) = s.tabs.iter().find(|t| t.id == prev.id)
            {
                let panes = t.root.panes();
                let pi = prev
                    .root
                    .panes()
                    .iter()
                    .position(|p| Some(&p.id) == focus)
                    .unwrap_or(0);
                if let Some(p) = recent.iter().find(|id| panes.iter().any(|p| p.id == **id)) {
                    return Some(p.clone());
                }
                return panes
                    .get(pi.min(panes.len().saturating_sub(1)))
                    .map(|p| p.id.clone());
            }
            if let Some(p) = recent.iter().find(|id| {
                s.tabs
                    .iter()
                    .any(|t| t.root.panes().iter().any(|p| p.id == **id))
            }) {
                return Some(p.clone());
            }
            return s
                .tabs
                .get(ti.min(s.tabs.len().saturating_sub(1)))
                .and_then(tab_focus)
                .or_else(|| Some(s.id.clone()));
        }
        recent
            .iter()
            .find(|id| {
                self.locate(id).is_some()
                    || self
                        .sessions
                        .iter()
                        .any(|s| s.tabs.is_empty() && s.id == **id)
            })
            .cloned()
            .or_else(|| {
                self.sessions
                    .get(si.min(self.sessions.len().saturating_sub(1)))
                    .map(session_focus)
            })
    }
}
