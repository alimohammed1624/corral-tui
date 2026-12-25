use super::*;
use crate::{
    config::Accent,
    terminal::{cell_width, single_cluster},
};
use ratatui::{
    Frame,
    buffer::CellDiffOption,
    layout::Margin,
    style::{Color, Style, Styled},
    widgets::{Block, Clear},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

// Evaluate only Corral's own labels and borders. The same contrast
// ratio holds when the terminal reverses a selection's two colours.
fn luminance(rgb: [u8; 3]) -> f64 {
    let [r, g, b] = rgb.map(|v| {
        let v = f64::from(v) / 255.;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}
fn contrast(rgb: [u8; 3], bg: f64) -> f64 {
    let fg = luminance(rgb);
    (fg.max(bg) + 0.05) / (fg.min(bg) + 0.05)
}

// Keep the terminal's accent colour. If necessary, shade or tint it just enough
// to distinguish the focused outline, independently of the title text.
fn focus_color(rgb: [u8; 3], bg: f64) -> Color {
    if contrast(rgb, bg) >= 3.0 {
        let [r, g, b] = rgb;
        return Color::Rgb(r, g, b);
    }
    let end = if bg > 0.18 { 0.0 } else { 255.0 };
    let mix = |n: u16| {
        rgb.map(|v| (f64::from(v) + (end - f64::from(v)) * f64::from(n) / 255.).round() as u8)
    };
    let mut low = 0;
    let mut high = 255;
    while low < high {
        let mid = (low + high) / 2;
        if contrast(mix(mid), bg) < 3.0 {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    let [r, g, b] = mix(low);
    Color::Rgb(r, g, b)
}

impl App {
    /// Colour and palette index used for focus, selection and headings.
    fn accent_color(&self) -> (Color, usize) {
        match self.accent {
            Accent::Cyan => (Color::Cyan, 6),
            Accent::Blue => (Color::Blue, 4),
            Accent::Green => (Color::Green, 2),
            Accent::Magenta => (Color::Magenta, 5),
            Accent::Yellow => (Color::Yellow, 3),
            Accent::Red => (Color::Red, 1),
            Accent::Plain => (Color::Reset, 256),
        }
    }
    pub(super) fn accent(&self) -> Style {
        Style::default().fg(self.accent_color().0).bold()
    }
    pub(super) fn label_style(&self, style: Style) -> Style {
        let Some(bg) = self.palette.rgb(257).map(luminance) else {
            return style;
        };
        let index = match style.fg {
            Some(Color::Cyan) => 6,
            Some(Color::Yellow) => 3,
            Some(Color::Green) => 2,
            Some(Color::Blue) => 4,
            Some(Color::Magenta) => 5,
            Some(Color::Red) => 1,
            Some(Color::DarkGray) => 8,
            _ => 256,
        };
        let readable = |rgb: &[u8; 3]| contrast(*rgb, bg) >= 4.5;
        // Prefer the role's own colour, then its bright/dark counterpart,
        // then the configured text colour. An explicit RGB also avoids
        // terminals that silently map bold indexed colours to a brighter slot.
        let [r, g, b] = [index, index ^ 8, 256, 0, 15]
            .into_iter()
            .filter_map(|i| self.palette.rgb(i))
            .find(readable)
            .unwrap_or_else(|| if readable(&[0; 3]) { [0; 3] } else { [255; 3] });
        style.fg(Color::Rgb(r, g, b))
    }
    pub(super) fn line(&self, f: &mut Frame, r: Rect, text: &str, style: Style) {
        if !r.is_empty() {
            f.buffer_mut().set_stringn(
                r.x,
                r.y,
                clean(text),
                r.width as usize,
                self.label_style(style),
            );
        }
    }
}
fn hidden_width(count: usize) -> usize {
    count
        .checked_ilog10()
        .map_or(0, |digits| digits as usize + 2)
}

// Grow a contiguous window from the selected tab, budgeting for both
// hidden counts before adding a neighbour. Never show a partial neighbour.
fn visible_tabs(widths: &[usize], selected: usize, budget: usize) -> std::ops::Range<usize> {
    let mut range = selected..selected + 1;
    let mut used = widths[selected];
    loop {
        let mut options = [
            range.start.checked_sub(1),
            (range.end < widths.len()).then_some(range.end),
        ];
        if selected - range.start > range.end - selected - 1 {
            options.reverse();
        }
        let Some(next) = options.into_iter().flatten().find(|&n| {
            used + widths[n]
                + hidden_width(range.start.min(n))
                + hidden_width(widths.len() - range.end.max(n + 1))
                <= budget
        }) else {
            return range;
        };
        used += widths[next];
        range.start = range.start.min(next);
        range.end = range.end.max(next + 1);
    }
}

fn tail(text: &str, width: usize) -> &str {
    let mut start = text.len();
    for (index, _) in text.grapheme_indices(true).rev() {
        if text[index..].width() > width {
            break;
        }
        start = index;
    }
    &text[start..]
}
pub(super) fn head(text: &str, width: usize) -> &str {
    let mut used = 0;
    for (i, g) in text.grapheme_indices(true) {
        used += g.width();
        if used > width {
            return &text[..i];
        }
    }
    text
}
fn abbreviate(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    format!("{}…", head(text, width.saturating_sub(1)))
}
// Shorten only the display copy. Keep distinguishing suffixes and never
// split a grapheme, including emoji sequences and combining accents.
pub(super) fn middle(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if text.width() <= width {
        return text.to_owned();
    }
    let room = width - 1;
    let start = head(text, room.div_ceil(2));
    format!("{start}…{}", tail(text, room.saturating_sub(start.width())))
}
fn directory(path: &str, width: usize) -> String {
    if width < 2 || path.is_empty() {
        return String::new();
    }
    if path.width() <= width {
        return path.to_owned();
    }
    let suffix = tail(path.trim_end_matches('/'), width - 1);
    // Keep complete trailing components whenever the last one fits.
    format!("…{}", suffix.find('/').map_or(suffix, |i| &suffix[i..]))
}
pub(super) fn muted() -> Style {
    Style::default().dark_gray()
}
impl App {
    fn border(&self, f: &mut Frame, area: Rect, title: &str, focused: bool) {
        let style = self.label_style(if focused { self.accent() } else { muted() });
        let border = match (
            focused,
            self.palette.rgb(self.accent_color().1),
            self.palette.rgb(257),
        ) {
            (true, Some(rgb), Some(bg)) => style.fg(focus_color(rgb, luminance(bg))),
            _ => style,
        };
        let block = Block::bordered()
            .border_style(border)
            .title(format!(" {} ", clean(title)).set_style(style));
        f.render_widget(block, area);
    }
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
fn viewport_size(rect: Rect, cell: (u16, u16)) -> Size {
    let r = inner(rect);
    let mut size = Size::new(r.width, r.height);
    (size.cell_width, size.cell_height) = cell;
    size
}
impl App {
    fn sync_panes(&mut self) {
        if let Some(s) = self.servers.get_mut(self.active)
            && s.loaded
            && matches!(s.connection, Connection::Connected)
            && s.divider_mode == DividerMode::Pixels
        {
            let spans = self
                .tiles
                .dividers
                .iter()
                .map(|d| {
                    let (cells, cell) = match d.axis {
                        Axis::Columns => (d.area.width, self.cell.0),
                        Axis::Rows => (d.area.height, self.cell.1),
                    };
                    (d.id.clone(), u32::from(cells) * u32::from(cell.max(1)))
                })
                .collect::<Vec<_>>();
            if spans != s.divider_spans {
                s.divider_spans.clone_from(&spans);
                if !spans.is_empty() {
                    self.outbox
                        .push((self.active, Request::DividerSpans(spans)));
                }
            }
        }
        // A key can be followed by navigation in the same tty read. Pin
        // its stream until the initial paint, even if never drawn. These
        // short-lived attachments never send a focus request.
        for id in self.route.outstanding() {
            if self.tiles.panes.iter().any(|(key, _)| key == id) {
                continue;
            }
            let Some(i) = self.servers.iter().position(|s| s.host.id == id.backend) else {
                continue;
            };
            if !self.servers[i].loaded
                || !self.servers[i].allows(id, Cap::INPUT)
                || self.route.stale.contains_key(id)
            {
                continue;
            }
            if self.hidden.contains(id) {
                self.hidden.retain(|other| other != id);
                self.outbox
                    .push((i, Request::Visibility(id.clone(), Some(self.attached[id]))));
            } else if !self.attached.contains_key(id) {
                let size = self
                    .focus
                    .as_ref()
                    .and_then(|focus| self.attached.get(focus))
                    .copied()
                    .unwrap_or_else(|| Size::new(80, 24));
                self.attached.insert(id.clone(), size);
                self.screens
                    .insert(id.clone(), Screen::with_palette(size, self.palette.clone()));
                self.outbox.push((i, Request::Attach(id.clone(), size)));
            } else {
                continue;
            }
            *self.opening.entry(id.clone()).or_default() += 1;
        }
        // Keep only recently seen streams warm. Some servers cannot replay
        // graphics. Hidden streams relinquish size ownership immediately.
        for id in self.attached.keys() {
            if !self.hidden.contains(id)
                && !self.route.pinned(id)
                && !self.tiles.panes.iter().any(|(key, _)| key == id)
                && let Some(i) = self.servers.iter().position(|s| s.host.id == id.backend)
            {
                self.ready.remove(id);
                self.hidden.push_back(id.clone());
                self.outbox.push((i, Request::Visibility(id.clone(), None)));
            }
        }
        const MAX_HIDDEN: usize = 8;
        self.hidden.retain(|id| {
            if let Some((_, rect)) = self.tiles.panes.iter().find(|(key, _)| key == id) {
                let size = viewport_size(*rect, self.cell);
                self.failed.remove(id);
                *self.opening.entry(id.clone()).or_default() += 1;
                self.attached.insert(id.clone(), size);
                self.outbox
                    .push((self.active, Request::Visibility(id.clone(), Some(size))));
                false
            } else {
                true
            }
        });
        while self.hidden.len() > MAX_HIDDEN {
            let id = self.hidden.pop_front().unwrap();
            self.ready.remove(&id);
            self.failed.remove(&id);
            self.attached.remove(&id);
            self.screens.remove(&id);
            if let Some(i) = self.servers.iter().position(|s| s.host.id == id.backend) {
                self.outbox.push((i, Request::Detach(id)));
            }
        }
        let i = self.active;
        let Some(s) = self.servers.get(i) else { return };
        if !s.loaded || !matches!(s.connection, Connection::Connected) {
            return;
        }
        for (id, rect) in &self.tiles.panes {
            let size = viewport_size(*rect, self.cell);
            if id.exited && self.screens.contains_key(id) && !self.attached.contains_key(id) {
                continue; // Frozen final frame, never replace it with an exit placeholder.
            }
            self.screens
                .entry(id.clone())
                .or_insert_with(|| Screen::with_palette(size, self.palette.clone()));
            if let Some(old) = self.attached.get_mut(id) {
                if size != *old && s.allows(id, Cap::RESIZE) {
                    *old = size;
                    self.outbox.push((i, Request::Resize(id.clone(), size)));
                }
            } else {
                self.failed.remove(id);
                *self.opening.entry(id.clone()).or_default() += 1;
                self.attached.insert(id.clone(), size);
                self.outbox.push((i, Request::Attach(id.clone(), size)));
            }
            if self.pending_focus.as_ref() == Some(id)
                && s.allows(id, Cap::FOCUS)
                && !self.input_blocked(id)
            {
                self.pending_focus = None;
                self.outbox.push((i, Request::Focus(id.clone())));
                if self.screens[id].modes().focus {
                    self.outbox
                        .push((i, Request::FocusReport(id.clone(), true)));
                }
            }
        }
    }
    pub fn draw(&mut self, f: &mut Frame) {
        self.presented = false;
        self.quit_hint = false;
        self.draws.clear();
        self.underlines.clear();
        self.hyperlinks.clear();
        self.links.clear();
        self.tree_area = Rect::default();
        self.settings_button = Rect::default();
        self.cursor = None;
        self.dirty = false;
        if self.foreground
            && matches!(self.overlay, Overlay::None)
            && let Some(s) = self.focused_mut()
            && s.offset() == 0
        {
            s.bell = false;
        }
        let area = f.area();
        self.tiles = Tiles::default();
        if area.width < 12 || area.height < 5 {
            // There is no new layout. Keep the last usable attachments
            // so a temporary shrink cannot relinquish Rex size ownership.
            self.looked.clear();
            self.line(f, area, "Too small · enlarge terminal", self.accent());
            return;
        }
        let width = if self.hide_sidebar || area.width < 56 {
            0
        } else {
            self.sidebar.min(area.width / 3)
        };
        let body = Rect::new(width, 1, area.width - width, area.height - 2);
        self.body = body;
        if let Some((_, tab)) = self.current()
            && let Some(focus) = &self.focus
        {
            self.tiles = Tiles::new(&tab.root, body, focus, self.zoomed());
        }
        if self.drag.as_ref().is_some_and(|d| {
            !self
                .tiles
                .dividers
                .iter()
                .any(|n| n.id == d.id && n.area == d.area && n.axis == d.axis)
        }) {
            self.cancel_drag("layout changed");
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
                    Connection::Connected if s.problem.is_some() => s.problem.clone().unwrap(),
                    Connection::Connected if !s.loaded => "Loading sessions…".into(),
                    _ if self.selected_session().is_some() => {
                        format!("No terminal tabs · Ctrl-{} c to create a tab", self.prefix)
                    }
                    _ if s.supports(Cap::CREATE_SESSION) => {
                        format!(
                            "No sessions · Ctrl-{} c or C to create one here",
                            self.prefix
                        )
                    }
                    _ => "No sessions".into(),
                },
            };
            let title = self.servers.get(self.active).map_or_else(
                || "corral".to_string(),
                |s| format!("corral · {}", s.host.title),
            );
            self.border(f, body, &title, true);
            // Long socket paths should still be visible in a narrow terminal.
            // Reserve the last available line for the quit/switch hint.
            let mut row = inner(body);
            let info = clean(&info);
            let mut rest = info.as_str();
            while !rest.is_empty() {
                let mut line = head(rest, usize::from(row.width));
                if line.len() < rest.len()
                    && row.height > 2
                    && let Some(end) = line.rfind([' ', '/'])
                    && end > 0
                {
                    // Prefer whole words and path components when wrapping.
                    let split = if line[..end].ends_with(' ') {
                        end
                    } else {
                        end + 1
                    };
                    line = &line[..split];
                }
                self.line(f, row, line, Style::default());
                row.y += 1;
                row.height -= 1;
                if row.height <= 1 {
                    break;
                }
                rest = &rest[line.len()..];
            }
            if row.height > 0 {
                self.quit_hint = self.can_quit_empty() && body.width >= 11;
                self.line(
                    f,
                    row,
                    match (self.quit_hint, row.width) {
                        (true, 46..) if self.settings.is_some() => {
                            "q to quit · Settings and machines: prefix m"
                        }
                        (true, 46..) => "q to quit · Run corral --demo for a local shell",
                        (true, _) => "q to quit",
                        (false, 42..) => "Use prefix w to switch · prefix d to detach",
                        (false, _) => "Prefix w to switch",
                    },
                    muted(),
                )
            }
        } else {
            self.panes(f);
            // A guide leaves PTY grids, scrollback and sibling clients
            // untouched while dragging. Use the same clamp as Tiles.
            if let (Some(d), Some(ratio)) = (&self.drag, self.drag_preview) {
                let mut line = d.area;
                let offset = |len: u16, min| {
                    ((u32::from(len) * u32::from(ratio) / 1000) as u16).clamp(min, len - min)
                };
                match d.axis {
                    Axis::Columns => {
                        line.x += offset(line.width, 6);
                        line.width = 1;
                    }
                    Axis::Rows => {
                        line.y += offset(line.height, 3);
                        line.height = 1;
                    }
                }
                Draw::cover(&mut self.draws, line);
                f.buffer_mut()
                    .set_style(line, self.accent().not_bold().reversed());
            }
            if matches!(self.overlay, Overlay::Copy(..)) {
                self.presented = true;
            }
        }
        self.status(f, Rect::new(0, area.height - 1, area.width, 1));
        if !matches!(self.overlay, Overlay::None | Overlay::Copy(..)) {
            self.quit_hint = false;
            self.cursor = None;
            if matches!(self.overlay, Overlay::Settings) {
                self.draw_settings(f);
            } else {
                self.popup(f);
            }
        }
        if let Some(c) = self.cursor {
            f.set_cursor_position((c.x, c.y))
        }
        self.mark_seen();
    }

    // Match herdr-app: all visible siblings count. The main loop flushes
    // these requests only after the frame has been successfully presented.
    fn mark_seen(&mut self) {
        if !self.foreground || !matches!(self.overlay, Overlay::None) {
            self.looked.clear();
            return;
        }
        self.looked
            .retain(|id, _| self.tiles.panes.iter().any(|(key, _)| key == id));
        let Some(server) = self.servers.get(self.active) else {
            return;
        };
        if !server.loaded || !matches!(server.connection, Connection::Connected) {
            return;
        }
        for (id, rect) in &self.tiles.panes {
            let Some(&turn) = server.turns.get(id) else {
                continue;
            };
            if id.exited
                || inner(*rect).is_empty()
                || !self.ready.contains(id)
                || self.opening.contains_key(id)
                || self.failed.contains_key(id)
                || self.route.stale.contains_key(id)
                || self.hidden.contains(id)
                || !self
                    .screens
                    .get(id)
                    .is_some_and(|s| s.offset() == 0 && !s.paint_pending())
                || self.looked.get(id) == Some(&turn)
            {
                continue;
            }
            self.looked.insert(id.clone(), turn);
            self.outbox
                .push((self.active, Request::Seen(id.clone(), turn)));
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
                if i == self.active && self.focus.is_none() {
                    self.accent().reversed()
                } else if connected {
                    self.accent()
                } else {
                    muted()
                },
                i,
                first,
            ));
            if let Some(problem) = &host.problem {
                lines.push((format!(" ! {problem}"), Style::default().yellow(), i, None));
            }
            for s in &host.sessions {
                if self.focus.as_ref() == Some(&s.id) {
                    selected = lines.len();
                }
                lines.push((
                    if s.tabs.is_empty() {
                        format!("   (empty) {}", host.session_label(s))
                    } else {
                        format!("   {}", host.session_label(s))
                    },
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
                    let alert = |p: &Pane| {
                        self.route.stale.contains_key(&p.id)
                            || self.route.blocked.contains(&p.id)
                            || p.attention
                            || self.screens.get(&p.id).is_some_and(|s| s.bell)
                    };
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
                            self.accent().reversed()
                        } else if active {
                            self.accent()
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
                        let (state, color) = if self.route.stale.contains_key(&p.id) {
                            ("stale", Color::Yellow)
                        } else if self.route.blocked.contains(&p.id) {
                            ("paused", Color::Yellow)
                        } else if plain(p) {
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
                                self.accent().reversed()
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
        self.tree_area = Rect::new(0, 1, width, height);
        let height = height as usize;
        let last = lines.len().saturating_sub(height);
        if self.reveal_selection {
            self.tree_start = self
                .tree_start
                .clamp((selected + 1).saturating_sub(height), selected);
            self.reveal_selection = false;
        }
        self.tree_start = self.tree_start.min(last);
        let start = self.tree_start;
        self.line(f, Rect::new(0, 0, width, 1), "  corral", self.accent());
        let label = if width < 20 { "≡ " } else { "≡ Settings " };
        let size = label.width() as u16;
        if self.settings.is_some() && width >= size + 9 {
            self.settings_button = Rect::new(width - size, 0, size, 1);
            self.line(f, self.settings_button, label, muted());
        }
        for (n, (name, style, i, id)) in lines.iter().skip(start).take(height).enumerate() {
            let r = Rect::new(0, 1 + n as u16, width, 1);
            if style
                .add_modifier
                .contains(ratatui::style::Modifier::REVERSED)
            {
                f.buffer_mut().set_style(r, self.label_style(*style));
            }
            self.line(f, r, name, *style);
            self.links.push((r, *i, id.clone()));
        }
    }
    fn tabs(&mut self, f: &mut Frame, mut bar: Rect) {
        if let Some(state) = &self.updates {
            let badge = state.badge(bar.width);
            let width = badge.width() as u16;
            bar.width -= width;
            self.line(
                f,
                Rect::new(bar.right(), 0, width, 1),
                &badge,
                self.accent(),
            );
        }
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
        let widths: Vec<_> = items.iter().map(|(s, _)| s.width().min(32)).collect();
        let range = visible_tabs(&widths, selected, usize::from(bar.width));
        let left = range.start;
        let right = items.len() - range.end;
        // On an exceptionally narrow bar, the current tab number wins.
        let number = (selected + 1).to_string();
        let room = bar.width.saturating_sub(number.len() as u16 + 1);
        let marker = |n| hidden_width(n) as u16;
        let mut x = bar.x;
        if marker(left) + marker(right) <= room {
            if left > 0 {
                let r = Rect::new(x, 0, marker(left), 1);
                self.line(f, r, &format!("‹{left}"), muted());
                self.links.push((r, self.active, items[left - 1].1.clone()));
                x += r.width;
            }
            if right > 0 {
                bar.width -= marker(right);
                let r = Rect::new(bar.right(), 0, marker(right), 1);
                self.line(f, r, &format!("{right}›"), muted());
                self.links
                    .push((r, self.active, items[range.end].1.clone()));
            }
        }
        for n in range {
            let (title, id) = &items[n];
            let r = Rect::new(x, 0, (widths[n] as u16).min(bar.right() - x), 1);
            let title = if usize::from(r.width) <= number.len() + 1 && selected == n {
                number.clone()
            } else if title.width() == usize::from(r.width) + 1 {
                title.trim_end().to_owned()
            } else {
                abbreviate(title, usize::from(r.width))
            };
            self.line(
                f,
                r,
                &title,
                if selected == n {
                    self.accent().reversed()
                } else {
                    Style::default()
                },
            );
            self.links.push((r, self.active, id.clone()));
            x += r.width;
        }
    }
    fn panes(&mut self, f: &mut Frame) {
        for (id, rect) in &self.tiles.panes {
            let paused =
                self.focus.as_ref() == Some(id) && matches!(self.overlay, Overlay::Copy(_));
            let Some(s) = (if paused {
                self.frozen.as_ref()
            } else {
                self.screens.get(id)
            }) else {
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
                    let mark = if focused { "▶ " } else { "" };
                    name = format!("{mark}{}  {name}", index + 1);
                }
            }
            if !s.title.is_empty() && s.title != p.title {
                name.push_str(" · ");
                name.push_str(&s.title)
            }
            if s.offset() != 0 {
                name = format!("↑{} {name}", s.offset())
            }
            if self.route.blocked.contains(id) {
                name = format!("! INPUT PAUSED · {name}");
            }
            if self.closing.contains(id) {
                name = format!("Closing… · {name}");
            }
            if self.route.stale.contains_key(id) {
                name = format!("! STALE · {name}");
            } else if self.failed.contains_key(id) {
                name = format!("! ATTACH FAILED · {name}");
            }
            self.border(f, *rect, &name, focused);
            let r = inner(*rect);
            let (ox, oy) = if focused && let Overlay::Copy(view) = self.overlay {
                view.origin(r.width, r.height)
            } else {
                origin(s, r.width, r.height)
            };
            for y in 0..r.height.min(s.size.rows) {
                let mut x = 0;
                while x < r.width.min(s.size.cols) {
                    let cell = s.cell(x + ox, y + oy, self.kitty);
                    let width = cell_width(&cell.text);
                    if width == 0 {
                        f.buffer_mut()[(r.x + x, r.y + y)].set_style(cell.style);
                    } else if x + width as u16 <= r.width {
                        if let Some(link) = s.hyperlink(x + ox, y + oy) {
                            self.hyperlinks.insert((r.x + x, r.y + y), link);
                        }
                        let underline = s.underline(x + ox, y + oy);
                        if underline > 0 {
                            self.underlines.insert((r.x + x, r.y + y), underline);
                        }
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
                    self.line(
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
            if self.numbered.is_some() {
                if let Some(index) = self
                    .current()
                    .and_then(|(_, tab)| tab.root.panes().iter().position(|p| p.id == *id))
                {
                    let label = format!(" {} ", index + 1);
                    let center = Rect::new(
                        r.x + r.width.saturating_sub(label.len() as u16) / 2,
                        r.y + r.height / 2,
                        r.width.min(label.len() as u16),
                        r.height.min(1),
                    );
                    Draw::cover(&mut self.draws, center);
                    self.line(f, center, &label, self.accent().reversed());
                }
            } else if focused {
                if let Overlay::Copy(view) = self.overlay {
                    let top = i32::from(oy) - s.offset() as i32;
                    let bottom = top + i32::from(r.height);
                    let hits = &self.search.hits;
                    for &((a, left), (b, right)) in hits[hits.partition_point(|h| h.1.0 < top)..]
                        .iter()
                        .take_while(|h| h.0.0 < bottom)
                    {
                        for y in a.max(top)..=b.min(bottom - 1) {
                            let x = if y == a {
                                left.saturating_sub(ox).min(r.width)
                            } else {
                                0
                            };
                            let end = if y == b {
                                (right + 1).saturating_sub(ox).min(r.width)
                            } else {
                                r.width
                            };
                            f.buffer_mut().set_style(
                                Rect::new(
                                    r.x + x,
                                    r.y + (y - top) as u16,
                                    end.saturating_sub(x),
                                    1,
                                ),
                                Style::default().black().on_yellow().bold(),
                            );
                        }
                    }
                    let CopyView {
                        row,
                        anchor,
                        offscreen,
                        columns,
                        column,
                        ..
                    } = s.selection_extent(view);
                    let end = i32::from(row) + offscreen - i32::from(oy);
                    let start = anchor.map_or(end, |a| a + s.offset() as i32 - i32::from(oy));
                    let (first, last) = (start.min(end), start.max(end));
                    let (mut left, mut right) = if anchor.is_none() {
                        (column, column)
                    } else {
                        columns.unwrap_or((0, s.size.cols - 1))
                    };
                    if first >= 0
                        && first < i32::from(r.height)
                        && left > 0
                        && cell_width(&s.cell(left - 1, first as u16 + oy, false).text) == 2
                    {
                        left -= 1;
                    }
                    if last >= 0
                        && last < i32::from(r.height)
                        && cell_width(&s.cell(right, last as u16 + oy, false).text) == 2
                    {
                        right += 1;
                    }
                    for y in first.max(0)..=last.min(i32::from(r.height) - 1) {
                        let x = if y == first {
                            left.saturating_sub(ox).min(r.width)
                        } else {
                            0
                        };
                        let limit = if y == last {
                            (right + 1).saturating_sub(ox).min(r.width)
                        } else {
                            r.width
                        };
                        f.buffer_mut().set_style(
                            Rect::new(r.x + x, r.y + y as u16, limit.saturating_sub(x), 1),
                            Style::default().reversed(),
                        );
                    }
                } else if !id.exited
                    && !self.input_blocked(id)
                    && let Some(mut cursor) = s.cursor()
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
    /// Last step before the Crossterm backend. Ratatui's normal VS16 diff
    /// may repaint a wide glyph's trailing cell *after* the glyph. Reserve
    /// those cells explicitly, and never let a width discrepancy shift the
    /// next write. Only the controls generated here can enter a frame.
    pub fn encode_frame(&self, f: &mut Frame, widths: bool) {
        let area = f.area();
        let buffer = f.buffer_mut();
        let mut link_budget = 1024 * 1024;
        for y in area.top()..area.bottom() {
            let mut x = area.left();
            while x < area.right() {
                let cell = &mut buffer[(x, y)];
                let text = cell.symbol();
                let underline = self.underlines.get(&(x, y)).copied().unwrap_or_default();
                let link = self
                    .hyperlinks
                    .get(&(x, y))
                    .filter(|l| l.uri().len() <= link_budget);
                if text.is_ascii() && underline == 0 && link.is_none() {
                    x += 1;
                    continue;
                }
                let w = cell_width(text).clamp(1, 2) as u16;
                if x + w > area.right() || text.chars().any(char::is_control) {
                    cell.set_symbol(" ");
                    x += 1;
                    continue;
                }
                let mut encoded = String::new();
                // Erase both columns before drawing on terminals that cannot
                // guarantee a glyph's width. The second column might still
                // contain text even when this terminal draws the glyph narrow.
                if !widths && w == 2 {
                    encoded.push_str("\x1b[2X");
                }
                if underline != 0 {
                    encoded.push_str(&format!("\x1b[4:{underline}m"));
                }
                if let Some(link) = link {
                    link_budget -= link.uri().len();
                    encoded.push_str("\x1b]8;;");
                    encoded.push_str(link.uri());
                    encoded.push_str("\x1b\\");
                }
                let placeholder = text.starts_with('\u{10eeee}');
                if widths && !text.is_ascii() && !placeholder {
                    encoded.push_str(&format!("\x1b]66;w={w};{text}\x07"));
                } else if !placeholder && (text.width() != usize::from(w) || !single_cluster(text))
                {
                    // Legacy multiplexers can combine nominally zero-width
                    // letters with a preceding glyph, then omit the cursor
                    // move that would contain them on a grapheme-aware tty.
                    // Keep the original in the grid and copy buffer. Mark
                    // unrepresentable clusters explicitly in the projection.
                    encoded.push_str(if w == 2 { "� " } else { "�" });
                } else {
                    encoded.push_str(text);
                }
                if link.is_some() {
                    encoded.push_str("\x1b]8;;\x1b\\");
                }
                if underline != 0 {
                    encoded.push_str("\x1b[4:1m");
                }
                if !text.is_ascii() && x + w < area.right() {
                    encoded.push_str(&format!("\x1b[{};{}H", y + 1, x + w + 1));
                }
                cell.set_symbol(&encoded)
                    .set_diff_option(CellDiffOption::ForcedWidth(w.try_into().unwrap()));
                if w == 2 {
                    buffer[(x + 1, y)].set_diff_option(CellDiffOption::Skip);
                }
                x += w;
            }
        }
    }
    fn status(&self, f: &mut Frame, r: Rect) {
        let width = usize::from(r.width);
        let searching = matches!(self.overlay, Overlay::Copy(_)) && self.search.field.is_some();
        let server = self
            .servers
            .get(self.active)
            .filter(|_| self.body.x == 0 && !searching);
        let host = server.map_or_else(String::new, |s| {
            let title = middle(&s.host.title, (width / 3).max(10).min(width - 9));
            format!(" {title} ·")
        });
        let available = width.saturating_sub(host.width());
        let mut text = if self.show_sending {
            format!(" Sending… · Ctrl-{} d again to force detach", self.prefix)
        } else if self.drag.is_some() {
            " Resizing split · release to finish".into()
        } else if self.numbered.is_some() {
            " Select pane · press a number · Esc cancel".into()
        } else if searching {
            self.search.status(available, 0)
        } else if self.collecting_paste() {
            " Collecting paste… · waiting for the end before sending".to_owned()
        } else if self.uncertain_paste() {
            format!(
                " Paste may be unfinished · Ctrl-{} ] close it · Ctrl-{} ! continue",
                self.prefix, self.prefix
            )
        } else if self.pending {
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
            self.search
                .status(available, self.frozen.as_ref().map_or(0, Screen::offset))
        } else if self.closing_target(self.active, self.focus.as_ref()) {
            " Closing… · input queued".to_owned()
        } else if self.following_close() {
            " Waiting for server confirmation · input queued".to_owned()
        } else if let Some(guard) = &self.focus_guard {
            let what = match (guard.text, guard.paste) {
                (true, true) => "discarded paste and typed input",
                (false, true) => "discarded paste",
                (true, false) => "discarded typed input",
                _ => self
                    .message
                    .as_ref()
                    .filter(|(msg, _)| {
                        msg.starts_with("Creation failed") || msg.starts_with("Restore failed")
                    })
                    .map_or("input not sent", |(msg, _)| msg.as_str()),
            };
            let text = format!(" Focus changed · {what} · Return to resume");
            if text.width() <= available {
                text
            } else if available >= 32 {
                " Focus changed · Return to resume".into()
            } else {
                " Return to resume".into()
            }
        } else if let Some((msg, _)) = &self.message {
            format!(" {}", middle(msg, available.saturating_sub(1)))
        } else if self.route.discard_line {
            " Input not sent · Return to resume".into()
        } else if self
            .focus
            .as_ref()
            .is_some_and(|id| self.route.blocked.contains(id))
        {
            " Input paused · waiting for backend".to_owned()
        } else if self.focus.as_ref().is_some_and(|id| id.restore) {
            if self.route.follow.is_some() {
                " Restoring pane… · input queued".to_owned()
            } else {
                " Minimised · Enter to restore".to_owned()
            }
        } else if self.route.follow.is_some() {
            " Creating pane · input queued".to_owned()
        } else if let Some(reason) = self.focus.as_ref().and_then(|id| self.route.stale.get(id)) {
            format!(" STALE · input paused · {reason}")
        } else if let Some(problem) = self
            .servers
            .get(self.active)
            .and_then(|s| s.problem.as_ref())
        {
            format!(" ! {problem}")
        } else if let Some(Server {
            connection: Connection::Disconnected(reason),
            ..
        }) = self.servers.get(self.active)
        {
            format!(" Offline · {reason}  Ctrl-{} ? help", self.prefix)
        } else {
            let zoom = if self.zoomed() { "ZOOM  " } else { "" };
            let mut hints = format!(" {zoom}Ctrl-{}", self.prefix);
            if hints.width() > available && !host.is_empty() {
                hints.clear();
            } else {
                for hint in ["  ? help", "  w switch", "  d detach", "  m settings"] {
                    if hint.ends_with("settings") && self.settings.is_none() {
                        break;
                    }
                    if hints.width() + hint.len() > available {
                        break;
                    }
                    hints.push_str(hint);
                }
            }
            hints
        };
        if !host.is_empty() {
            if text.is_empty()
                && let Some(s) = server
            {
                text = format!(" {}", abbreviate(&clean(&s.host.title), width - 1));
            } else {
                text.insert_str(0, &host);
            }
        }
        if let Some((session, tab)) = self.current() {
            let suffix = format!(
                " {} / {} ",
                clean(&self.servers[self.active].session_label(session)),
                clean(&tab.title)
            );
            let len = text.width() + suffix.width();
            if len + 2 < r.width as usize {
                text.push_str(&" ".repeat(r.width as usize - len));
                text.push_str(&suffix)
            }
        }
        f.buffer_mut()
            .set_style(r, self.label_style(Style::default().reversed()));
        self.line(f, r, &text, Style::default().reversed());
    }
    /// Clear a box over the panes and draw its border.
    pub(super) fn panel(&mut self, f: &mut Frame, r: Rect, title: &str) {
        Draw::cover(&mut self.draws, r);
        self.hyperlinks
            .retain(|&(x, y), _| !r.contains(Position::new(x, y)));
        self.underlines
            .retain(|&(x, y), _| !r.contains(Position::new(x, y)));
        // A wide glyph straddling the left edge must not consume the
        // popup's border cell when the final frame is encoded.
        if r.x > 0 {
            for y in r.top()..r.bottom() {
                let cell = &mut f.buffer_mut()[(r.x - 1, y)];
                if cell_width(cell.symbol()) > 1 {
                    cell.reset();
                }
            }
        }
        f.render_widget(Clear, r);
        self.border(f, r, title, true);
    }
    fn popup(&mut self, f: &mut Frame) {
        let area = f.area();
        let width = area.width.min(self.popup_width());
        let available = usize::from(width - 4);
        let (mut title, mut lines, selected) = match &self.overlay {
            Overlay::Update => self.update_box(),
            Overlay::Help(_) => {
                let actions = [
                    ("?  Help              d  Detach", Cap::empty()),
                    ("w  Switch            b  Toggle sidebar", Cap::empty()),
                    ("z  Zoom              [ or i  Copy mode", Cap::empty()),
                    ("n / p  Next / previous tab     1–9  Tab", Cap::empty()),
                    ("o / O  Next / previous pane    Arrows  Focus", Cap::empty()),
                    ("% or v  Split columns     \" or -  Split rows", Cap::SPLIT),
                    ("c  Create tab", Cap::CREATE_TAB),
                    ("C  Create session", Cap::CREATE_SESSION),
                    (", or t  Rename tab", Cap::RENAME_TAB),
                    ("$ or S  Rename session", Cap::RENAME_SESSION),
                    ("r  Rename pane", Cap::RENAME_PANE),
                    ("x  Close pane", Cap::CLOSE_PANE),
                    ("& or T  Close tab", Cap::CLOSE_TAB),
                    ("X  Close session", Cap::CLOSE_SESSION),
                    ("q  Show pane numbers · digit to select", Cap::empty()),
                    ("Ctrl-arrows or drag a divider to resize", Cap::DIVIDER),
                    (
                        "Copy · arrows, Home/End, b/w words, g/G top/bottom",
                        Cap::empty(),
                    ),
                    (
                        "Space mark · V logical lines · y copy · q leave",
                        Cap::empty(),
                    ),
                    (
                        "Copy · / or ? find · n/N repeat · Ctrl-C exit",
                        Cap::empty(),
                    ),
                    ("Drag to copy · Shift-drag in mouse apps", Cap::empty()),
                    ("Double-click a word · Triple-click a line", Cap::empty()),
                    (
                        "Switch · ↑↓ or Ctrl-N/P · Search tab or pane number",
                        Cap::empty(),
                    ),
                    ("Edit · ←→ Home End · Ctrl-A/E/B/F/W/U/K", Cap::empty()),
                    ("Alt-B/F/Backspace · Ctrl-C or Esc cancel", Cap::empty()),
                    ("R  Reconnect", Cap::RECONNECT),
                    ("Repeat prefix to send it · Esc to return", Cap::empty()),
                ];
                (
                    format!("Help · Ctrl-{} then · ↑↓ scroll", self.prefix),
                    self.uncertain_paste()
                        .then_some(("]  Close unfinished paste   !  Continue", Cap::empty()))
                        .into_iter()
                        .chain(
                            self.settings
                                .as_ref()
                                .map(|_| ("m  Settings, machines and appearance", Cap::empty())),
                        )
                        .chain(
                            self.updates
                                .as_ref()
                                .map(|_| ("U  Update corral", Cap::empty())),
                        )
                        .chain(actions)
                        .filter(|(_, c)| c.is_empty() || self.supports(*c))
                        .map(|(a, _)| (a.into(), Style::default()))
                        .collect(),
                    0,
                )
            }
            Overlay::Switch(query, index) => {
                let mut lines = vec![(query.display(available), self.accent())];
                let items = self.matches(query);
                let no_matches = items.is_empty();
                if no_matches {
                    lines.push(("No matches".into(), muted()))
                }
                let column = items
                    .iter()
                    .map(|item| item.name.width())
                    .max()
                    .unwrap_or(0)
                    + 2;
                let room = available.saturating_sub(column);
                for (n, item) in items.into_iter().enumerate() {
                    let mut name = item.name;
                    let has_location = item.location.is_some();
                    if name.width() > available
                        && (n != *index || self.popup_offset == 0)
                        && let Some((si, ti, pi, pane_title)) = item.location
                    {
                        let server = &self.servers[item.server];
                        let session = &server.sessions[si];
                        let tab = &session.tabs[ti];
                        let duplicate = server.duplicate_sessions.get(&session.id);
                        let (t, p) = (ti + 1, pi + 1);
                        let numbers = format!("tab {t} · pane {p}");
                        name = if let Some(n) = duplicate {
                            format!("s{n} t{t} p{p}")
                        } else if available < 20 && numbers.width() <= available {
                            numbers
                        } else {
                            format!("t{t} p{p}")
                        };
                        for field in [&tab.title, &server.host.title, &session.title, &pane_title] {
                            let room = available.saturating_sub(name.width() + 2);
                            if room < 2 {
                                break;
                            }
                            name.push_str("  ");
                            name.push_str(&middle(field, room));
                        }
                    }
                    if !has_location && (n != *index || self.popup_offset == 0) {
                        name = middle(&name, available);
                    }
                    let path = directory(&item.cwd, room);
                    if !path.is_empty() {
                        name.push_str(&" ".repeat(column - name.width()));
                        name.push_str(&path);
                    }
                    if n == *index {
                        let last = name.len() - tail(&name, available).len();
                        self.popup_offset = self.popup_offset.min(name[..last].chars().count());
                        name = name.chars().skip(self.popup_offset).collect();
                    }
                    lines.push((
                        name,
                        if n == *index && !self.switch_lost {
                            self.accent().reversed()
                        } else {
                            Style::default()
                        },
                    ))
                }
                (
                    if self.switch_lost && !no_matches {
                        "Switch · target gone · ↑↓ to choose".into()
                    } else {
                        "Switch · ↑↓ select · Shift-←→ pan · Enter to focus".into()
                    },
                    lines,
                    index + 1,
                )
            }
            Overlay::PendingRename(_, _, name) | Overlay::Rename(_, name, _) => (
                if let Some(limit) = name.reached_limit() {
                    format!("Rename · {limit} character limit")
                } else {
                    match &self.overlay {
                        Overlay::Rename(target, _, _) => {
                            format!("Rename {}", self.target_label(target))
                        }
                        Overlay::PendingRename(key, Destination::Pane(id), _) => self.servers
                            [self.active]
                            .locate(id)
                            .map(|(s, t)| {
                                format!(
                                    "Rename {}",
                                    self.target_label(&match key {
                                        K::Char(',') => Target::Tab(t.id.clone()),
                                        K::Char('$') => Target::Session(s.id.clone()),
                                        _ => Target::Pane(id.clone()),
                                    })
                                )
                            })
                            .unwrap_or_else(|| "Rename".into()),
                        _ => "Rename · waiting for new destination".into(),
                    }
                },
                vec![
                    (
                        name.display(available),
                        if name.selected {
                            self.accent().reversed()
                        } else {
                            self.accent()
                        },
                    ),
                    (
                        if let Overlay::Rename(target, _, _) = &self.overlay
                            && name.external_change(target_name(
                                target,
                                &self.servers[self.active].sessions,
                            ))
                        {
                            "Name changed elsewhere · Esc keeps their change"
                        } else if name.selected {
                            "Type to replace · ← → edit · Esc cancel"
                        } else {
                            "Enter save · Esc cancel"
                        }
                        .into(),
                        muted(),
                    ),
                    ("Empty name restores the default".into(), muted()),
                ],
                0,
            ),
            Overlay::Waiting(..) => (
                "Creating pane".into(),
                vec![(
                    "Waiting for destination · Esc to cancel".into(),
                    self.accent(),
                )],
                0,
            ),
            Overlay::Refused(reason) => (
                "Refused".into(),
                vec![
                    (middle(reason, available), Style::default().yellow()),
                    ("Press any key to dismiss".into(), muted()),
                ],
                0,
            ),
            Overlay::Cancelled(reason) => (
                "Cancelled".into(),
                vec![
                    (reason.to_string(), Style::default().yellow()),
                    ("Esc or Enter to dismiss".into(), Style::default()),
                ],
                0,
            ),
            Overlay::Confirm(prompt) => {
                let what = match prompt.target {
                    Target::Tab(_) => "tab",
                    Target::Pane(_) => "pane",
                    Target::Session(_) => "session",
                };
                let count = prompt.expected.len();
                let plural = |n| if n == 1 { "" } else { "s" };
                let location = middle(&prompt.label, available);
                let count = format!("{count} terminal{}", plural(count));
                let name = middle(
                    &prompt.name,
                    available.saturating_sub(count.width() + 3).max(6),
                );
                let mut rows = vec![(format!("{count} · {name}"), Style::default())];
                rows.push((location, muted()));
                if let Some(id) = &prompt.closing_session {
                    let server = &self.servers[self.active];
                    let session = server.sessions.iter().find(|s| &s.id == id);
                    let prefix = if available >= 36 {
                        if server.duplicate_sessions.contains_key(id) {
                            "This also closes "
                        } else {
                            "This also closes the session "
                        }
                    } else {
                        "+ session "
                    };
                    let label = session.map(|s| server.session_label(s)).unwrap_or_default();
                    let name = middle(&label, available.saturating_sub(prefix.width()).max(6));
                    rows.push((format!("{prefix}{name}"), Style::default().yellow().bold()));
                }
                if prompt.desktop > 0 {
                    rows.push((
                        if available < 44 {
                            format!("+ {} desktop-only", prompt.desktop)
                        } else {
                            format!(
                                "{} desktop-only item{} will also be removed",
                                prompt.desktop,
                                plural(prompt.desktop)
                            )
                        },
                        Style::default().yellow(),
                    ));
                }
                rows.push((
                    match available {
                        0..=15 => "y/n Esc",
                        16..=28 => "y Close n Cancel",
                        _ => "y  Close     n or Esc  Cancel",
                    }
                    .into(),
                    Style::default().yellow(),
                ));
                (format!("Close {what}?"), rows, 0)
            }
            _ => return,
        };
        if matches!(
            self.overlay,
            Overlay::Help(_) | Overlay::Confirm(_) | Overlay::Cancelled(_) | Overlay::Update
        ) {
            lines = lines
                .into_iter()
                .flat_map(|(s, style)| {
                    let mut rows = vec![String::new()];
                    for ch in clean(&s).graphemes(true) {
                        if rows.last().unwrap().width() + ch.width() > available {
                            rows.push(String::new());
                        }
                        rows.last_mut().unwrap().push_str(ch);
                    }
                    rows.into_iter().map(move |row| (row, style))
                })
                .collect();
        }
        let count = usize::from(area.height - 2).min(18);
        let mut selected = selected;
        match &mut self.overlay {
            Overlay::Help(offset) => {
                *offset = (*offset).min(lines.len().saturating_sub(count));
                lines.drain(..*offset);
                if title.width() > available {
                    title = "Help ↑↓".into();
                }
            }
            Overlay::Cancelled(_) => {
                self.popup_offset = self.popup_offset.min(lines.len().saturating_sub(count));
                lines.drain(..self.popup_offset);
                if title.width() > available {
                    title = "Esc ↑↓".into();
                }
            }
            Overlay::Switch(_, index) => {
                *index = (*index).min(lines.len().saturating_sub(2));
                selected = *index + 1;
                if title.width() > available {
                    title = "Switch ↵".into();
                }
            }
            Overlay::PendingRename(_, _, name) | Overlay::Rename(_, name, _)
                if title.width() > available =>
            {
                title = if name.reached_limit().is_some() {
                    "Limit".into()
                } else {
                    title
                        .split(" · ")
                        .take(2)
                        .collect::<Vec<_>>()
                        .join(" · ")
                        .trim()
                        .to_owned()
                };
                if title.width() > available {
                    title = title.split(" · ").next().unwrap_or("Rename").to_string();
                }
                if title.width() > available {
                    title = "Rename ↵".into()
                }
            }
            _ => {}
        }
        self.presented = title.width() <= available
            && (!matches!(self.overlay, Overlay::Confirm(_) | Overlay::Update)
                || lines.len() <= count);
        if !self.presented {
            title = "Enlarge".into();
            lines = vec![("Esc back".into(), self.accent())];
        }
        let height = area.height.min(lines.len().min(18) as u16 + 2);
        let r = Rect::new(
            (area.width - width) / 2,
            (area.height - height) / 2,
            width,
            height,
        );
        self.panel(f, r, &title);
        let skip = (selected + 1)
            .min(lines.len())
            .saturating_sub((height - 2) as usize);
        if skip > 0 {
            lines.drain(1..=skip);
        }
        for (y, (text, style)) in lines.into_iter().take((height - 2) as usize).enumerate() {
            self.line(
                f,
                Rect::new(r.x + 2, r.y + 1 + y as u16, r.width - 4, 1),
                &text,
                style,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_window_accounts_for_markers_even_when_counts_change_digits() {
        let widths: Vec<_> = (0..125).map(|i| 4 + (i * 7) % 29).collect();
        for selected in 0..widths.len() {
            for budget in 9..180 {
                let tabs = visible_tabs(&widths, selected, budget);
                assert!(tabs.contains(&selected));
                let total = widths[tabs.clone()].iter().sum::<usize>()
                    + hidden_width(tabs.start)
                    + hidden_width(widths.len() - tabs.end);
                assert!(total <= budget || tabs.len() == 1);
            }
        }
        assert_eq!(visible_tabs(&[6; 4], 2, 24), 0..4);
        assert_eq!(visible_tabs(&[6; 9], 4, 22), 3..6);
    }

    #[test]
    fn focus_border_keeps_readable_colors_and_adjusts_low_contrast_ones() {
        for shade in 0..=255 {
            let bg = luminance([shade; 3]);
            for cyan in [[42, 161, 152], [9, 151, 179], [0; 3], [255; 3], [shade; 3]] {
                let Color::Rgb(r, g, b) = focus_color(cyan, bg) else {
                    unreachable!()
                };
                assert!(contrast([r, g, b], bg) >= 3.0);
                if contrast(cyan, bg) >= 3.0 {
                    assert_eq!([r, g, b], cyan);
                }
            }
        }
    }
}
