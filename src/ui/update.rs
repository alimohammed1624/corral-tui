//! The release check never opens a modal. Only the prefix command takes input.
use super::*;
use crate::update::{self as releases, CURRENT, Cache};
use ratatui::style::Style;
use semver::Version;
use std::path::PathBuf;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

enum Event {
    Cached(Cache),
    Checked(Option<Cache>),
    Installed(Result<(Version, PathBuf), String>),
    SkipFailed,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Installing,
    Restart(PathBuf),
    Failed(String),
}

pub(super) struct Updates {
    dir: PathBuf,
    tx: UnboundedSender<Event>,
    rx: UnboundedReceiver<Event>,
    latest: Option<Version>,
    phase: Phase,
    checking: bool,
    unreachable: bool,
    next: Instant,
    notice: Option<String>,
}

impl Updates {
    fn poll(&mut self, prefix: char) -> bool {
        if Instant::now() >= self.next && !self.checking {
            self.checking = true;
            self.next = Instant::now() + Duration::from_secs(86400);
            let (tx, dir) = (self.tx.clone(), self.dir.clone());
            tokio::spawn(async move {
                let _ = tx.send(Event::Cached(Cache::load(&dir)));
                let result = releases::check(Some(&dir)).await.ok();
                let _ = tx.send(Event::Checked(result));
            });
        }
        let mut changed = false;
        while let Ok(event) = self.rx.try_recv() {
            changed = true;
            match event {
                Event::Installed(Ok((version, path))) => {
                    self.latest = Some(version);
                    self.phase = Phase::Restart(path);
                    self.notice = Some(format!("Update installed · Ctrl-{prefix} U to restart"));
                }
                Event::Installed(Err(e)) => {
                    self.phase = Phase::Failed(e);
                    self.notice = Some(format!("Update failed · Ctrl-{prefix} U for details"));
                }
                Event::SkipFailed => self.notice = Some("Skipped for this run only".into()),
                Event::Checked(cache) => {
                    self.checking = false;
                    self.unreachable = cache.is_none();
                    if let Some(cache) = cache {
                        self.observe(cache, prefix);
                    }
                }
                Event::Cached(cache) => self.observe(cache, prefix),
            }
        }
        changed
    }

    fn observe(&mut self, cache: Cache, prefix: char) {
        if matches!(self.phase, Phase::Idle)
            && let Some(v) = cache.latest.filter(releases::newer)
            && self
                .latest
                .as_ref()
                .is_none_or(|old| old.cmp_precedence(&v).is_lt())
        {
            self.notice = (cache.skipped.as_ref() != Some(&v))
                .then(|| format!("corral {v} is available (you have {CURRENT}) · Ctrl-{prefix} U"));
            self.latest = Some(v);
        }
    }

    pub(super) fn badge(&self, width: u16) -> String {
        let Some(v) = &self.latest else {
            return String::new();
        };
        let arrow = if matches!(self.phase, Phase::Restart(_)) {
            "↻"
        } else {
            "↑"
        };
        let text = format!(" {arrow} v{v} ");
        if text.chars().count() * 2 < width as usize {
            text
        } else {
            format!(" {arrow} ")
        }
    }
}

impl App {
    pub fn enable_updates(&mut self, dir: PathBuf) {
        let (tx, rx) = unbounded_channel();
        self.updates = Some(Updates {
            dir,
            tx,
            rx,
            latest: None,
            phase: Phase::Idle,
            checking: false,
            unreachable: false,
            next: Instant::now(),
            notice: None,
        });
    }

    // Called after drawing so the first request cannot precede the first frame.
    pub fn poll_updates(&mut self) {
        let Some(state) = &mut self.updates else {
            return;
        };
        if state.poll(self.prefix) {
            self.dirty = true;
            if matches!(self.overlay, Overlay::Update) {
                self.presented = false;
                state.notice = None;
            }
        }
        if self.foreground
            && !self.pending
            && self.message.is_none()
            && matches!(self.overlay, Overlay::None)
            && let Some(message) = state.notice.take()
        {
            self.notice(&message);
        }
    }

    pub(super) fn popup_width(&self) -> u16 {
        if matches!(self.overlay, Overlay::Update) {
            if self
                .updates
                .as_ref()
                .is_some_and(|s| matches!(s.phase, Phase::Failed(_)))
            {
                return releases::INSTALL.len() as u16 + 4;
            }
            if !releases::release() {
                return releases::CARGO.len() as u16 + 4;
            }
        }
        62
    }

    pub(super) fn update_key(&mut self, key: KeyEvent) {
        let Some(state) = &mut self.updates else {
            return;
        };
        if !key.modifiers.is_empty() {
            return;
        }
        if key.code == K::Esc {
            if matches!(state.phase, Phase::Failed(_)) {
                state.phase = Phase::Idle;
            }
            self.overlay = Overlay::None;
            return;
        }
        if !self.presented {
            return;
        }
        let Some(version) = state.latest.clone() else {
            return;
        };
        let tx = state.tx.clone();
        match (&state.phase, key.code) {
            (Phase::Idle | Phase::Restart(_), K::Char('l')) => self.overlay = Overlay::None,
            (Phase::Idle, K::Char('s')) => {
                let dir = state.dir.clone();
                self.overlay = Overlay::None;
                tokio::spawn(async move {
                    if Cache::skip(&dir, version).is_err() {
                        let _ = tx.send(Event::SkipFailed);
                    }
                });
            }
            (Phase::Idle, K::Char('u')) if releases::release() => {
                state.phase = Phase::Installing;
                self.presented = false;
                tokio::spawn(async move {
                    let result = async {
                        let exe = releases::executable()?;
                        let installed = releases::install(&exe, &version).await?;
                        anyhow::Ok((installed, exe))
                    }
                    .await;
                    let _ = tx.send(Event::Installed(result.map_err(|e| e.to_string())));
                });
            }
            (Phase::Restart(path), K::Char('r')) => {
                self.restart = Some(path.clone());
                self.quit = true;
            }
            _ => {}
        }
    }

    pub(super) fn update_box(&self) -> (String, Vec<(String, Style)>, usize) {
        let state = self.updates.as_ref().unwrap();
        let normal = Style::default();
        let action = normal.cyan().bold();
        let mut lines = Vec::new();
        if state.unreachable && matches!(state.phase, Phase::Idle) {
            lines.push((
                "Could not reach GitHub · update check failed".into(),
                normal.yellow(),
            ));
        }
        match (&state.phase, &state.latest) {
            (Phase::Installing, _) => lines.push(("Downloading and verifying…".into(), normal)),
            (Phase::Failed(reason), _) => {
                lines.push((reason.clone(), normal.yellow()));
                lines.push((releases::INSTALL.into(), normal));
            }
            (Phase::Restart(_), Some(v)) => {
                lines.push((format!("Installed corral {v}"), normal));
                lines.push((
                    if self.local_demo {
                        "Restart closes demo shells"
                    } else {
                        "Server terminals keep running"
                    }
                    .into(),
                    normal,
                ));
                lines.push(("r  Restart now    l  Later".into(), action));
            }
            (_, None) if state.checking => lines.push(("Checking for updates…".into(), normal)),
            (_, None) if state.unreachable => {}
            (_, None) => lines.push((format!("No update found · corral {CURRENT}"), normal)),
            (_, Some(v)) => {
                lines.push((format!("corral {CURRENT} → {v}"), normal));
                if releases::release() {
                    lines.push(("u  Update now".into(), action));
                } else {
                    lines.push((
                        "Update this source build with Cargo".into(),
                        normal.yellow(),
                    ));
                    lines.push((releases::CARGO.into(), normal));
                }
                lines.push(("l  Later    s  Skip this version".into(), normal));
            }
        }
        ("Update · Esc back".into(), lines, 0)
    }
}

#[test]
fn failed_check_is_distinct_from_a_successful_check_with_no_update() {
    let mut app = App::new(vec![], 'b', 24);
    app.enable_updates(PathBuf::new());
    for cache in [None, Some(Cache::default())] {
        let failure = cache.is_none();
        let state = app.updates.as_mut().unwrap();
        state.checking = true; // Deliver a simulated reply without launching a check.
        state.tx.send(Event::Checked(cache)).unwrap();
        app.poll_updates();
        let lines = app.update_box().1;
        assert_eq!(
            lines
                .iter()
                .any(|(line, _)| line.contains("Could not reach GitHub")),
            failure
        );
        assert_eq!(
            lines
                .iter()
                .any(|(line, _)| line.contains("No update found")),
            !failure
        );
    }
}
