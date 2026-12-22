use super::*;
use ratatui::{
    Frame,
    layout::Margin,
    style::{Color, Style, Styled},
    widgets::{Block, Clear},
};
use unicode_width::UnicodeWidthStr;

fn line(f: &mut Frame, r: Rect, text: &str, style: Style) {
    if !r.is_empty() {
        f.buffer_mut()
            .set_stringn(r.x, r.y, clean(text), r.width as usize, style);
    }
}
fn accent() -> Style {
    Style::default().cyan().bold()
}
fn muted() -> Style {
    Style::default().dark_gray()
}
fn border(f: &mut Frame, area: Rect, title: &str, focused: bool) {
    let style = if focused { accent() } else { muted() };
    let block = Block::bordered()
        .border_style(style)
        .title(format!(" {} ", clean(title)).set_style(style));
    f.render_widget(block, area);
}
fn inner(area: Rect) -> Rect {
    area.inner(Margin::new(1, 1))
}
// Preserve the server grid. Pan just enough to keep its cursor visible.
pub(super) fn origin(s: &Screen, width: u16, height: u16) -> (u16, u16) {
    s.cursor().map_or((0, 0), |c| {
        (
            c.x.saturating_add(1).saturating_sub(width),
            c.y.saturating_add(1).saturating_sub(height),
        )
    })
}
fn agent(a: Agent) -> (&'static str, Color) {
    match a {
        Agent::Blocked => ("! blocked", Color::Yellow),
        Agent::Working => ("● working", Color::Green),
        Agent::Done => ("✓ done", Color::Cyan),
        Agent::Idle => ("○ idle", Color::Reset),
        Agent::Unknown => ("· unknown", Color::DarkGray),
    }
}
impl App {
    fn sync_panes(&mut self) {
        self.attached.retain(|id, _| {
            if self.tiles.panes.iter().any(|(key, _)| key == id) {
                return true;
            }
            if let Some(i) = self.servers.iter().position(|s| s.host.id == id.backend) {
                self.outbox.push((i, Request::Detach(id.clone())));
            }
            self.screens.remove(id);
            false
        });
        let i = self.active;
        let Some(s) = self.servers.get(i) else { return };
        if !s.loaded || !matches!(s.connection, Connection::Connected) {
            return;
        }
        for (id, rect) in &self.tiles.panes {
            let r = inner(*rect);
            let mut size = Size::new(r.width, r.height);
            (size.cell_width, size.cell_height) = self.cell;
            let screen = self
                .screens
                .entry(id.clone())
                .or_insert_with(|| Screen::new(size));
            if let Some(old) = self.attached.get_mut(id) {
                if size != *old && s.supports(Cap::RESIZE) {
                    *old = size;
                    // The demo's PTY accepts the exact local viewport. Server
                    // streams instead carry their own ordered Event::Size.
                    if self.local_demo {
                        screen.resize(size);
                    }
                    self.outbox.push((i, Request::Resize(id.clone(), size)));
                }
            } else {
                self.attached.insert(id.clone(), size);
                self.outbox.push((i, Request::Attach(id.clone(), size)));
                if self.pending_focus.as_ref() == Some(id) && s.supports(Cap::FOCUS) {
                    self.pending_focus = None;
                    self.outbox.push((i, Request::Focus(id.clone())));
                }
            }
        }
    }
    pub fn draw(&mut self, f: &mut Frame) {
        self.draws.clear();
        self.links.clear();
        self.cursor = None;
        self.dirty = false;
        let area = f.area();
        self.tiles = Tiles::default();
        if area.width < 12 || area.height < 5 {
            self.sync_panes();
            line(f, area, "Too small · enlarge terminal", accent());
            return;
        }
        let width = if self.hide_sidebar || area.width < 56 {
            0
        } else {
            self.sidebar.min(area.width / 3)
        };
        let body = Rect::new(width, 1, area.width - width, area.height - 2);
        if let Some((_, tab)) = self.current()
            && let Some(focus) = &self.focus
        {
            self.tiles = Tiles::new(&tab.root, body, focus, self.zoom);
        }
        self.sync_panes();
        if width > 0 {
            self.tree(f, width)
        }
        self.tabs(f, Rect::new(width, 0, area.width - width, 1));
        if self.tiles.panes.is_empty() {
            let info = match self.servers.get(self.active) {
                None => "No backends enabled".into(),
                Some(s) => match &s.connection {
                    Connection::Connecting => "Connecting…".into(),
                    Connection::Reconnecting => "Reconnecting…".into(),
                    Connection::Disconnected(reason) => format!("Disconnected · {reason}"),
                    Connection::Connected if !s.loaded => "Loading sessions…".into(),
                    _ if self.selected_session().is_some() => {
                        format!("No terminal tabs · Ctrl-{} c to create a tab", self.prefix)
                    }
                    _ if s.supports(Cap::CREATE_SESSION) => {
                        format!("No sessions · Ctrl-{} c to create", self.prefix)
                    }
                    _ => "No sessions".into(),
                },
            };
            border(f, body, "corral", true);
            line(f, inner(body), &info, Style::default());
            if body.height > 3 {
                line(
                    f,
                    Rect::new(body.x + 1, body.y + 2, body.width - 2, 1),
                    "Run corral --demo for a local shell · q to quit",
                    muted(),
                )
            }
        } else {
            self.panes(f)
        }
        self.status(f, Rect::new(0, area.height - 1, area.width, 1));
        if !matches!(self.overlay, Overlay::None | Overlay::Copy(..)) {
            self.draws.clear();
            self.cursor = None;
            self.popup(f);
        }
        if let Some(c) = self.cursor {
            f.set_cursor_position((c.x, c.y))
        }
    }
    fn tree(&mut self, f: &mut Frame, width: u16) {
        let mut lines = vec![];
        let mut selected = 0;
        for (i, host) in self.servers.iter().enumerate() {
            let connected = matches!(host.connection, Connection::Connected);
            let icon = if connected { "●" } else { "○" };
            let first = host.panes().next().map(|p| p.id.clone());
            lines.push((
                format!(" {icon} {}", host.host.title),
                if connected { accent() } else { muted() },
                i,
                first,
            ));
            for s in &host.sessions {
                lines.push((
                    format!("   {}", s.title),
                    Style::default().bold(),
                    i,
                    Some(session_focus(s)),
                ));
                for (tab_index, t) in s.tabs.iter().enumerate() {
                    let panes = t.root.panes();
                    let branch = if tab_index + 1 == s.tabs.len() {
                        "└"
                    } else {
                        "├"
                    };
                    let active = panes.iter().any(|p| Some(&p.id) == self.focus.as_ref());
                    // Plain shells have no agent lifecycle. Keep a single-shell
                    // tab compact, and number siblings so split targets differ.
                    let plain = |p: &Pane| {
                        matches!(p.status, Agent::Unknown)
                            || (matches!(p.status, Agent::Idle)
                                && matches!(
                                    p.title.as_str(),
                                    "bash" | "zsh" | "fish" | "sh" | "shell"
                                ))
                    };
                    let alert =
                        |p: &Pane| p.attention || self.screens.get(&p.id).is_some_and(|s| s.bell);
                    let compact = panes.len() == 1
                        && plain(panes[0])
                        && !alert(panes[0])
                        && matches!(
                            panes[0].title.as_str(),
                            "bash" | "zsh" | "fish" | "sh" | "shell"
                        );
                    if active {
                        selected = lines.len()
                    }
                    lines.push((
                        format!("   {branch}─ {}  {}", tab_index + 1, t.title),
                        if active && compact {
                            accent().reversed()
                        } else if active {
                            accent()
                        } else {
                            Style::default()
                        },
                        i,
                        tab_focus(t),
                    ));
                    if compact {
                        continue;
                    }
                    for (index, p) in panes.iter().enumerate() {
                        let focused = self.focus.as_ref() == Some(&p.id);
                        if focused {
                            selected = lines.len()
                        }
                        let (state, color) = if plain(p) {
                            ("", Color::Reset)
                        } else {
                            agent(p.status)
                        };
                        let mark = if alert(p) {
                            "!"
                        } else if focused {
                            "›"
                        } else {
                            " "
                        };
                        lines.push((
                            format!(
                                " {mark}    {}  {}{}",
                                index + 1,
                                if state.is_empty() {
                                    String::new()
                                } else {
                                    format!("{state} ")
                                },
                                p.title
                            ),
                            if focused {
                                accent().reversed()
                            } else if alert(p) {
                                Style::default().yellow()
                            } else {
                                Style::default().fg(color)
                            },
                            i,
                            Some(p.id.clone()),
                        ));
                    }
                }
            }
        }
        let height = f.area().height - 2;
        let start = (selected + 1).saturating_sub(height as usize);
        line(f, Rect::new(0, 0, width, 1), "  corral", accent());
        for (n, (name, style, i, id)) in lines
            .into_iter()
            .skip(start)
            .take(height as usize)
            .enumerate()
        {
            let r = Rect::new(0, 1 + n as u16, width.saturating_sub(1), 1);
            line(f, r, &name, style);
            self.links.push((r, i, id));
        }
    }
    fn tabs(&mut self, f: &mut Frame, bar: Rect) {
        let Some((session, active)) = self.current() else {
            return;
        };
        let mut items = vec![];
        let mut selected = 0;
        for (n, t) in session.tabs.iter().enumerate() {
            if t.id == active.id {
                selected = n
            }
            let title = format!(" {} {} ", n + 1, clean(&t.title));
            items.push((title, tab_focus(t)));
        }
        let cap = bar.width.min(32);
        let width = |s: &str| (s.width() as u16).min(cap);
        let mut start = selected;
        let mut total = width(&items[selected].0);
        while start > 0 && total + width(&items[start - 1].0) < bar.width {
            start -= 1;
            total += width(&items[start].0)
        }
        let mut x = bar.x;
        for (n, (title, id)) in items.into_iter().enumerate().skip(start) {
            if x >= bar.right() {
                break;
            }
            let r = Rect::new(x, 0, width(&title).min(bar.right() - x), 1);
            line(
                f,
                r,
                &title,
                if selected == n {
                    accent().reversed()
                } else {
                    Style::default()
                },
            );
            self.links.push((r, self.active, id));
            x += r.width;
        }
    }
    fn panes(&mut self, f: &mut Frame) {
        for (id, rect) in &self.tiles.panes {
            let Some(s) = self.screens.get(id) else {
                continue;
            };
            let Some(p) = self.servers[self.active].panes().find(|p| p.id == *id) else {
                continue;
            };
            let focused = self.focus.as_ref() == Some(id);
            let mut name = clean(&p.title);
            if let Some((_, tab)) = self.current() {
                let panes = tab.root.panes();
                if panes.len() > 1
                    && let Some(index) = panes.iter().position(|pane| pane.id == *id)
                {
                    name = format!("{}  {name}", index + 1);
                }
            }
            if !s.title.is_empty() && s.title != p.title {
                name.push_str(" · ");
                name.push_str(&s.title)
            }
            if s.offset() != 0 {
                name = format!("↑{} {name}", s.offset())
            }
            border(f, *rect, &name, focused);
            let r = inner(*rect);
            let (ox, mut oy) = origin(s, r.width, r.height);
            if focused && let Overlay::Copy(row, _) = self.overlay {
                oy = row.saturating_add(1).saturating_sub(r.height)
            }
            for y in 0..r.height.min(s.size.rows) {
                let mut x = 0;
                while x < r.width.min(s.size.cols) {
                    let cell = s.cell(x + ox, y + oy, self.kitty);
                    let width = cell.text.width();
                    if width == 0 {
                        f.buffer_mut()[(r.x + x, r.y + y)].set_style(cell.style);
                    } else if width <= 2 && x + width as u16 <= r.width {
                        f.buffer_mut()[(r.x + x, r.y + y)]
                            .set_symbol(&cell.text)
                            .set_style(cell.style);
                    }
                    x += if width == 2 { 2 } else { 1 };
                }
            }
            for d in s.graphics.viewport(
                r,
                s.offset(),
                s.modes().alternate,
                (ox, oy),
                Some(self.cell),
            ) {
                if self.kitty {
                    self.draws.push(d)
                } else if r.contains(d.area.as_position()) {
                    line(
                        f,
                        Rect {
                            width: r.right().saturating_sub(d.area.x),
                            ..d.area
                        },
                        "[image]",
                        muted(),
                    )
                }
            }
            if focused {
                if let Overlay::Copy(row, anchor) = self.overlay {
                    let end = row.saturating_sub(oy).min(r.height.saturating_sub(1));
                    let start = anchor.map_or(end, |a| {
                        (a + s.offset() as i32 - i32::from(oy))
                            .clamp(0, i32::from(r.height.saturating_sub(1)))
                            as u16
                    });
                    f.buffer_mut().set_style(
                        Rect::new(r.x, r.y + start.min(end), r.width, start.abs_diff(end) + 1),
                        Style::default().reversed(),
                    );
                } else if let Some(mut cursor) = s.cursor()
                    && cursor.x - ox < r.width
                    && cursor.y - oy < r.height
                {
                    cursor.x = cursor.x - ox + r.x;
                    cursor.y = cursor.y - oy + r.y;
                    self.cursor = Some(cursor)
                }
            }
        }
    }
    fn status(&self, f: &mut Frame, r: Rect) {
        let mut text = if self.pending {
            let split = if self.supports(Cap::SPLIT) {
                "  % split"
            } else {
                ""
            };
            let tab = if self.supports(Cap::CREATE_TAB) {
                "  c tab"
            } else {
                ""
            };
            format!(" PREFIX{split}{tab}  w switch  ? help  d detach")
        } else if let Overlay::Copy(..) = self.overlay {
            format!(
                " COPY ↑{}  ↑↓ move  PgUp/PgDn scroll  Space mark  y copy  q exit",
                self.screen().map_or(0, Screen::offset)
            )
        } else if let Some((msg, _)) = &self.message {
            format!(" {msg}")
        } else if let Some(Server {
            connection: Connection::Disconnected(reason),
            ..
        }) = self.servers.get(self.active)
        {
            format!(" Offline · {reason}  Ctrl-{} ? help", self.prefix)
        } else {
            format!(
                " {}Ctrl-{}  ? help  w switch  d detach",
                if self.zoom { "ZOOM  " } else { "" },
                self.prefix
            )
        };
        if let Some((session, tab)) = self.current() {
            let suffix = format!(" {} / {} ", clean(&session.title), clean(&tab.title));
            let len = text.width() + suffix.width();
            if len + 2 < r.width as usize {
                text.push_str(&" ".repeat(r.width as usize - len));
                text.push_str(&suffix)
            }
        }
        f.buffer_mut().set_style(r, Style::default().reversed());
        line(f, r, &text, Style::default().reversed());
    }
    fn popup(&self, f: &mut Frame) {
        let area = f.area();
        let (title, mut lines, selected) = match &self.overlay {
            Overlay::Help => {
                let actions = [
                    ("?  Help              d  Detach", Cap::empty()),
                    ("w  Switch            b  Toggle sidebar", Cap::empty()),
                    ("z  Zoom              [  Copy mode", Cap::empty()),
                    ("n / p  Next / previous tab     1–9  Tab", Cap::empty()),
                    ("o / arrows  Focus pane", Cap::empty()),
                    ("%  Split columns     \"  Split rows", Cap::SPLIT),
                    ("c  Create tab", Cap::CREATE_TAB),
                    ("C  Create session", Cap::CREATE_SESSION),
                    (",  Rename tab", Cap::RENAME_TAB),
                    ("$  Rename session", Cap::RENAME_SESSION),
                    ("r  Rename pane", Cap::RENAME_PANE),
                    ("x  Close pane", Cap::CLOSE_PANE),
                    ("&  Close tab", Cap::CLOSE_TAB),
                    ("X  Close session", Cap::CLOSE_SESSION),
                    ("Drag a divider to resize", Cap::DIVIDER),
                    ("R  Reconnect", Cap::RECONNECT),
                    ("Repeat prefix to send it · Esc to return", Cap::empty()),
                ];
                (
                    format!("Help · Ctrl-{} then", self.prefix),
                    actions
                        .into_iter()
                        .filter(|(_, c)| c.is_empty() || self.supports(*c))
                        .map(|(a, _)| (a.into(), Style::default()))
                        .collect(),
                    0,
                )
            }
            Overlay::Switch(query, index) => {
                let mut lines = vec![(format!("› {query}▏"), accent())];
                let items = self.matches(query);
                if items.is_empty() {
                    lines.push(("No matches".into(), muted()))
                }
                for (n, (_, _, _, name)) in items.into_iter().enumerate() {
                    lines.push((
                        name,
                        if n == *index {
                            accent().reversed()
                        } else {
                            Style::default()
                        },
                    ))
                }
                ("Switch · Enter to focus".into(), lines, index + 1)
            }
            Overlay::Rename(_, name) => (
                "Rename · Enter to save".into(),
                vec![(format!("› {name}▏"), accent())],
                0,
            ),
            Overlay::Confirm(target) => {
                let what = match target {
                    Target::Tab(_) => "tab",
                    Target::Pane(_) => "pane",
                    Target::Session(_) => "session",
                };
                (
                    format!("Close {what}?"),
                    vec![("y  Close     n  Cancel".into(), Style::default().yellow())],
                    0,
                )
            }
            _ => return,
        };
        let width = area.width.min(62);
        let height = area.height.min(lines.len().min(18) as u16 + 2);
        let r = Rect::new(
            (area.width - width) / 2,
            (area.height - height) / 2,
            width,
            height,
        );
        f.render_widget(Clear, r);
        border(f, r, &title, true);
        let skip = (selected + 1)
            .min(lines.len())
            .saturating_sub((height - 2) as usize);
        if skip > 0 {
            lines.drain(1..=skip);
        }
        for (y, (text, style)) in lines.into_iter().take((height - 2) as usize).enumerate() {
            line(
                f,
                Rect::new(r.x + 2, r.y + 1 + y as u16, r.width - 4, 1),
                &text,
                style,
            )
        }
    }
}
