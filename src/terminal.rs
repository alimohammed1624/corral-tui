//! Both PTY streams and server-rendered grids expose the same read-only viewport.
use crate::{
    backend::*,
    clean,
    graphics::{Graphics, Parser, Part},
};
use alacritty_terminal::{
    Term,
    event::{Event as VtEvent, EventListener, WindowSize},
    grid::{Dimensions, Grid as VtGrid, Scroll},
    index::{Column, Line, Point},
    term::{
        Config, Osc52, TermMode as Mode,
        cell::{Flags, LineLength},
    },
    vte,
    vte::ansi::{Color as VtColor, CursorShape, Processor, Rgb},
};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use std::{cell::RefCell, rc::Rc, time::Instant};
use unicode_properties::{GeneralCategoryGroup, UnicodeEmoji, UnicodeGeneralCategory};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Terminal columns belong to the cluster's base. Summing the widths of
/// spacing marks or conjunct consonants overcounts many Indic graphemes.
pub(crate) fn cell_width(text: &str) -> usize {
    let mut chars = text.chars();
    let Some(base) = chars.next() else { return 0 };
    if ('\u{1f1e6}'..='\u{1f1ff}').contains(&base) {
        return 2;
    }
    if let Some(vs @ ('\u{fe0e}' | '\u{fe0f}')) = chars.next() {
        if vs == '\u{fe0e}' && base.is_emoji_char() {
            return 1;
        }
        return text[..base.len_utf8() + vs.len_utf8()].width().clamp(1, 2);
    }
    base.width().unwrap_or(0)
}
// Some spacing marks (notably Myanmar vowel signs) have a UAX #29
// boundary but still occupy the preceding cell in Kitty.
pub(crate) fn single_cluster(text: &str) -> bool {
    Span::raw(text)
        .styled_graphemes(Style::default())
        .skip(1)
        .all(|g| {
            g.symbol
                .chars()
                .all(|c| c.general_category_group() == GeneralCategoryGroup::Mark)
        })
}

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
mod vt;
#[derive(Clone, Copy)]
enum Effect {
    Modes {
        reverse: Option<bool>,
        origin_reset: bool,
        switch: Option<(u16, bool)>,
    },
    ReverseQuery,
    SoftReset,
    Color,
    CellPixels,
    Attributes(Flags, bool, Option<bool>),
    Save(bool),
    Charset(usize, bool),
    Shift(usize),
    EndBatch,
    Edit(char, usize),
    Relative(char, i32),
    TabMove(usize),
    Tab,
    Index,
    ReverseIndex,
    Scroll(i32),
    Lines(i32),
    Margins(i32, i32),
    Erase(char, u16, bool),
    Clear,
    ClearHistory,
    Reset,
}
#[derive(Default)]
struct Observe(Option<Effect>, Option<char>);
impl vte::Perform for Observe {
    fn terminated(&self) -> bool {
        self.0.is_some()
    }
    fn print(&mut self, c: char) {
        self.1 = Some(c);
    }
    fn execute(&mut self, b: u8) {
        if b == 9 {
            self.0 = Some(Effect::Tab);
        } else if matches!(b, 10..=12) {
            self.0 = Some(Effect::Index)
        } else if matches!(b, 14 | 15) {
            self.0 = Some(Effect::Shift(usize::from(b == 14)))
        }
    }
    fn esc_dispatch(&mut self, intermediate: &[u8], ignore: bool, b: u8) {
        if !ignore && matches!(intermediate, b"(" | b")") && matches!(b, b'A' | b'B' | b'0') {
            self.0 = Some(Effect::Charset(
                usize::from(intermediate == b")"),
                b == b'A',
            ));
            return;
        }
        if ignore || !intermediate.is_empty() {
            return;
        }
        self.0 = match b {
            b'D' | b'E' => Some(Effect::Index),
            b'M' => Some(Effect::ReverseIndex),
            b'7' | b'8' => Some(Effect::Save(b == b'7')),
            b'c' => Some(Effect::Reset),
            _ => None,
        };
    }
    fn osc_dispatch(&mut self, params: &[&[u8]], _: bool) {
        if matches!(params.first().copied(), Some(b"4" | b"10" | b"11" | b"12")) {
            self.0 = Some(Effect::Color);
        }
    }
    fn csi_dispatch(&mut self, params: &vte::Params, intermediate: &[u8], ignore: bool, c: char) {
        if ignore {
            return;
        }
        if intermediate == b"!" && c == 'p' {
            self.0 = Some(Effect::SoftReset);
        } else if intermediate == b"?$" && c == 'p' && params.iter().next() == Some(&[5][..]) {
            self.0 = Some(Effect::ReverseQuery);
        } else if intermediate == b"?" && matches!(c, 'h' | 'l') {
            self.0 = Some(Effect::Modes {
                origin_reset: c == 'l' && params.iter().any(|p| p == [6]),
                reverse: params.iter().any(|n| n == [5]).then_some(c == 'h'),
                switch: params
                    .iter()
                    .find(|n| matches!(*n, [47 | 1047 | 1048 | 1049]))
                    .map(|n| (n[0], c == 'h')),
            });
        }
        let private = intermediate == b"?" && matches!(c, 'J' | 'K');
        if !intermediate.is_empty() && !private {
            return;
        }
        if c == 'm' && params.iter().any(|v| matches!(v, [21 | 221 | 222])) {
            let mut clear = Flags::empty();
            let mut double = false;
            let mut bold = None;
            let mut args = params.iter();
            while let Some(arg) = args.next() {
                match arg {
                    [21] => double = true,
                    [0] => {
                        bold = Some(false);
                        double = false;
                    }
                    [22] => bold = Some(false),
                    [24] | [4, ..] => double = false,
                    [221] => bold = Some(false),
                    [222] => clear.insert(Flags::DIM),
                    [1] => bold = Some(true),
                    [2] => clear.remove(Flags::DIM),
                    [38 | 48 | 58] => {
                        let count = match args.next() {
                            Some([2]) => 3,
                            Some([5]) => 1,
                            _ => 0,
                        };
                        for _ in 0..count {
                            args.next();
                        }
                    }
                    _ => {}
                }
            }
            self.0 = Some(Effect::Attributes(clear, double, bold));
            return;
        }
        let mut fields = params.iter().map(|f| i32::from(f[0]));
        let n = fields.next().unwrap_or(0);
        self.0 = match c {
            'h' if params.iter().any(|p| p == [4]) => Some(Effect::EndBatch),
            // SGR reset clears the template, including the private WRITTEN
            // flag. Start a fresh text batch before the next printable cell.
            'm' if params.iter().any(|p| p == [0]) => Some(Effect::EndBatch),
            't' if n == 16 => Some(Effect::CellPixels),
            'K' if n <= 2 => Some(Effect::Erase(c, n as u16, private)),
            'J' if n <= 1 => Some(Effect::Erase(c, n as u16, private)),
            'P' | '@' | 'X' => Some(Effect::Edit(c, n.max(1) as usize)),
            's' | 'u' => Some(Effect::Save(c == 's')),
            'I' | 'Z' => Some(Effect::TabMove(if c == 'Z' {
                n.max(1) as usize
            } else {
                0
            })),
            'A' | 'B' | 'e' | 'E' | 'F' | 'G' | '`' => Some(Effect::Relative(c, n.max(1))),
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

// Buffer a synchronized update before *either* the grid or graphics parser
// consumes it. Otherwise Alacritty defers only its own writes, so the cursor
// used for a grapheme extension or image placement is a frame behind.
#[derive(Default)]
struct SyncBoundary(Option<bool>);
impl vte::Perform for SyncBoundary {
    fn terminated(&self) -> bool {
        self.0.is_some()
    }
    fn csi_dispatch(&mut self, params: &vte::Params, intermediate: &[u8], ignore: bool, c: char) {
        if !ignore
            && intermediate == b"?"
            && params.len() == 1
            && params.iter().next() == Some(&[2026][..])
            && matches!(c, 'h' | 'l')
        {
            self.0 = Some(c == 'h');
        }
    }
}
struct PendingFrame {
    deadline: Instant,
    data: Vec<u8>,
    live: bool,
}

#[derive(Clone)]
struct Snapshot {
    cells: Vec<Cell>,
    size: Size,
    cursor: Option<Cursor>,
    modes: Modes,
}
/// Startup replies are shared defaults. Pane-local OSC palette changes
/// remain in the individual VT, including across alternate-screen changes.
#[derive(Clone)]
pub struct Palette([Option<Rgb>; 259]);
impl Default for Palette {
    fn default() -> Self {
        Self([None; 259])
    }
}
impl Palette {
    pub fn rgb(&self, index: usize) -> Option<[u8; 3]> {
        self.0.get(index)?.map(|c| [c.r, c.g, c.b])
    }
    pub fn record(&mut self, response: &[u8]) -> Option<()> {
        let mut fields = std::str::from_utf8(response).ok()?.split(';');
        let index = match fields.next()? {
            "4" => fields.next()?.parse::<u8>().ok()? as usize,
            "10" => 256,
            "11" => 257,
            "12" => 258,
            _ => return None,
        };
        let mut components = fields.next()?.strip_prefix("rgb:")?.split('/');
        let mut channel = || {
            let value = components.next()?;
            if !(1..=4).contains(&value.len()) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let n = u32::from_str_radix(value, 16).ok()?;
            let max = (1u32 << (4 * value.len())) - 1;
            Some(((n * 255 + max / 2) / max) as u8)
        };
        let color = Rgb {
            r: channel()?,
            g: channel()?,
            b: channel()?,
        };
        if fields.next().is_some() || components.next().is_some() {
            return None;
        }
        self.0[index] = Some(color);
        Some(())
    }
}
const HISTORY: usize = 5000;
// Alacritty 0.26 leaves the high bit free. Printed spaces inherit the
// template flag, while erased cells and unwritten padding start empty.
const WRITTEN: Flags = Flags::from_bits_retain(1 << 15);
const _: () = assert!(!Flags::all().intersects(WRITTEN));
fn written_width(
    row: &alacritty_terminal::grid::Row<alacritty_terminal::term::cell::Cell>,
) -> usize {
    let used = row.line_length().0;
    row[..]
        .iter()
        .rposition(|c| c.flags.contains(WRITTEN))
        .map_or(used, |last| used.max(last + 1))
}
pub(crate) type Hit = ((i32, u16), (i32, u16));

#[derive(Default, Clone, Copy)]
pub(crate) struct CopyView {
    pub row: u16,
    pub column: u16,
    pub line_mode: bool,
    // Direction remains significant when reflow joins two rows.
    pub reverse: bool,
    pub offscreen: i32,
    pub anchor: Option<i32>,
    // A previously whole row can occupy part of a row after reflow.
    pub columns: Option<(u16, u16)>,
}
impl CopyView {
    pub fn location(self, offset: usize) -> i32 {
        i32::from(self.row) + self.offscreen - offset as i32
    }
    pub fn mark(&mut self, offset: usize, line: bool) {
        self.anchor = Some(self.location(offset));
        self.line_mode = line;
        self.reverse = false;
        self.columns = (!line).then_some((self.column, self.column));
    }
    pub fn extend(&mut self, offset: usize) {
        let Some(anchor) = self.anchor else { return };
        let row = self.location(offset);
        if self.line_mode {
            self.columns = None;
            self.reverse = row < anchor;
        } else if let Some((left, right)) = self.columns {
            let fixed = if self.reverse { right } else { left };
            self.reverse = (row, self.column) < (anchor, fixed);
            self.columns = Some(if self.reverse {
                (self.column, fixed)
            } else {
                (fixed, self.column)
            });
        }
    }
}
pub struct Screen {
    frozen: bool,
    vt: vt::State,
    palette: Palette,
    reverse: bool,
    term: Term<Listener>,
    parser: Processor,
    events: Listener,
    apc: Parser,
    pub graphics: Graphics,
    primary: Option<Graphics>,
    observer: vte::Parser,
    sync_parser: vte::Parser,
    pending: Option<PendingFrame>,
    partial: Vec<u8>,
    margins: std::ops::Range<i32>,
    snapshot: Option<Snapshot>,
    pub title: String,
    pub bell: bool,
    pub(crate) quirks: TerminalQuirks,
    pub size: Size,
}
fn bounded(mut s: Size) -> Size {
    s.cols = s.cols.clamp(2, 2048);
    s.rows = s.rows.clamp(1, 1024);
    s
}
impl Screen {
    pub(crate) fn set_palette(&mut self, palette: Palette) {
        self.palette = palette;
    }
    pub fn new(size: Size) -> Self {
        Self::with_palette(size, Palette::default())
    }
    pub fn with_palette(size: Size, palette: Palette) -> Self {
        let size = bounded(size);
        let events = Listener::default();
        let config = Config {
            // HollowBlock is not a DECSCUSR choice. Use it to distinguish
            // the user's default from a program's explicit block request.
            default_cursor_style: vte::ansi::CursorStyle {
                shape: CursorShape::HollowBlock,
                blinking: false,
            },
            kitty_keyboard: true,
            osc52: Osc52::Disabled,
            scrolling_history: HISTORY,
            ..Default::default()
        };
        Self {
            palette,
            reverse: false,
            frozen: false,
            vt: vt::State::default(),
            term: Term::new(config, &size, events.clone()),
            parser: Processor::new(),
            events,
            apc: Parser::default(),
            graphics: Graphics::default(),
            observer: vte::Parser::new(),
            sync_parser: vte::Parser::new(),
            pending: None,
            partial: vec![],
            margins: 0..i32::from(size.rows),
            primary: None,
            snapshot: None,
            title: String::new(),
            bell: false,
            quirks: TerminalQuirks::default(),
            size,
        }
    }
    /// One read-only page and its history. The live parser, VT replies and
    /// alternate buffer stay with the attached pane. Image bytes are shared.
    pub(crate) fn freeze(&self) -> Self {
        use vte::ansi::Handler;
        let mut copy = Self::with_palette(self.size, self.palette.clone());
        copy.frozen = true;
        copy.quirks = self.quirks;
        copy.reverse = self.reverse;
        copy.snapshot = self.snapshot.clone();
        copy.title.clone_from(&self.title);
        *copy.term.grid_mut() = self.term.grid().clone();
        copy.term.grid_mut().update_history(HISTORY);
        for i in 0..259 {
            if let Some(rgb) = self.term.colors()[i] {
                copy.term.set_color(i, rgb);
            }
        }
        copy.graphics = self.graphics.frozen(self.modes().alternate);
        copy
    }
    pub fn resize(&mut self, size: Size) {
        let size = bounded(size);
        if size == self.size {
            return;
        }
        // Alternate pages never rewrap. On the primary page a pin beyond
        // the new margin may follow a glyph onto the next row instead.
        let alternate = self.term.mode().contains(Mode::ALT_SCREEN);
        if self.quirks.clamp_image_columns && !self.frozen && size.cols < self.size.cols {
            if alternate {
                self.graphics.clamp_columns(size.cols);
            }
            if let Some(page) = &mut self.vt.images {
                page.clamp_columns(size.cols);
            }
        }
        if alternate {
            // Term::resize always pulls history into the inactive primary
            // grid. Resize that page with the same rules as a visible one.
            // swap_alt clears the alternate grid on entry, so park its cells.
            let mut alternate = std::mem::replace(
                self.term.grid_mut(),
                alacritty_terminal::grid::Grid::new(1, 2, 0),
            );
            self.term.swap_alt();
            let images = std::mem::take(&mut self.graphics);
            self.graphics = self.primary.take().unwrap_or_default();
            self.resize_primary(size, true);
            self.primary = Some(std::mem::replace(&mut self.graphics, images));
            self.term.swap_alt();
            let point = alternate.cursor.point;
            let pending_wrap = alternate.cursor.input_needs_wrap;
            let last = (point.line.0 + 1..alternate.screen_lines() as i32)
                .rev()
                .find(|&n| alternate[Line(n)].line_length().0 > 0)
                .unwrap_or(point.line.0);
            let shift = (last + 1 - i32::from(size.rows)).max(0);
            if shift > 0 {
                alternate.cursor.point.line = Line(last);
            }
            alternate.resize(false, size.screen_lines(), size.columns());
            if point.line.0 < shift {
                // Both servers home a cursor whose row was discarded,
                // then advance past the last glyph if a wrap was pending.
                alternate.cursor.point = Point::new(Line(0), Column(usize::from(pending_wrap)));
                alternate.cursor.input_needs_wrap = false;
            } else {
                alternate.cursor.point.line = Line(point.line.0 - shift);
            }
            self.graphics.scroll(shift, true);
            *self.term.grid_mut() = alternate;
            return;
        }
        self.resize_primary(size, false);
    }
    fn resize_primary(&mut self, size: Size, saved: bool) {
        if self.frozen || self.size.cols != size.cols {
            self.reflow(size, saved);
            self.margins = 0..i32::from(size.rows);
            self.size = size;
            return;
        }
        // Both servers anchor a growing primary page at the top unless
        // the cursor was on the bottom row. On shrink, discard trailing
        // blank rows first and preserve text below the cursor.
        let old = i32::from(self.size.rows);
        let new = i32::from(size.rows);
        let point = self.term.grid().cursor.point;
        let mut shift = 0;
        let mut restore = None;
        if new > old && self.term.history_size() > 0 && point.line.0 + 1 < old {
            let grid = self.term.grid_mut();
            let saved = grid.saved_cursor.point;
            let offset = grid.display_offset();
            grid.update_history(HISTORY + (new - old) as usize);
            let mut added = new - old;
            while added > 0 {
                let n = added.min(old);
                grid.scroll_up(&(Line(0)..Line(old)), n as usize);
                added -= n;
            }
            restore = Some((point, saved, offset));
        } else if new > old {
            shift = -(new - old).min(self.term.history_size() as i32);
        } else if new < old {
            let last = (point.line.0 + 1..old)
                .rev()
                .find(|&n| self.term.grid()[Line(n)].line_length().0 > 0)
                .unwrap_or(point.line.0);
            shift = (last + 1 - new).max(0);
            if shift > 0 {
                self.term.grid_mut().cursor.point.line = Line(last);
            }
        }
        self.term.resize(size);
        if let Some((point, saved, offset)) = restore {
            let grid = self.term.grid_mut();
            grid.update_history(HISTORY);
            grid.saved_cursor.point.line = saved.line;
            grid.cursor.point.line = point.line;
            grid.scroll_display(Scroll::Delta(offset as i32 - grid.display_offset() as i32));
        } else if shift > 0 {
            if point.line.0 < shift {
                self.term.grid_mut().cursor.point = Point::default();
            } else {
                self.term.grid_mut().cursor.point.line = Line(point.line.0 - shift);
            }
        }
        self.margins = 0..i32::from(size.rows);
        self.graphics.scroll(shift, self.modes().alternate);
        self.size = size;
    }
    // Rewrap history and the *used* primary page together. Alacritty
    // anchors the entire grid to its bottom edge, including unused rows.
    // That scrolls text into history too early when a split narrows a pane.
    fn reflow(&mut self, size: Size, saved: bool) {
        let mut source = std::mem::replace(
            self.term.grid_mut(),
            VtGrid::new(self.size.screen_lines(), self.size.columns(), 0),
        );
        // Maintain the VT's tab stops, margins, damage and inactive page.
        self.term.resize(size);
        let height = i32::from(size.rows);
        let width = size.columns();
        // The copy grid has no incoming rows. Allow its existing cells to
        // wrap beyond the live history limit when the viewport narrows.
        let history = if self.frozen {
            source.total_lines() * (source.columns() / (width - 1) + 1)
        } else {
            HISTORY
        };
        let mut dest = VtGrid::<alacritty_terminal::term::cell::Cell>::new(
            size.screen_lines(),
            width,
            history,
        );
        let point = source.cursor.point;
        let last = (point.line.0 + 1..i32::from(self.size.rows))
            .rev()
            .find(|&y| source[Line(y)].line_length().0 != 0)
            .unwrap_or(point.line.0);
        let mut cursor = Point::default();
        let mut saved_padding = None;
        let pending_wrap = source.cursor.input_needs_wrap;
        let mut pins = self.graphics.primary_pins().into_iter().peekable();
        let topmost = source.topmost_line().0;
        // A partially visible image can begin above the retained history.
        while let Some(pin) = pins.next_if(|p| p.y < topmost) {
            pin.y -= topmost;
        }
        let mut viewed = 0;
        let (mut row, mut col) = (0i32, 0);
        let mut original_continuation = false;
        let advance = |grid: &mut VtGrid<_>, row: &mut i32| {
            *row += 1;
            if *row >= height {
                grid.scroll_up(&(Line(0)..Line(height)), 1);
            }
        };
        let last_col = source.last_column();
        let view = -(source.display_offset() as i32);
        // Count continuations in the viewport, including a first row
        // whose preceding wrap is just inside scrollback.
        let continuations =
            |grid: &VtGrid<alacritty_terminal::term::cell::Cell>, start: i32, end: i32| {
                ((start - 1).max(grid.topmost_line().0)..end)
                    .filter(|&idx| {
                        grid[Line(idx)][grid.last_column()]
                            .flags
                            .contains(Flags::WRAPLINE)
                    })
                    .count() as i32
            };
        // Narrowing reflows at the new height. Widening reflows first
        // at the existing height. Account for the rows pulled into view
        // by a height increase when the cursor was on the last row.
        let narrow = width < self.size.columns();
        let old_height = i32::from(self.size.rows);
        let bottom_growth = height > old_height && point.line.0 + 1 == old_height;
        let start = if narrow && bottom_growth {
            old_height - height
        } else {
            0
        };
        let before = continuations(&source, start, point.line.0);
        for y in source.topmost_line().0..=last {
            let line = &mut source[Line(y)];
            let end_flags = line[last_col].flags;
            let wraps = end_flags.contains(Flags::WRAPLINE);
            let mut len = written_width(line);
            if len > 0
                && len <= last_col.0
                && line[Column(len - 1)].flags.contains(Flags::WIDE_CHAR)
            {
                len += 1;
            }
            let printed = len;
            let row_start = row + i32::from(col == width);
            let col_start = col % width;
            if y == point.line.0 {
                // A DECSC cursor saved by 1049 tracks a printed glyph.
                // In trailing padding it tracks the start of its old row
                // plus a column offset, clamped to the new right margin.
                if saved && point.column.0 >= len && !pending_wrap {
                    saved_padding = Some(Point::new(
                        Line(row_start),
                        Column((col_start + point.column.0).min(width - 1)),
                    ));
                }
                len = len.max(point.column.0 + 1);
            }
            if y == view {
                viewed = row_start;
            }
            for x in 0..len {
                let mut cell = std::mem::take(&mut line[Column(x)]);
                if cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                if col == width || col == width - 1 && cell.flags.contains(Flags::WIDE_CHAR) {
                    let end = &mut dest[Line(row.min(height - 1))][Column(width - 1)];
                    if col < width {
                        end.flags.insert(Flags::LEADING_WIDE_CHAR_SPACER);
                    }
                    end.flags.insert(Flags::WRAPLINE);
                    advance(&mut dest, &mut row);
                    col = 0;
                }
                // Follow the same glyph as the cursor, including wide-cell
                // wraps. Multiple placements may share one source cell.
                while let Some(pin) = pins.next_if(|p| p.y == y && p.x as usize == x && x < printed)
                {
                    pin.y = row;
                    pin.x = col as i32;
                }
                if point == Point::new(Line(y), Column(x)) {
                    cursor = Point::new(Line(row), Column(col));
                }
                cell.flags.remove(Flags::WRAPLINE);
                dest[Line(row.min(height - 1))][Column(col)] = cell;
                col += 1;
            }
            // Like a saved cursor, a pin in unwritten padding is relative
            // to the start of this physical row. It cannot force a wrap.
            while let Some(pin) = pins.next_if(|p| p.y == y) {
                pin.y = row_start;
                pin.x += col_start as i32;
            }
            // On both servers a continuation erased by ED/EL contributes
            // zero cells. A continuation containing typed spaces still
            // ends the logical line, keeping the next row separate.
            if original_continuation && len == 0 {
                original_continuation = false;
                continue;
            }
            original_continuation = wraps && end_flags.contains(WRITTEN);
            if !wraps && y != last {
                advance(&mut dest, &mut row);
                col = 0;
            }
        }
        // Empty rows below the cursor are not copied into the text grid.
        for pin in pins {
            pin.y += row - last;
        }
        if self.quirks.clamp_image_columns && !self.frozen {
            self.graphics.clamp_columns(size.cols);
        }
        // Count additional wraps above the cursor, including those
        // newly brought on screen from reflowed history. The viewport
        // cannot cut into used rows merely to preserve a cursor offset.
        let first = (row + 1 - height).max(0);
        let wrap_start = if narrow {
            first
        } else {
            (row + 1 - old_height).max(0)
        };
        let after = continuations(&dest, wrap_start - first, cursor.line.0 - first);
        let anchor = if bottom_growth && (!narrow || self.quirks.pull_history_on_narrow_growth) {
            0
        } else {
            cursor.line.0 - point.line.0 - (after - before).max(0)
        };
        let top = (row + 1 - height).max(anchor).max(0);
        while row + 1 < top + height {
            advance(&mut dest, &mut row);
        }
        if source.display_offset() != 0 {
            dest.scroll_display(Scroll::Delta((top - viewed).max(0)));
        }
        dest.cursor = source.cursor;
        let cursor = saved_padding.unwrap_or(cursor);
        dest.cursor.point = if cursor.line.0 < top {
            Point::default()
        } else {
            Point::new(Line(cursor.line.0 - top), cursor.column)
        };
        // A pending wrap represents the insertion point after the final
        // printed cell. It can become an ordinary column after reflow.
        if dest.cursor.input_needs_wrap && cursor.line.0 >= top && cursor.column.0 + 1 < width {
            dest.cursor.point.column.0 += 1;
            dest.cursor.input_needs_wrap = false;
        }
        dest.cursor.input_needs_wrap &= cursor.line.0 >= top;
        dest.saved_cursor = source.saved_cursor;
        dest.saved_cursor.point.column.0 = dest.saved_cursor.point.column.0.min(width - 1);
        dest.saved_cursor.point.line.0 = dest.saved_cursor.point.line.0.min(height - 1);
        self.graphics.scroll(top, false);
        *self.term.grid_mut() = dest;
    }
    fn track_endpoint(&mut self, target: i32, row: &mut u16, offscreen: &mut i32) {
        if *offscreen == 0 {
            self.show_row(target, row);
        } else {
            let pos = target + self.offset() as i32;
            *row = pos.clamp(0, i32::from(self.size.rows) - 1) as u16;
            *offscreen = pos - i32::from(*row);
        }
    }
    pub(crate) fn show_row(&mut self, target: i32, row: &mut u16) {
        let desired = i32::from((*row).min(self.size.rows - 1)) - target;
        let delta = desired - self.offset() as i32;
        if delta != 0 {
            self.scroll(delta);
        }
        *row = (target + self.offset() as i32).clamp(0, i32::from(self.size.rows - 1)) as u16;
    }
    // Logical line and cell offset at the beginning of each physical row.
    // Wide-character padding at a wrap boundary consumes no source cell.
    fn reflow_map(&self) -> Vec<(usize, usize)> {
        let mut pos = (0, 0);
        (self.term.topmost_line().0..=self.term.bottommost_line().0)
            .map(|y| {
                let current = pos;
                let flags = self.term.grid()[Line(y)][self.term.last_column()].flags;
                if flags.contains(Flags::WRAPLINE) {
                    pos.1 += self.term.columns()
                        - usize::from(flags.contains(Flags::LEADING_WIDE_CHAR_SPACER));
                } else {
                    pos = (pos.0 + 1, 0);
                }
                current
            })
            .collect()
    }
    pub(crate) fn resize_copy(&mut self, size: Size, view: &mut CopyView) -> bool {
        if bounded(size) == self.size {
            return true;
        }
        let before = self.reflow_map();
        let CopyView {
            row,
            anchor,
            offscreen,
            columns,
            column,
            reverse,
            ..
        } = view;
        let cursor = i32::from(*row) + *offscreen - self.offset() as i32;
        let top = self.term.topmost_line().0;
        let mark = anchor.unwrap_or(cursor);
        let (Some(mut from), Some(mut to)) = (
            before.get((cursor.min(mark) - top) as usize).copied(),
            before.get((cursor.max(mark) - top) as usize).copied(),
        ) else {
            self.resize(size);
            return false;
        };

        // Project both inclusive endpoints, excluding virtual wrap padding.
        if anchor.is_some() {
            let (left, right) = columns.unwrap_or((0, self.size.cols - 1));
            from.1 += usize::from(left);
            to.1 += self.copy_end(cursor.max(mark), right);
        } else {
            from.1 += usize::from(*column);
            to = from;
        }
        self.resize(size);
        let after = self.reflow_map();
        let lost = if !self.frozen && self.term.history_size() == HISTORY {
            before
                .last()
                .unwrap()
                .0
                .saturating_sub(after.last().unwrap().0)
        } else {
            0
        };
        let project = |(n, offset): (usize, usize)| -> Option<(i32, u16)> {
            let line = n.checked_sub(lost)?;
            let index = after
                .partition_point(|&p| p <= (line, offset))
                .checked_sub(1)?;
            if after[index].0 != line {
                return None;
            }
            // A start in right-hand blank cells may fall just beyond a
            // now-full row. Clamping it onto the final glyph adds text.
            let col = (offset - after[index].1).min(self.term.columns()) as u16;
            Some((index as i32 + self.term.topmost_line().0, col))
        };
        let (Some((a, left)), Some((b, right))) = (project(from), project(to)) else {
            return false;
        };
        if from > to {
            // Just the padding before a wide glyph. The two boundaries
            // can project onto different rows, but contain no source cell.
            *column = left.min(self.size.cols - 1);
            *columns = Some((1, 0));
            *anchor = Some(a);
            self.track_endpoint(a, row, offscreen);
            return true;
        }
        *columns = anchor.map(|_| (left, right.min(self.size.cols - 1)));
        *column = (if *reverse { left } else { right }).min(self.size.cols - 1);
        let (target, other) = if *reverse { (a, b) } else { (b, a) };
        *anchor = anchor.map(|_| other);
        self.track_endpoint(target, row, offscreen);
        true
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
            alternate_scroll: m.contains(Mode::ALTERNATE_SCROLL),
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
            CursorShape::HollowBlock => Shape::Default,
            _ => Shape::Block,
        };
        Some(Cursor {
            x: point.column.0 as u16,
            y: point.line.0 as u16,
            shape,
            blinking: style.blinking,
        })
    }
    // Alacritty addresses scalar values, while the renderer addresses
    // grapheme clusters. Keep a split UTF-8 scalar together across PTY reads
    // so we can extend the preceding cell before the VT advances its cursor.
    fn advance(&mut self, mut bytes: &[u8], live: bool) {
        if !self.partial.is_empty() {
            let mut complete = std::mem::take(&mut self.partial);
            complete.extend_from_slice(bytes);
            self.advance(&complete, live);
            return;
        }
        while !bytes.is_empty() {
            let ascii = bytes.iter().take_while(|b| b.is_ascii()).count();
            if ascii > 0 {
                self.process(&bytes[..ascii], live);
                bytes = &bytes[ascii..];
                continue;
            }
            let n = match bytes[0] {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => 1,
            };
            let slice = &bytes[..n.min(bytes.len())];
            if let Err(e) = std::str::from_utf8(slice) {
                if e.error_len().is_none() {
                    self.partial.extend_from_slice(slice);
                    break;
                }
                self.process("�".as_bytes(), live);
                bytes = &bytes[e.error_len().unwrap()..];
                continue;
            }
            self.process(slice, live);
            bytes = &bytes[n..];
        }
    }
    // Reuse the VT's insert-mode, margins, autowrap and scrolling rules
    // when a cluster needs two columns but its leading scalar took one.
    fn reserve_wide(&mut self) -> Option<Point> {
        self.text("界".as_bytes());
        let grid = self.term.grid();
        let mut start = grid.cursor.point;
        start.column.0 = start
            .column
            .0
            .saturating_sub(if grid.cursor.input_needs_wrap { 1 } else { 2 });
        grid[start]
            .flags
            .contains(Flags::WIDE_CHAR)
            .then_some(start)
    }
    fn extend_cluster(&mut self, c: char) -> bool {
        if self.parser.sync_timeout().sync_timeout().is_some() {
            return false;
        }
        let grid = self.term.grid();
        let mut point = grid.cursor.point;
        if !grid.cursor.input_needs_wrap {
            if point.column.0 == 0 {
                return false;
            }
            point.column.0 -= 1;
        }
        if grid[point].flags.contains(Flags::WIDE_CHAR_SPACER) {
            point.column.0 = point.column.0.saturating_sub(1);
        }
        let prev = &grid[point];
        let extra = prev.zerowidth().unwrap_or_default();
        let mut symbol = prev.c.to_string();
        symbol.extend(extra);
        symbol.push(c);
        if !single_cluster(&symbol) {
            return false;
        }
        if extra.len() >= 64 {
            // Bound malicious combining runs, marking truncation visibly.
            if extra.len() == 64 {
                self.term.grid_mut()[point].push_zerowidth('�')
            }
            return true;
        }
        let width = cell_width(&symbol);
        if width == 1 && prev.flags.contains(Flags::WIDE_CHAR) {
            // Text-presentation VS15 releases the second cell, including
            // when the wide glyph just filled the last column.
            let grid = self.term.grid_mut();
            let mut spacer = point;
            spacer.column.0 += 1;
            if spacer.column.0 < grid.columns()
                && grid[spacer].flags.contains(Flags::WIDE_CHAR_SPACER)
            {
                grid[point].flags.remove(Flags::WIDE_CHAR);
                grid[spacer].flags.remove(Flags::WIDE_CHAR_SPACER);
                grid.cursor.point = spacer;
                grid.cursor.input_needs_wrap = false;
            }
        } else if width == 2 && !prev.flags.contains(Flags::WIDE_CHAR) {
            // VS16, regional indicators and keycaps can promote a narrow
            // base. Let the normal wide-cell path handle wrapping and insert
            // mode, then replace its lead cell with the original cluster.
            let mut cell = prev.clone();
            let cursor = &mut self.term.grid_mut().cursor;
            cursor.point = point;
            cursor.input_needs_wrap = false;
            let Some(start) = self.reserve_wide() else {
                return true;
            };
            cell.flags.insert(Flags::WIDE_CHAR);
            self.term.grid_mut()[start] = cell;
            point = start;
        }
        self.term.grid_mut()[point].push_zerowidth(c);
        true
    }
    fn process(&mut self, bytes: &[u8], live: bool) {
        for line in bytes.split_inclusive(|b| matches!(b, 9..=15)) {
            let mut rest = line;
            while !rest.is_empty() {
                let mut observe = Observe::default();
                let insert = self.term.mode().contains(Mode::INSERT);
                let limit = if insert && rest[0].is_ascii() {
                    // Check each inserted glyph before Alacritty shifts the row.
                    1
                } else if self.vt.uk_active() {
                    rest.iter()
                        .position(|&b| b == b'#')
                        .map_or(rest.len(), |i| i + 1)
                } else {
                    rest.len()
                };
                let n = self
                    .observer
                    .advance_until_terminated(&mut observe, &rest[..limit]);
                let (chunk, tail) = rest.split_at(n);
                rest = tail;
                if let Some(c) = observe.1
                    && !c.is_ascii()
                    && chunk == c.encode_utf8(&mut [0; 4]).as_bytes()
                {
                    if self.extend_cluster(c) {
                        continue;
                    }
                    if ('\u{1f1e6}'..='\u{1f1ff}').contains(&c) && c.width() != Some(2) {
                        if let Some(start) = self.reserve_wide() {
                            self.term.grid_mut()[start].c = c
                        }
                        continue;
                    }
                }
                if insert && let Some(width) = observe.1.and_then(|c| c.width()).filter(|n| *n > 0)
                {
                    self.prepare_insert(width);
                }
                if let Some(effect) = observe.0 {
                    self.text(&chunk[..n - 1]);
                    let point = self.term.grid().cursor.point;
                    let before = point.line.0;
                    let alt = self.modes().alternate;
                    // A replay can force a wrap onto a blank row with a
                    // single space, CR and EL. That row ends the logical
                    // line, unlike a live erase of a real continuation.
                    if !live
                        && point.column.0 == 0
                        && matches!(effect, Effect::Erase('K', 0, false))
                        && self.term.grid()[point].c == ' '
                        && written_width(&self.term.grid()[point.line]) == 1
                    {
                        self.detach_wrap(before, false);
                    }
                    if matches!(effect, Effect::Clear) {
                        self.term.grid_mut().cursor.input_needs_wrap = false;
                        // ED 2 erases the page in both servers. Alacritty's
                        // default also pushes at least one row to history.
                        self.parser.advance(&mut self.term, b"\x18");
                        self.term.grid_mut().reset_region(..);
                    } else {
                        self.dispatch(effect, &chunk[n - 1..]);
                    }
                    self.placement_effect(effect, before, alt);
                } else if self.vt.uk_active() && observe.1 == Some('#') && chunk.ends_with(b"#") {
                    self.text(&chunk[..n - 1]);
                    self.text("£".as_bytes());
                } else {
                    self.text(chunk);
                }
            }
        }
    }
    fn text(&mut self, bytes: &[u8]) {
        self.term.grid_mut().cursor.template.flags.insert(WRITTEN);
        self.write_text(bytes);
        self.term.grid_mut().cursor.template.flags.remove(WRITTEN);
    }
    fn write_text(&mut self, bytes: &[u8]) {
        if !self.graphics.has_placements() {
            self.parser.advance(&mut self.term, bytes);
            return;
        }
        // Alacritty rotates the vi cursor with the content, even when
        // history is full, on the alternate screen and inside margins.
        // Put this otherwise unused marker at the last scrolling row.
        // Limit each batch so it cannot travel beyond the top margin.
        let bottom = self.margins.end - 1;
        let height = (bottom - self.margins.start).max(1) as usize;
        let batch = (height * (self.term.columns() - 1) / 2).max(1);
        for chunk in bytes.chunks(batch) {
            let saved = self.term.vi_mode_cursor.point;
            self.term.vi_mode_cursor.point.line = Line(bottom);
            self.parser.advance(&mut self.term, chunk);
            let delta = bottom - self.term.vi_mode_cursor.point.line.0;
            self.term.vi_mode_cursor.point = saved;
            if delta > 0 {
                self.scroll_images(self.margins.start, delta)
            }
        }
    }
    fn detach_wrap(&mut self, top: i32, clear: bool) {
        if top <= 0 {
            return;
        }
        let last = self.term.last_column();
        let flags = &mut self.term.grid_mut()[Line(top - 1)][last].flags;
        if clear {
            flags.remove(Flags::WRAPLINE | Flags::LEADING_WIDE_CHAR_SPACER);
        } else if flags.contains(Flags::WRAPLINE) {
            // A wrapped row already occupies its whole width. Use its
            // WRITTEN bit to distinguish the original continuation from
            // a row moved into its place. A moved blank ends the line.
            flags.remove(WRITTEN);
        }
    }
    fn scroll_region(&mut self, top: i32, lines: i32, explicit: bool) {
        self.detach_wrap(top, explicit && self.quirks.break_wrap_above_scroll);
        if lines < 0 {
            // The last surviving row loses its continuation at the bottom.
            self.detach_wrap(self.margins.end, true);
        }
        self.scroll_images(top, lines);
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
            Effect::Modes {
                reverse,
                switch,
                origin_reset,
            } => {
                if origin_reset {
                    self.term.grid_mut().cursor.point = Point::default();
                    self.term.grid_mut().cursor.input_needs_wrap = false;
                }
                if let Some(value) = reverse {
                    self.reverse = value;
                }
                if switch.is_some() && alt != self.modes().alternate {
                    if alt {
                        self.graphics = self.primary.take().unwrap_or_default()
                    } else {
                        self.primary = Some(std::mem::replace(
                            &mut self.graphics,
                            self.vt.images.take().unwrap_or_default(),
                        ))
                    }
                }
            }
            Effect::Color => {
                // Resolve before a later OSC in this same PTY read changes it.
                let mut queue = self.events.0.borrow_mut();
                for event in queue.iter_mut().rev() {
                    let VtEvent::ColorRequest(i, reply) = event else {
                        break;
                    };
                    *event = VtEvent::PtyWrite(reply(self.query_color(*i)));
                }
            }
            Effect::ReverseQuery => {
                if let Some(VtEvent::PtyWrite(reply)) = self.events.0.borrow_mut().last_mut()
                    && reply == "\x1b[?5;0$y"
                {
                    *reply = if self.reverse {
                        "\x1b[?5;1$y"
                    } else {
                        "\x1b[?5;2$y"
                    }
                    .into()
                }
            }
            Effect::SoftReset => {
                // DECSTR preserves the page and physical cursor position.
                let cursor = self.term.grid().cursor.clone();
                self.vt.reset_cursor();
                self.reverse = false;
                self.margins = 0..rows;
                self.parser.advance(&mut self.term,b"\x1b[?1;6;1000;1002;1003;1004;1005;1006;2004l\x1b[?7;25h\x1b[4;20l\x1b>\x1b[r\x1b[0 q\x1b(B\x0f");
                let grid = self.term.grid_mut();
                grid.cursor.template = Default::default();
                grid.cursor.point = cursor.point;
                grid.cursor.input_needs_wrap = cursor.input_needs_wrap;
                grid.saved_cursor = Default::default();
            }
            Effect::CellPixels => self.events.send_event(VtEvent::PtyWrite(format!(
                "\x1b[6;{};{}t",
                self.size.cell_height, self.size.cell_width
            ))),
            Effect::Index if y + 1 == self.margins.end => self.scroll_region(top, 1, false),
            Effect::ReverseIndex if y == top => self.scroll_region(top, -1, true),
            Effect::Lines(n) if self.margins.contains(&y) => self.scroll_region(y, n, true),
            Effect::Scroll(n) => self.scroll_region(top, n, true),
            Effect::Margins(start, end) => {
                let end = if end == 0 { rows } else { end.min(rows) };
                if start + 1 < end {
                    self.margins = start..end
                }
            }
            // Alacritty 0.26 skips row zero for ED 1 from row one.
            Effect::Erase('J', 1, _) if y == 1 => self.term.grid_mut().reset_region(..Line(1)),
            Effect::Clear => self.graphics.clear_screen(alt),
            Effect::ClearHistory => self.graphics.clear_history(),
            Effect::Reset => {
                self.vt = vt::State::default();
                self.reverse = false;
                self.graphics = Graphics::default();
                self.primary = None;
                self.margins = 0..rows;
            }
            _ => {}
        }
    }
    pub(crate) fn paint_pending(&self) -> bool {
        self.pending.is_some() || self.parser.sync_timeout().sync_timeout().is_some()
    }
    pub fn timeout(&mut self) -> Option<Vec<u8>> {
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.deadline <= Instant::now())
        {
            return Some(self.finish_frame());
        }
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
    fn query_color(&self, i: usize) -> Rgb {
        self.term.colors()[i]
            .or_else(|| self.palette.0.get(i).copied().flatten())
            .unwrap_or_else(|| default_color(i))
    }
    fn drain(&mut self) -> Vec<u8> {
        let mut bytes = vec![];
        for event in self.events.0.borrow_mut().drain(..) {
            match event {
                // icat uses a VT220-style primary DA as the response barrier.
                VtEvent::PtyWrite(s) if s == "\x1b[?6c" => bytes.extend(b"\x1b[?62;22c"),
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
                    let color = self.query_color(i);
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
        let replay_bell = matches!(output, Output::Replay(_)).then_some(self.bell);
        let mut reply = vec![];
        match output {
            Output::Reset(size) => {
                let quirks = self.quirks;
                *self = Self::with_palette(size, self.palette.clone());
                self.quirks = quirks;
            }
            Output::Grid(grid) => self.patch(grid),
            Output::Replay(bytes) | Output::Live(bytes) => {
                self.snapshot = None;
                if self.pending.as_ref().is_some_and(|p| p.live != live) {
                    self.finish_frame();
                }
                let mut rest = &bytes[..];
                while !rest.is_empty() {
                    let mut marker = SyncBoundary::default();
                    let n = self.sync_parser.advance_until_terminated(&mut marker, rest);
                    let (chunk, tail) = rest.split_at(n);
                    rest = tail;
                    // Cancel the exact BSU in the inner parser. It may have
                    // received part of the CSI in a previous network packet.
                    let mut cancelled;
                    let chunk = if marker.0 == Some(true) {
                        cancelled = chunk.to_vec();
                        cancelled[n - 1] = 0x18;
                        &cancelled[..]
                    } else {
                        chunk
                    };
                    if let Some(p) = &mut self.pending {
                        p.data.extend_from_slice(chunk);
                        if marker.0 == Some(false) || p.data.len() >= 2 * 1024 * 1024 {
                            reply.extend(self.finish_frame());
                        }
                    } else {
                        self.process_frame(chunk, &mut reply, live);
                    }
                    if marker.0 == Some(true) {
                        let deadline = Instant::now() + std::time::Duration::from_millis(150);
                        self.pending
                            .get_or_insert_with(|| PendingFrame {
                                deadline,
                                data: vec![],
                                live,
                            })
                            .deadline = deadline;
                    }
                }
            }
        }
        reply.extend(self.drain());
        if let Some(bell) = replay_bell {
            self.bell = bell;
        }
        if live { reply } else { vec![] }
    }
    fn finish_frame(&mut self) -> Vec<u8> {
        let mut reply = vec![];
        if let Some(p) = self.pending.take() {
            let bell = self.bell;
            self.process_frame(&p.data, &mut reply, p.live);
            reply.extend(self.drain());
            if !p.live {
                self.bell = bell;
                reply.clear();
            }
        }
        reply
    }
    fn process_frame(&mut self, bytes: &[u8], reply: &mut Vec<u8>, live: bool) {
        for part in self.apc.push(bytes) {
            match part {
                Part::Text(text) => self.advance(&text, live),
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
                        // Kitty and Rex wrap once when a placement reaches
                        // (or crosses) the last column. A subsequent LF is
                        // independent of this implicit wrap.
                        let wrap = p.column.0 + usize::from(cols) >= self.size.columns();
                        let mut move_by = vec![b'\n'; usize::from(rows) - 1 + usize::from(wrap)];
                        if wrap {
                            move_by.push(b'\r');
                        } else {
                            move_by.extend(format!("\x1b[{cols}C").into_bytes());
                        }
                        self.advance(&move_by, live)
                    }
                }
            }
        }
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
                if (!cell.text.is_empty() && !single_cluster(&cell.text))
                    || cell.text.contains('\u{10eeee}')
                {
                    cell.text = "�".into()
                }
                *dest = cell;
            }
        }
    }
    pub(crate) fn hyperlink(
        &self,
        x: u16,
        y: u16,
    ) -> Option<alacritty_terminal::term::cell::Hyperlink> {
        if self.snapshot.is_some() || x >= self.size.cols || y >= self.size.rows {
            return None;
        }
        let line = Line(i32::from(y) - self.offset() as i32);
        let cell = &self.term.grid()[line][Column(x as usize)];
        let link = cell.hyperlink()?;
        corral_rex::safe_uri(link.uri().as_bytes())?;
        Some(link)
    }
    pub fn underline(&self, x: u16, y: u16) -> u8 {
        if self.snapshot.is_some() || x >= self.size.cols || y >= self.size.rows {
            return 0;
        }
        let flags =
            self.term.grid()[Line(i32::from(y) - self.offset() as i32)][Column(x as usize)].flags;
        for (flag, n) in [
            (Flags::DOUBLE_UNDERLINE, 2),
            (Flags::UNDERCURL, 3),
            (Flags::DOTTED_UNDERLINE, 4),
            (Flags::DASHED_UNDERLINE, 5),
        ] {
            if flags.contains(flag) {
                return n;
            }
        }
        0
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
            (Flags::STRIKEOUT, Modifier::CROSSED_OUT),
        ] {
            if c.flags.intersects(flag) {
                style = style.add_modifier(modifier)
            }
        }
        if self.reverse ^ c.flags.contains(Flags::INVERSE) {
            style = style.add_modifier(Modifier::REVERSED);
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
                    .take(65),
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
        self.copy_text(a, b, None)
    }
    // A padding cell before a wrapped wide character belongs to neither
    // row. Alacritty’s inclusive selection would append an unrelated glyph.
    fn copy_end(&self, y: i32, right: u16) -> usize {
        let last = self.term.last_column();
        let spacer = self.term.grid()[Line(y)][last]
            .flags
            .contains(Flags::LEADING_WIDE_CHAR_SPACER);
        usize::from(right).min(last.0 - usize::from(spacer))
    }
    fn wrapped(&self, y: i32) -> bool {
        self.snapshot.is_none()
            && y >= self.term.topmost_line().0
            && y < self.term.bottommost_line().0
            && self.term.grid()[Line(y)][self.term.last_column()]
                .flags
                .contains(Flags::WRAPLINE)
    }
    /// Expand the rendered extent, never the cursor itself. A soft wrap is a
    /// display boundary and can move while a selection is held through resize.
    pub(crate) fn selection_extent(&self, mut view: CopyView) -> CopyView {
        if view.line_mode
            && let Some(anchor) = view.anchor
        {
            let end = view.location(self.offset());
            let (mut a, mut b) = (anchor.min(end), anchor.max(end));
            while self.wrapped(a - 1) {
                a -= 1;
            }
            while self.wrapped(b) {
                b += 1;
            }
            if view.reverse {
                std::mem::swap(&mut a, &mut b);
            }
            view.anchor = Some(a);
            view.offscreen += b - end;
            view.columns = None;
        }
        view
    }
    pub(crate) fn word_selection(&self, view: &mut CopyView) {
        fn kind(c: char) -> u8 {
            if c.is_whitespace() {
                0
            } else if c.is_alphanumeric() || c == '_' {
                1
            } else {
                2
            }
        }
        let at = view.location(self.offset());
        let class = |x: u16, y: i32| {
            if self.snapshot.is_some() {
                let mut c = self.cell(x, y as u16, false);
                if c.text.is_empty() && x > 0 {
                    let prev = self.cell(x - 1, y as u16, false);
                    if cell_width(&prev.text) == 2 {
                        c = prev;
                    }
                }
                return kind(c.text.chars().next().unwrap_or(' '));
            }
            let row = &self.term.grid()[Line(y)];
            let col = Column(x as usize);
            if row[col].flags.contains(Flags::WIDE_CHAR_SPACER) && x > 0 {
                kind(row[col - 1].c)
            } else {
                kind(row[col].c)
            }
        };
        let limit = |y| {
            if self.snapshot.is_some() {
                self.size.cols - 1
            } else {
                self.copy_end(y, self.size.cols - 1) as u16
            }
        };
        let target = class(view.column, at);
        let (mut a, mut b) = (at, at);
        let (mut left, mut right) = (view.column, view.column);
        loop {
            let (y, x) = if left > 0 {
                (a, left - 1)
            } else if self.wrapped(a - 1) {
                (a - 1, limit(a - 1))
            } else {
                break;
            };
            if class(x, y) != target {
                break;
            }
            (a, left) = (y, x);
        }
        loop {
            let (y, x) = if right < limit(b) {
                (b, right + 1)
            } else if self.wrapped(b) {
                (b + 1, 0)
            } else {
                break;
            };
            if class(x, y) != target {
                break;
            }
            (b, right) = (y, x);
        }
        view.anchor = Some(a);
        view.column = right;
        view.offscreen += b - at;
        view.columns = Some((left, right));
    }
    /// Search full logical lines, retaining cell boundaries for wide and
    /// combining glyphs. There is no synthetic space at a soft wrap.
    pub(crate) fn find_text(&self, query: &str) -> Vec<Hit> {
        let mut matches = Vec::new();
        if query.is_empty() {
            return matches;
        }
        let mut text = String::new();
        let mut cells = Vec::new();
        let top = if self.snapshot.is_some() {
            0
        } else {
            self.term.topmost_line().0
        };
        for y in top..i32::from(self.size.rows) {
            if self.snapshot.is_some() {
                let mut x = 0;
                while x < self.size.cols {
                    let cell = self.cell(x, y as u16, false);
                    let w = cell_width(&cell.text).max(1) as u16;
                    cells.push((text.len(), (y, x), x + w - 1));
                    text.push_str(if cell.text.is_empty() {
                        " "
                    } else {
                        &cell.text
                    });
                    x += w;
                }
            } else {
                let row = &self.term.grid()[Line(y)];
                for (x, cell) in row[..][..written_width(row)].iter().enumerate() {
                    if cell
                        .flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                    {
                        continue;
                    }
                    let x = x as u16;
                    cells.push((
                        text.len(),
                        (y, x),
                        x + u16::from(cell.flags.contains(Flags::WIDE_CHAR)),
                    ));
                    text.push(cell.c);
                    text.extend(cell.zerowidth().unwrap_or_default());
                }
            }
            if !self.wrapped(y) {
                let mut pos = 0;
                for (start, _) in text.match_indices(query) {
                    while pos + 1 < cells.len() && cells[pos + 1].0 <= start {
                        pos += 1;
                    }
                    let first = cells[pos].1;
                    while pos + 1 < cells.len() && cells[pos + 1].0 < start + query.len() {
                        pos += 1;
                    }
                    matches.push((first, (cells[pos].1.0, cells[pos].2)));
                }
                cells.clear();
                text.clear();
            }
        }
        matches
    }
    pub(crate) fn selected_text(&self, view: CopyView) -> String {
        let extent = self.selection_extent(view);
        let end = extent.location(self.offset());
        let start = extent.anchor.unwrap_or(end);
        self.extract(
            start,
            end,
            extent.columns,
            view.anchor.is_some() && !view.line_mode,
        )
    }
    pub(crate) fn copy_text(&self, a: i32, b: i32, columns: Option<(u16, u16)>) -> String {
        self.extract(a, b, columns, false)
    }
    fn extract(&self, a: i32, b: i32, columns: Option<(u16, u16)>, explicit_end: bool) -> String {
        let min = -(self.term.history_size() as i32);
        let max = i32::from(self.size.rows - 1);
        let start = a.min(b).clamp(min, max);
        let end = a.max(b).clamp(min, max);
        let (left, right) = columns.unwrap_or((0, self.size.cols - 1));
        if self.snapshot.is_some() {
            return (start.max(0)..=end)
                .map(|y| {
                    let mut result = String::new();
                    let mut written = 0;
                    let mut x = 0;
                    while x < self.size.cols && (y != end || x <= right) {
                        let cell = self.cell(x, y as u16, false);
                        let width = cell_width(&cell.text).max(1) as u16;
                        if y != start || x + width > left {
                            result.push_str(if cell.text.is_empty() {
                                " "
                            } else {
                                &cell.text
                            });
                            if !cell.text.is_empty() {
                                written = result.len();
                            }
                        }
                        x += width;
                    }
                    if explicit_end {
                        result.truncate(written);
                        result
                    } else {
                        result.trim_end_matches(' ').to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
        if start == end && left > right {
            return String::new();
        }
        let mut text = String::new();
        let mut tab = false;
        let last = self.term.last_column();
        for y in start..=end {
            let row = &self.term.grid()[Line(y)];
            let mut x = if y == start { usize::from(left) } else { 0 };
            if x <= last.0 && row[Column(x)].flags.contains(Flags::WIDE_CHAR_SPACER) {
                x = x.saturating_sub(1);
            }
            let limit = if y == end {
                usize::from(right) + 1
            } else {
                last.0 + 1
            };
            // Keep literal spaces at the end of an explicit selection.
            // Blank cells beyond the program's output are padding.
            let width = if explicit_end {
                written_width(row)
            } else {
                row.line_length().0
            };
            for cell in &row[..][x..limit.min(width).max(x)] {
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                if tab && cell.c == ' ' && !cell.flags.contains(WRITTEN) {
                    continue;
                }
                tab = cell.c == '\t';
                text.push(cell.c);
                text.extend(cell.zerowidth().unwrap_or_default());
            }
            if y < end && !row[last].flags.contains(Flags::WRAPLINE) {
                if !explicit_end {
                    text.truncate(text.trim_end_matches(' ').len());
                }
                text.push('\n');
                tab = false;
            }
        }
        // A run of spaces at a soft wrap can still be internal text.
        // Only trim it if the rest of the logical line is also blank.
        if !explicit_end && text.ends_with(' ') {
            for y in end..=max {
                let row = &self.term.grid()[Line(y)];
                let start = if y == end { usize::from(right) + 1 } else { 0 };
                if row[..][start..]
                    .iter()
                    .any(|c| c.c != ' ' || c.zerowidth().is_some_and(|v| !v.is_empty()))
                {
                    return text;
                }
                if !row[last].flags.contains(Flags::WRAPLINE) {
                    break;
                }
            }
            text.truncate(text.trim_end_matches(' ').len());
        }
        text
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
            x += if cell_width(&cell.text) == 2 { 2 } else { 1 };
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

#[cfg(test)]
mod copy_properties;
