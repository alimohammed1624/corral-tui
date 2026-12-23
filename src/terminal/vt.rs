//! VT operations where the two server emulators differ from Alacritty.
use super::{Column, Effect, Flags, Graphics, Line, Mode, Screen, VtGrid};
use alacritty_terminal::{grid::Dimensions, term::cell::Cell, vte::ansi::Handler};

#[derive(Default, Clone, Copy)]
struct Charset {
    uk: [bool; 2],
    shift: usize,
}

#[derive(Default)]
pub(super) struct State {
    charset: Charset,
    // Alacritty saves the cursor and its rendition but not DECOM or SI/SO.
    saved: [(bool, Charset); 2],
    // Unlike 1049, mode 47 keeps alternate contents between visits.
    alternate: Option<VtGrid<Cell>>,
    primary_saved: Option<alacritty_terminal::grid::Cursor<Cell>>,
    pub(super) images: Option<Graphics>,
}
impl State {
    pub(super) fn uk_active(&self) -> bool {
        self.charset.uk[self.charset.shift]
    }
    pub(super) fn reset_cursor(&mut self) {
        self.charset = Charset::default();
        self.saved = Default::default();
    }
}

impl Screen {
    // Called immediately before the last byte of a parsed operation.
    pub(super) fn dispatch(&mut self, effect: Effect, last: &[u8]) {
        let cursor = &self.term.grid().cursor;
        let point = cursor.point;
        let was_bold = cursor.template.flags.contains(Flags::BOLD);
        let col = point.column.0;
        let width = self.term.columns();
        let origin = self.term.mode().contains(Mode::ORIGIN);
        match effect {
            Effect::Erase(_, mode, _) => {
                self.term.grid_mut().cursor.input_needs_wrap = false;
                match mode {
                    0 => self.cut_pair(col),
                    1 => self.cut_pair(col + 1),
                    _ => {}
                }
            }
            Effect::Edit(op, count) => {
                self.term.grid_mut().cursor.input_needs_wrap = false;
                let n = count.min(width - col);
                self.cut_pair(col);
                self.cut_pair(if op == '@' { width - n } else { col + n });
                if op == 'P' && n != count {
                    // Alacritty clamps to the whole row, erasing cells to the left.
                    self.parser.advance(&mut self.term, b"\x18");
                    self.term.delete_chars(n);
                    return;
                }
            }
            Effect::Index | Effect::ReverseIndex => {
                self.term.grid_mut().cursor.input_needs_wrap = false
            }
            Effect::Lines(_) if self.margins.contains(&point.line.0) => {
                self.term.carriage_return();
            }
            Effect::Tab | Effect::TabMove(_) if cursor.input_needs_wrap => {
                if matches!(effect, Effect::TabMove(_)) {
                    self.parser.advance(&mut self.term, b"\x18");
                }
                return;
            }
            Effect::TabMove(n) if n > 0 => {
                // CBT falls back to the left margin past the first tab stop.
                self.parser.advance(&mut self.term, b"\x18");
                for _ in 0..n {
                    let before = self.term.grid().cursor.point.column;
                    self.term.move_backward_tabs(1);
                    if before == self.term.grid().cursor.point.column {
                        self.term.carriage_return();
                        break;
                    }
                }
                return;
            }
            Effect::Modes {
                switch: Some((1049, true)),
                ..
            } if !self.modes().alternate => {
                self.vt.saved[0] = (origin, self.vt.charset);
            }
            Effect::Modes {
                switch: Some((1049, false)),
                ..
            } if self.modes().alternate => {
                // 1049 clears on entry. Leaving with 1049 still allows a
                // subsequent 47 to reveal the previous alternate page.
                self.park_alternate();
            }
            Effect::Shift(i) => self.vt.charset.shift = i,
            Effect::Charset(i, uk) => {
                self.vt.charset.uk[i] = uk;
                if uk {
                    self.parser.advance(&mut self.term, b"B");
                    return;
                }
            }
            _ => {}
        }
        if let Effect::Erase(op, mode, true) = effect {
            // DECSEL / DECSED without protected cells.
            self.parser
                .advance(&mut self.term, format!("\x18\x1b[{mode}{op}").as_bytes());
        } else {
            self.parser.advance(&mut self.term, last);
        }
        match effect {
            Effect::Attributes(clear, double, bold) => {
                // SGR 21 means double underline on both servers, not bold off.
                let flags = &mut self.term.grid_mut().cursor.template.flags;
                flags.remove(clear);
                flags.set(Flags::BOLD, bold.unwrap_or(was_bold));
                if double {
                    flags.remove(Flags::ALL_UNDERLINES);
                    flags.insert(Flags::DOUBLE_UNDERLINE);
                }
            }
            Effect::Relative(c, n) => {
                // Vertical movement is relative to the physical row even
                // with origin mode set. CHA does not move vertically at all.
                let row = point.line.0;
                let (top, bottom) = if self.margins.contains(&row) {
                    (self.margins.start, self.margins.end - 1)
                } else {
                    (0, i32::from(self.size.rows) - 1)
                };
                let dest = match c {
                    'A' | 'F' => (row - n).max(top),
                    'B' | 'e' | 'E' => (row + n).min(bottom),
                    _ => row,
                };
                self.term.grid_mut().cursor.point.line = Line(dest);
            }
            Effect::Save(save)
            | Effect::Modes {
                switch: Some((1048, save)),
                ..
            } => self.save_or_restore(save),
            Effect::Modes {
                switch: Some((mode @ (47 | 1047), on)),
                ..
            } if on != self.modes().alternate => {
                self.switch_page(mode, on);
            }
            Effect::Modes {
                switch: Some((1049, false)),
                ..
            } => {
                self.save_or_restore(false);
            }
            Effect::Modes {
                switch: Some((1049, true)),
                ..
            } => {
                self.vt.alternate = None;
                self.vt.images = None;
                self.term.grid_mut().reset_region(..);
            }
            _ => {}
        }
    }

    fn save_or_restore(&mut self, save: bool) {
        let origin = self.term.mode().contains(Mode::ORIGIN);
        let slot = usize::from(self.modes().alternate);
        if save {
            self.vt.saved[slot] = (origin, self.vt.charset);
            self.term.save_cursor_position();
        } else {
            let (saved_origin, charset) = self.vt.saved[slot];
            if origin != saved_origin {
                self.parser.advance(
                    &mut self.term,
                    if saved_origin {
                        b"\x1b[?6h"
                    } else {
                        b"\x1b[?6l"
                    },
                );
            }
            self.parser.advance(
                &mut self.term,
                if charset.shift == 0 { b"\x0f" } else { b"\x0e" },
            );
            self.vt.charset = charset;
            self.term.restore_cursor_position();
        }
    }

    fn switch_page(&mut self, mode: u16, on: bool) {
        let width = self.term.columns();
        let cursor = self.term.grid().cursor.clone();
        if on {
            let saved = self.term.grid().saved_cursor.clone();
            self.term.swap_alt();
            if let Some(mut alternate) = self.vt.alternate.take() {
                alternate.resize(false, self.size.screen_lines(), width);
                *self.term.grid_mut() = alternate;
            }
            // swap_alt saved the primary cursor as if this were 1049.
            self.vt.primary_saved = Some(saved);
        } else {
            if mode == 47 {
                self.park_alternate();
            }
            self.term.swap_alt();
            if let Some(mut saved) = self.vt.primary_saved.take() {
                saved.point.line = saved.point.line.min(self.term.bottommost_line());
                saved.point.column = saved.point.column.min(self.term.last_column());
                self.term.grid_mut().saved_cursor = saved;
            }
        }
        self.term.grid_mut().cursor = cursor;
    }

    fn park_alternate(&mut self) {
        self.vt.alternate = Some(std::mem::replace(
            self.term.grid_mut(),
            VtGrid::new(self.size.screen_lines(), self.size.columns(), 0),
        ));
        self.vt.images = Some(std::mem::take(&mut self.graphics));
    }

    pub(super) fn prepare_insert(&mut self, width: usize) {
        let cursor = &self.term.grid().cursor;
        let col = cursor.point.column.0;
        if !cursor.input_needs_wrap && col + width < self.term.columns() {
            self.cut_pair(col);
            self.cut_pair(self.term.columns() - width);
        }
    }

    /// Erase both halves when a character boundary bisects a wide glyph.
    fn cut_pair(&mut self, at: usize) {
        let grid = self.term.grid_mut();
        let line = grid.cursor.point.line;
        if at > 0
            && at < grid.columns()
            && grid[line][Column(at)]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
        {
            let bg = grid.cursor.template.bg;
            grid[line][Column(at - 1)] = bg.into();
            grid[line][Column(at)] = bg.into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{Output, Shape, Size};

    fn send(screen: &mut Screen, data: &str) {
        // A control or a UTF-8 scalar may straddle any PTY boundary.
        for &byte in data.as_bytes() {
            screen.apply(Output::Live(vec![byte]));
        }
    }

    fn page(data: &str) -> Screen {
        let mut screen = Screen::new(Size::new(12, 6));
        send(&mut screen, data);
        screen
    }

    #[test]
    fn only_live_rex_resizes_move_image_pins_to_the_right_edge() {
        for rex in [false, true] {
            let mut live = page("\x1b[1;10H\x1b_Ga=T,i=1,c=2,r=1,s=1,v=1,f=24,C=1;AAAA\x1b\\");
            live.quirks.clamp_image_columns = rex;
            let mut frozen = live.freeze();
            for screen in [&mut live, &mut frozen] {
                screen.resize(Size::new(6, 6));
                screen.resize(Size::new(12, 6));
                let images =
                    screen
                        .graphics
                        .visible(ratatui::layout::Rect::new(0, 0, 12, 6), 0, false);
                assert_eq!(images[0].area.x, if rex && !screen.frozen { 5 } else { 9 });
            }
        }
    }

    #[test]
    fn image_pins_follow_glyphs_wide_wraps_and_unused_rows() {
        let mut live = page("abcde界fghij");
        live.quirks.clamp_image_columns = true;
        // Deliberately place out of order, and twice on the same glyph.
        for (id, y, x) in [(1, 5, 3), (2, 1, 10), (3, 1, 6), (4, 1, 10)] {
            send(
                &mut live,
                &format!("\x1b[{y};{x}H\x1b_Ga=T,i={id},c=1,r=1,s=1,v=1,f=24,C=1;AAAA\x1b\\"),
            );
        }
        send(&mut live, "\x1b[2;1H");
        let mut copy = live.freeze();
        let pins = |s: &Screen| {
            s.graphics
                .visible(ratatui::layout::Rect::new(0, 0, 12, 8), 0, false)
                .into_iter()
                .map(|d| (d.area.x, d.area.y))
                .collect::<Vec<_>>()
        };
        let original = pins(&live);
        for s in [&mut live, &mut copy] {
            s.resize(Size::new(6, 8));
            assert_eq!(pins(s), [(2, 6), (4, 1), (0, 1), (4, 1)]);
            s.resize(Size::new(12, 6));
            assert_eq!(pins(s), original);
        }
    }

    #[test]
    fn rex_pin_in_padding_tracks_the_start_of_its_source_row() {
        let mut screen = page(
            "0123456789abcdef\x1b[2;8H\x1b_Ga=T,i=1,c=1,r=1,s=1,v=1,f=24,C=1;AAAA\x1b\\\x1b[3;1H",
        );
        screen.quirks.clamp_image_columns = true;
        screen.resize(Size::new(7, 6));
        let pins = screen.graphics.primary_pins();
        assert_eq!((pins[0].x, pins[0].y), (6, 1));
    }

    #[test]
    fn pending_wrap_obeys_the_operation() {
        for op in ["K", "J", "X", "P", "3P", "@", "?K"] {
            let s = page(&format!("abcdefghijkl\x1b[{op}Z"));
            assert_eq!(s.line(0), "abcdefghijkZ", "{op}");
            assert_eq!(s.line(1), "", "{op}");
        }
        for op in ["\x1b[3J", "\x1b[21m", "\x1b7", "\t", "\x1b[Z"] {
            let s = page(&format!("abcdefghijkl{op}Z"));
            assert_eq!(s.line(1), "Z", "{op}");
        }
        for op in ["L", "M"] {
            let s = page(&format!("abcdefghijkl\x1b[{op}Z"));
            assert_eq!(s.line(0), "Z", "{op}");
        }
    }

    #[test]
    fn reflow_above_scrolling_margins() {
        for breaks in [false, true] {
            for (op, explicit) in [
                ("\x1b[2;1H\x1b[M", true),
                ("\x1b[S", true),
                ("\x1b[5;1H\x1bD", false),
                ("\x1b[5;1H\n", false),
            ] {
                let mut s = page("");
                s.quirks.break_wrap_above_scroll = breaks;
                s.apply(Output::Reset(s.size));
                send(&mut s, "abcdefghijklB\r\nC\x1b[2;5r");
                send(&mut s, op);
                send(&mut s, "\x1b[H");
                s.resize(Size::new(16, 6));
                if breaks && explicit {
                    assert_eq!(s.line(0), "abcdefghijkl", "{op:?}");
                    assert_eq!(s.line(1), "C", "{op:?}");
                } else {
                    assert_eq!(s.line(0), "abcdefghijklC", "{op:?}");
                }
            }
        }
    }

    #[test]
    fn reflow_distinguishes_a_moved_blank_from_an_erased_continuation() {
        let mut moved = page("abcdefghijklB\x1b[2;5r\x1b[5;1Hregion\r\nregion\r\n\x1b[H");
        let paint = "\x1b[0mabcdefghijkl\x1b[0m \r\x1b[K\r\nregion\x1b[H";
        let mut replay = page("");
        for b in paint.bytes() {
            replay.apply(Output::Replay(vec![b]));
        }
        let mut whole = page("");
        whole.apply(Output::Replay(paint.as_bytes().to_vec()));
        for s in [&mut moved, &mut replay, &mut whole] {
            s.resize(Size::new(20, 6));
            assert_eq!(s.line(0), "abcdefghijkl");
            assert_eq!(s.line(1), "region");
        }
        for bytes in [
            paint.as_bytes().to_vec(),
            paint.replace("[0m", "[m").into_bytes(),
        ] {
            let mut live = page("");
            live.apply(Output::Live(bytes));
            live.resize(Size::new(20, 6));
            assert_eq!(live.line(0), "abcdefghijklregion");
        }
    }

    #[test]
    fn alternate_shrink_discards_the_cursor_row_but_resolves_pending_wrap() {
        for (length, x) in [(23, 0), (24, 1), (25, 0)] {
            let mut s = page(&format!(
                "\x1b[?1049h{}\x1b7\x1b[6;1H#\x1b8",
                "a".repeat(length)
            ));
            s.resize(Size::new(12, 3));
            let cursor = s.cursor().unwrap();
            assert_eq!((cursor.x, cursor.y), (x, 0), "{length}");
            send(&mut s, "Z");
            assert_eq!(s.line(0), if x == 1 { " Z" } else { "Z" });
            assert_eq!(s.line(2), "#");
        }
    }

    #[test]
    fn saved_cursor_in_padding_tracks_the_start_of_its_reflowed_row() {
        for (n, move_back, expected) in [
            (23, "", (13, 0)),      // padding after a wrapped row
            (24, "", (10, 1)),      // pending wrap after a full row
            (23, "\x1b[D", (8, 1)), // a printed cell
        ] {
            let mut s = page(&format!("{}{move_back}\x1b[?1049hALT", "a".repeat(n)));
            s.resize(Size::new(14, 6));
            send(&mut s, "\x1b[?1049l");
            let c = s.cursor().unwrap();
            assert_eq!((c.x, c.y), expected, "{n} {move_back:?}");
        }
    }

    #[test]
    fn wide_edits_clear_both_halves() {
        for (op, expected) in [
            ("K", "中"),
            ("X", "中  中中"),
            ("P", "中 中中"),
            ("@", "中   中中"),
            ("4hA", "中 A 中中"),
            ("2P", "中  中"),
        ] {
            let s = page(&format!("中中中中\x1b[4G\x1b[{op}"));
            assert_eq!(s.line(0), expected, "{op}");
        }
    }

    #[test]
    fn switch_and_resize_saved_pages() {
        let mut s = page("main\x1b[?1049hALT\x1b[?1049lB");
        assert_eq!(s.line(0), "mainB");
        send(&mut s, "\x1b[?47hX");
        assert_eq!(s.line(0), "    AXT");
        send(&mut s, "\x1b[?1047l\x1b[?47h");
        assert_eq!(s.line(0), "");
        send(&mut s, "\x1b[?47l\x1bc\x1b[6;12H\x1b7\x1b[?47h");
        s.resize(Size::new(4, 2));
        send(&mut s, "\x1b[?47l\x1b8Z");
        assert_eq!(s.line(1), "   Z");
        send(&mut s, "\x1b[?47h\x1bcRESET");
        assert_eq!(s.line(0), "RESE");
    }

    #[test]
    fn save_origin_charset_and_attributes() {
        let s = page("\x1b[2;5r\x1b[?6h\x1b)A\x0e\x1b7\x0f\x1b[?6l\x1b8\x1b[H#\x1b[1;21mD");
        assert_eq!(s.line(1), "£D");
        let flags = s.term.grid()[Line(1)][Column(1)].flags;
        assert!(flags.contains(Flags::BOLD | Flags::DOUBLE_UNDERLINE));
    }

    #[test]
    fn default_cursor_and_live_bell() {
        let mut s = page("");
        assert!(matches!(s.cursor().unwrap().shape, Shape::Default));
        s.apply(Output::Replay(b"\x07".to_vec()));
        assert!(!s.bell);
        send(&mut s, "\x07\x1b[2 q");
        assert!(s.bell);
        assert!(matches!(s.cursor().unwrap().shape, Shape::Block));
        send(&mut s, "\x1b[0 q");
        assert!(matches!(s.cursor().unwrap().shape, Shape::Default));
    }
}
