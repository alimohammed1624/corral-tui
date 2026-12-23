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
}
impl Saved {
    fn find(&self, server: &Server) -> Option<Id> {
        let session = server
            .sessions
            .iter()
            .find(|s| Key::from(&s.id) == self.session)?;
        let tab = session
            .tabs
            .iter()
            .find(|t| self.tab.as_ref() == Some(&Key::from(&t.id)));
        let Some(tab) = tab else {
            return Some(session_focus(session));
        };
        tab.root
            .panes()
            .into_iter()
            .find(|p| self.pane.as_ref() == Some(&Key::from(&p.id)))
            .map(|p| p.id.clone())
            .or_else(|| tab_focus(tab))
    }
}

#[derive(Default)]
pub(super) struct PositionState {
    saved: Option<Saved>,
    kinds: Vec<String>,
    dir: Option<PathBuf>,
    deadline: Option<Instant>,
    checkpoint: Option<Instant>,
    acted: bool,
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
        if self.local_demo || self.initial_selection {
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
            let _ = file.persist(dir.join(FILE));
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
        if !self.initial_selection {
            return;
        }
        let loaded = |s: &Server| s.loaded && matches!(s.connection, Connection::Connected);
        let pending = |s: &Server| {
            !s.loaded && matches!(s.connection, Connection::Connecting | Connection::Connected)
        };
        let saved = self.saved_server();
        let first = self
            .servers
            .iter()
            .position(|s| loaded(s) && !s.sessions.is_empty())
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
                || self.servers[first].sessions.is_empty() && self.servers.iter().any(pending));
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
            (i, Some(id))
        } else {
            let i = if self.position.acted && loaded(&self.servers[self.active]) {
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
        self.initial_selection = false;
        self.set_selection(i, target, false);
        self.dirty = true;
    }
}

impl Server {
    /// Match the last visit at each level. With no history use the
    /// neighbouring item at the removed item's position, then the one before.
    pub(super) fn fallback(&self, old: &[Session], focus: Option<&Id>) -> Option<Id> {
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
                if let Some(p) = self
                    .recent
                    .iter()
                    .find(|id| panes.iter().any(|p| p.id == **id))
                {
                    return Some(p.clone());
                }
                return panes
                    .get(pi.min(panes.len().saturating_sub(1)))
                    .map(|p| p.id.clone());
            }
            if let Some(p) = self.recent.iter().find(|id| {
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
        self.recent.first().cloned().or_else(|| {
            self.sessions
                .get(si.min(self.sessions.len().saturating_sub(1)))
                .map(session_focus)
        })
    }
}
