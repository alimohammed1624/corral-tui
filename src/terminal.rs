//! Both PTY streams and server-rendered grids expose the same read-only viewport.
use crate::{
    backend::*,
    clean,
    graphics::{Graphics, Parser, Part},
};
use alacritty_terminal::{
    Term,
    event::{Event as VtEvent, EventListener, WindowSize},
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point},
    term::{Config, Osc52, TermMode as Mode, cell::Flags},
    vte,
    vte::ansi::{Color as VtColor, CursorShape, Processor, Rgb},
};
use ratatui::style::{Color, Modifier, Style};
use std::{cell::RefCell, rc::Rc, time::Instant};
use unicode_width::UnicodeWidthStr;

impl Dimensions for Size {
    fn screen_lines(&self) -> usize {
        self.rows as usize
    }
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }
    fn columns(&self) -> usize {
        self.cols as usize
    }
}
#[derive(Clone, Default)]
struct Listener(Rc<RefCell<Vec<VtEvent>>>);
impl EventListener for Listener {
    fn send_event(&self, event: VtEvent) {
        self.0.borrow_mut().push(event)
    }
}
// Alacritty exposes its history size but not margin changes, alternate-buffer
// clears or individual scroll operations. Stop at those VT boundaries so we
// can use the real cursor immediately before dispatching the final byte.
enum Effect {
    Index,
    ReverseIndex,
    Scroll(i32),
    Lines(i32),
    Margins(i32, i32),
    Clear,
    ClearHistory,
    Reset,
    Switch,
}
#[derive(Default)]
struct Observe(Option<Effect>);
impl vte::Perform for Observe {
    fn terminated(&self) -> bool {
        self.0.is_some()
    }
    fn execute(&mut self, b: u8) {
        if matches!(b, 10..=12) {
            self.0 = Some(Effect::Index)
        }
    }
    fn esc_dispatch(&mut self, intermediate: &[u8], ignore: bool, b: u8) {
        if ignore || !intermediate.is_empty() {
            return;
        }
        self.0 = match b {
            b'D' | b'E' => Some(Effect::Index),
            b'M' => Some(Effect::ReverseIndex),
            b'c' => Some(Effect::Reset),
            _ => None,
        };
    }
    fn csi_dispatch(&mut self, params: &vte::Params, intermediate: &[u8], ignore: bool, c: char) {
        if ignore {
            return;
        }
        if intermediate == b"?"
            && matches!(c, 'h' | 'l')
            && params.iter().any(|n| matches!(n, [47 | 1047 | 1049]))
        {
            self.0 = Some(Effect::Switch);
            return;
        }
        if !intermediate.is_empty() {
            return;
        }
        let mut fields = params.iter().map(|f| i32::from(f[0]));
        let n = fields.next().unwrap_or(0);
        self.0 = match c {
            'J' if n == 2 => Some(Effect::Clear),
            'J' if n == 3 => Some(Effect::ClearHistory),
            'r' => Some(Effect::Margins(n.max(1) - 1, fields.next().unwrap_or(0))),
            'S' => Some(Effect::Scroll(n.max(1))),
            'T' => Some(Effect::Scroll(-n.max(1))),
            'L' => Some(Effect::Lines(-n.max(1))),
            'M' => Some(Effect::Lines(n.max(1))),
            _ => None,
        };
    }
}

struct Snapshot {
    cells: Vec<Cell>,
    size: Size,
    cursor: Option<Cursor>,
    modes: Modes,
}
pub struct Screen {
    term: Term<Listener>,
    parser: Processor,
    events: Listener,
    apc: Parser,
    pub graphics: Graphics,
    primary: Option<Graphics>,
    observer: vte::Parser,
    margins: std::ops::Range<i32>,
    snapshot: Option<Snapshot>,
    pub title: String,
    pub bell: bool,
    pub size: Size,
}
fn bounded(mut s: Size) -> Size {
    s.cols = s.cols.clamp(2, 2048);
    s.rows = s.rows.clamp(1, 1024);
    s
}
impl Screen {
    pub fn new(size: Size) -> Self {
        let size = bounded(size);
        let events = Listener::default();
        let config = Config {
            kitty_keyboard: true,
            osc52: Osc52::Disabled,
            scrolling_history: 5000,
            ..Default::default()
        };
        Self {
            term: Term::new(config, &size, events.clone()),
            parser: Processor::new(),
            events,
            apc: Parser::default(),
            graphics: Graphics::default(),
            observer: vte::Parser::new(),
            margins: 0..i32::from(size.rows),
            primary: None,
            snapshot: None,
            title: String::new(),
            bell: false,
            size,
        }
    }
    pub fn resize(&mut self, size: Size) {
        let size = bounded(size);
        if size == self.size {
            return;
        }
        // Shrinking pushes lines up only when needed to keep the cursor
        // visible. Growing pulls from history. Width reflow can change the
        // *history length* without moving a single row on the visible page.
        let shift = if size.rows > self.size.rows {
            -i32::from(size.rows - self.size.rows).min(self.term.history_size() as i32)
        } else {
            (self.term.grid().cursor.point.line.0 + 1 - i32::from(size.rows)).max(0)
        };
        self.term.resize(size);
        self.margins = 0..i32::from(size.rows);
        self.graphics.scroll(shift, self.modes().alternate);
        self.size = size;
    }
    pub fn scroll(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines))
    }
    pub fn bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom)
    }
    pub fn offset(&self) -> usize {
        if self.snapshot.is_some() {
            0
        } else {
            self.term.grid().display_offset()
        }
    }
    pub fn modes(&self) -> Modes {
        if let Some(s) = &self.snapshot {
            return s.modes;
        }
        let m = self.term.mode();
        Modes {
            application_cursor: m.contains(Mode::APP_CURSOR),
            bracketed_paste: m.contains(Mode::BRACKETED_PASTE),
            alternate: m.contains(Mode::ALT_SCREEN),
            focus: m.contains(Mode::FOCUS_IN_OUT),
            sgr_mouse: m.contains(Mode::SGR_MOUSE),
            utf8_mouse: m.contains(Mode::UTF8_MOUSE),
            mouse: if m.contains(Mode::MOUSE_MOTION) {
                Mouse::Motion
            } else if m.contains(Mode::MOUSE_DRAG) {
                Mouse::Drag
            } else if m.contains(Mode::MOUSE_REPORT_CLICK) {
                Mouse::Click
            } else {
                Mouse::Off
            },
            keyboard: ((m.bits() & Mode::KITTY_KEYBOARD_PROTOCOL.bits())
                >> Mode::DISAMBIGUATE_ESC_CODES.bits().trailing_zeros())
                as u8,
        }
    }
    pub fn cursor(&self) -> Option<Cursor> {
        if let Some(s) = &self.snapshot {
            return s.cursor;
        }
        let point = self.term.grid().cursor.point;
        let style = self.term.cursor_style();
        if self.offset() != 0 || !self.term.mode().contains(Mode::SHOW_CURSOR) {
            return None;
        }
        let shape = match style.shape {
            CursorShape::Underline => Shape::Underline,
            CursorShape::Beam => Shape::Bar,
            CursorShape::Hidden => return None,
            _ => Shape::Block,
        };
        Some(Cursor {
            x: point.column.0 as u16,
            y: point.line.0 as u16,
            shape,
            blinking: style.blinking,
        })
    }
    fn advance(&mut self, bytes: &[u8]) {
        for line in bytes.split_inclusive(|b| matches!(b, 10..=12)) {
            let mut rest = line;
            while !rest.is_empty() {
                let mut observe = Observe::default();
                let n = self.observer.advance_until_terminated(&mut observe, rest);
                let (chunk, tail) = rest.split_at(n);
                rest = tail;
                if let Some(effect) = observe.0 {
                    self.text(&chunk[..n - 1]);
                    let before = self.term.grid().cursor.point.line.0;
                    let alt = self.modes().alternate;
                    self.parser.advance(&mut self.term, &chunk[n - 1..]);
                    self.placement_effect(effect, before, alt);
                } else {
                    self.text(chunk);
                }
            }
        }
    }
    fn text(&mut self, bytes: &[u8]) {
        // Autowrap may scroll even when there is no explicit index command.
        let history = self.term.history_size();
        self.parser.advance(&mut self.term, bytes);
        let delta = self.term.history_size() as i32 - history as i32;
        if delta > 0 {
            self.scroll_images(self.margins.start, delta)
        }
    }
    fn scroll_images(&mut self, top: i32, lines: i32) {
        let alt = self.modes().alternate;
        let bottom = self.margins.end;
        if top == 0 && bottom == i32::from(self.size.rows) && lines > 0 && !alt {
            self.graphics.scroll(lines.min(bottom), false);
        } else {
            self.graphics
                .scroll_region(top, bottom, lines.clamp(top - bottom, bottom - top), alt)
        }
    }
    fn placement_effect(&mut self, effect: Effect, y: i32, alt: bool) {
        let top = self.margins.start;
        let rows = i32::from(self.size.rows);
        match effect {
            Effect::Index if y + 1 == self.margins.end => self.scroll_images(top, 1),
            Effect::ReverseIndex if y == top => self.scroll_images(top, -1),
            Effect::Lines(n) if self.margins.contains(&y) => self.scroll_images(y, n),
            Effect::Scroll(n) => self.scroll_images(top, n),
            Effect::Margins(start, end) => {
                let end = if end == 0 { rows } else { end.min(rows) };
                if start + 1 < end {
                    self.margins = start..end
                }
            }
            Effect::Clear => self.graphics.clear_screen(alt),
            Effect::ClearHistory => self.graphics.clear_history(),
            Effect::Reset => {
                self.graphics = Graphics::default();
                self.primary = None;
                self.margins = 0..rows;
            }
            Effect::Switch if alt != self.modes().alternate => {
                if alt {
                    self.graphics = self.primary.take().unwrap_or_default()
                } else {
                    self.primary = Some(std::mem::take(&mut self.graphics))
                }
            }
            _ => {}
        }
    }
    pub fn timeout(&mut self) -> Option<Vec<u8>> {
        if self
            .parser
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|t| t <= Instant::now())
        {
            self.parser.stop_sync(&mut self.term);
            Some(self.drain())
        } else {
            None
        }
    }
    fn drain(&mut self) -> Vec<u8> {
        let mut bytes = vec![];
        for event in self.events.0.borrow_mut().drain(..) {
            match event {
                VtEvent::PtyWrite(s) => bytes.extend(s.into_bytes()),
                VtEvent::TextAreaSizeRequest(reply) => bytes.extend(
                    reply(WindowSize {
                        num_lines: self.size.rows,
                        num_cols: self.size.cols,
                        cell_width: self.size.cell_width,
                        cell_height: self.size.cell_height,
                    })
                    .into_bytes(),
                ),
                VtEvent::ColorRequest(i, reply) if i < 269 => {
                    let color = self.term.colors()[i].unwrap_or_else(|| default_color(i));
                    bytes.extend(reply(color).into_bytes())
                }
                VtEvent::Title(title) => self.title = clean(&title),
                VtEvent::ResetTitle => self.title.clear(),
                VtEvent::Bell => self.bell = true,
                _ => {}
            }
        }
        bytes
    }
    /// Return terminal replies for live data only. Never answer historical queries.
    pub fn apply(&mut self, output: Output) -> Vec<u8> {
        let live = matches!(output, Output::Live(_));
        let mut reply = vec![];
        match output {
            Output::Reset(size) => *self = Self::new(size),
            Output::Grid(grid) => self.patch(grid),
            Output::Replay(bytes) | Output::Live(bytes) => {
                self.snapshot = None;
                for part in self.apc.push(&bytes) {
                    match part {
                        Part::Text(text) => self.advance(&text),
                        Part::Graphics(body) => {
                            reply.extend(self.drain());
                            let p = self.term.grid().cursor.point;
                            let cmd = self.graphics.command(
                                &body,
                                (p.column.0 as u16, p.line.0 as u16),
                                self.size,
                                self.modes().alternate,
                            );
                            reply.extend(cmd.reply);
                            if let Some((cols, rows)) = cmd.advance {
                                let mut move_by =
                                    vec![
                                        b'\n';
                                        usize::from(rows.min(self.size.rows).saturating_sub(1))
                                    ];
                                move_by.extend(format!("\x1b[{cols}C").into_bytes());
                                self.advance(&move_by)
                            }
                        }
                    }
                }
            }
        }
        reply.extend(self.drain());
        if live { reply } else { vec![] }
    }
    fn patch(&mut self, grid: Grid) {
        let size = bounded(grid.size);
        if grid.full || self.snapshot.as_ref().is_none_or(|s| s.size != size) {
            self.snapshot = Some(Snapshot {
                size,
                cells: vec![Cell::default(); size.columns() * size.screen_lines()],
                cursor: None,
                modes: Modes::default(),
            });
        }
        let s = self.snapshot.as_mut().unwrap();
        s.cursor = grid.cursor;
        s.modes = grid.modes;
        for run in grid.runs {
            if run.y >= size.rows || run.x >= size.cols {
                continue;
            }
            let i = run.y as usize * size.columns() + run.x as usize;
            for (dest, mut cell) in s.cells[i..]
                .iter_mut()
                .take((size.cols - run.x) as usize)
                .zip(run.cells)
            {
                cell.text = clean(&cell.text);
                if cell.text.width() > 2 || cell.text.contains('\u{10eeee}') {
                    cell.text = "�".into()
                }
                *dest = cell;
            }
        }
    }
    pub fn cell(&self, x: u16, y: u16, kitty: bool) -> Cell {
        if let Some(s) = &self.snapshot {
            if x >= s.size.cols || y >= s.size.rows {
                return Cell::default();
            }
            return s.cells[y as usize * s.size.columns() + x as usize].clone();
        }
        if x >= self.size.cols || y >= self.size.rows {
            return Cell::default();
        }
        let line = Line(i32::from(y) - self.offset() as i32);
        let c = &self.term.grid()[line][Column(x as usize)];
        if c.flags.contains(Flags::WIDE_CHAR_SPACER) {
            return Cell::default();
        }
        let mut style = Style::default().fg(self.color(c.fg)).bg(self.color(c.bg));
        if let Some(ul) = c.underline_color() {
            style = style.underline_color(self.color(ul))
        }
        for (flag, modifier) in [
            (Flags::BOLD, Modifier::BOLD),
            (Flags::DIM, Modifier::DIM),
            (Flags::ITALIC, Modifier::ITALIC),
            (Flags::ALL_UNDERLINES, Modifier::UNDERLINED),
            (Flags::INVERSE, Modifier::REVERSED),
            (Flags::STRIKEOUT, Modifier::CROSSED_OUT),
        ] {
            if c.flags.intersects(flag) {
                style = style.add_modifier(modifier)
            }
        }
        let mut text = if !crate::printable(c.c) || c.flags.contains(Flags::HIDDEN) {
            " ".to_string()
        } else {
            c.c.to_string()
        };
        if let Some(extra) = c.zerowidth() {
            text.extend(
                extra
                    .iter()
                    .copied()
                    .filter(|&c| crate::printable(c))
                    .take(32),
            )
        }
        if c.c == '\u{10eeee}' {
            let id = color_code(c.fg);
            let p = c.underline_color().map_or(0, color_code);
            if kitty && let Some((image, placement)) = self.graphics.virtual_ids(id, p) {
                style = style.fg(rgb(image)).underline_color(rgb(placement));
                text = text.chars().take(3).collect();
            } else {
                // A virtual placement is a grid of placeholder glyphs. Show
                // one short label at its origin on non-graphics terminals.
                let mark = c.zerowidth().unwrap_or_default();
                let label = if self.graphics.virtual_ids(id, p).is_some()
                    && mark.first() == Some(&'\u{305}')
                {
                    mark.get(1)
                        .and_then(|m| {
                            "\u{305}\u{30d}\u{30e}\u{310}\u{312}\u{33d}\u{33e}"
                                .chars()
                                .position(|c| c == *m)
                        })
                        .and_then(|index| "[image]".chars().nth(index))
                } else {
                    None
                };
                text = label.unwrap_or(' ').to_string();
                style = Style::default().fg(Color::DarkGray)
            }
        }
        Cell { text, style }
    }
    fn color(&self, c: VtColor) -> Color {
        let index = match c {
            VtColor::Spec(v) => return Color::Rgb(v.r, v.g, v.b),
            VtColor::Indexed(i) => i as usize,
            VtColor::Named(n) => n as usize,
        };
        match self.term.colors()[index] {
            Some(v) => Color::Rgb(v.r, v.g, v.b),
            None if index < 256 => Color::Indexed(index as u8),
            None if (259..267).contains(&index) => Color::Indexed((index - 259) as u8),
            _ => Color::Reset,
        }
    }
    /// Selection endpoints are rows relative to the bottom viewport. Negative
    /// values address history even after the selection has moved off-screen.
    pub fn selection(&self, a: i32, b: i32) -> String {
        let min = -(self.term.history_size() as i32);
        let max = i32::from(self.size.rows - 1);
        let start = a.min(b).clamp(min, max);
        let end = a.max(b).clamp(min, max);
        if self.snapshot.is_some() {
            return (start.max(0)..=end)
                .map(|y| self.line(y as u16))
                .collect::<Vec<_>>()
                .join("\n");
        }
        self.term.bounds_to_string(
            Point::new(Line(start), Column(0)),
            Point::new(Line(end), self.term.last_column()),
        )
    }
    pub fn line(&self, y: u16) -> String {
        let mut text = String::new();
        let mut x = 0;
        while x < self.size.cols {
            let cell = self.cell(x, y, false);
            text.push_str(if cell.text.is_empty() {
                " "
            } else {
                &cell.text
            });
            x += if cell.text.width() == 2 { 2 } else { 1 };
        }
        text.trim_end().to_string()
    }
}
fn color_code(c: VtColor) -> u32 {
    match c {
        VtColor::Spec(v) => u32::from_be_bytes([0, v.r, v.g, v.b]),
        VtColor::Indexed(i) => i.into(),
        VtColor::Named(n) => n as u32,
    }
}
fn rgb(id: u32) -> Color {
    let [_, r, g, b] = id.to_be_bytes();
    Color::Rgb(r, g, b)
}
fn default_color(index: usize) -> Rgb {
    let [r, g, b] = match index {
        0..=15 => {
            let v = if index > 7 { 255 } else { 192 };
            if index == 8 {
                [128; 3]
            } else {
                [
                    v * (index as u8 & 1),
                    v * ((index >> 1) as u8 & 1),
                    v * ((index >> 2) as u8 & 1),
                ]
            }
        }
        16..=231 => {
            let i = index - 16;
            let component = |n: usize| {
                if n.is_multiple_of(6) {
                    0
                } else {
                    55 + 40 * (n % 6) as u8
                }
            };
            [component(i / 36), component(i / 6), component(i)]
        }
        232..=255 => [8 + 10 * (index - 232) as u8; 3],
        257 => [0; 3],
        _ => [224; 3],
    };
    Rgb { r, g, b }
}
