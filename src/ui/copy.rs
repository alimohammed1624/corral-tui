//! Selection uses terminal cell coordinates. Extract text only at copy
//! time, so wrap padding, tabs and the second half of wide glyphs are
//! interpreted exactly once by the emulator.
use super::*;
use crate::terminal::cell_width;

pub(super) struct Drag {
    id: Id,
    bounds: Rect,
    origin: (u16, u16),
    down: Position,
    clicks: u8,
    in_copy: bool,
}

fn base(screen: &Screen, x: u16, y: u16) -> u16 {
    if x > 0 && cell_width(&screen.cell(x - 1, y, false).text) == 2 {
        x - 1
    } else {
        x
    }
}

fn kind(screen: &Screen, x: u16, y: u16) -> u8 {
    let cell = screen.cell(base(screen, x, y), y, false);
    match cell.text.chars().next() {
        None => 0,
        Some(c) if c.is_whitespace() => 0,
        Some(c) if c.is_alphanumeric() || c == '_' => 1,
        _ => 2,
    }
}

fn last(screen: &Screen, y: u16) -> u16 {
    base(
        screen,
        (0..screen.size.cols)
            .rev()
            .find(|&x| kind(screen, x, y) != 0)
            .unwrap_or(0),
        y,
    )
}

fn word(screen: &Screen, x: u16, y: u16, forward: bool) -> u16 {
    let mut col = x;
    if forward {
        let class = kind(screen, x, y);
        while col + 1 < screen.size.cols && kind(screen, col, y) == class {
            col += 1;
        }
        while col + 1 < screen.size.cols && kind(screen, col, y) == 0 {
            col += 1;
        }
        col = col.min(last(screen, y)).max(x);
    } else {
        col = col.saturating_sub(1);
        while col > 0 && kind(screen, col, y) == 0 {
            col -= 1;
        }
        let class = kind(screen, col, y);
        while col > 0 && kind(screen, col - 1, y) == class {
            col -= 1;
        }
    }
    base(screen, col, y)
}

impl App {
    fn copy_selection(&mut self, view: CopyView, mouse: bool) {
        self.overlay = Overlay::None;
        let Some(s) = self.focused_mut() else { return };
        let end = view.location(s.offset());
        let text = s.copy_text(view.anchor.unwrap_or(end), end, view.columns);
        if !mouse {
            s.bottom();
        }
        if text.trim().is_empty() {
            self.notice("Selection is blank · clipboard unchanged");
        } else {
            self.clipboard = Some(STANDARD.encode(text));
            self.notice("Copied via OSC 52");
        }
    }
    pub(super) fn copy_key(&mut self, k: K, mut view: CopyView) {
        let Some(s) = self.focused_mut() else { return };
        let max = s.size.rows - 1;
        let location = view.location(s.offset());
        if view.offscreen != 0 && !matches!(k, K::Char('y' | 'q' | ']') | K::Esc | K::Enter) {
            s.show_row(location, &mut view.row);
            view.offscreen = 0;
        }
        let old = view.column;
        match k {
            K::Esc | K::Char('q' | ']') => {
                s.bottom();
                return;
            }
            K::Char('y') | K::Enter => return self.copy_selection(view, false),
            K::Char('k') | K::Up => {
                if view.row > 0 {
                    view.row -= 1
                } else {
                    s.scroll(1)
                }
            }
            K::Char('j') | K::Down => {
                if view.row < max {
                    view.row += 1
                } else {
                    s.scroll(-1)
                }
            }
            K::Char('u') | K::PageUp => s.scroll(i32::from(max.max(1))),
            K::Char('d') | K::PageDown => s.scroll(-i32::from(max.max(1))),
            K::Char('g') => {
                s.scroll(100000);
                view.row = 0;
                view.column = 0;
            }
            K::Char('G') => {
                s.bottom();
                view.row = max;
                view.column = 0;
            }
            K::Home | K::Char('0') => view.column = 0,
            K::End | K::Char('$') => view.column = last(s, view.row),
            K::Left | K::Char('h') => view.column = view.column.saturating_sub(1),
            K::Right | K::Char('l') => {
                let width = cell_width(&s.cell(view.column, view.row, false).text).max(1);
                view.column = (view.column + width as u16).min(s.size.cols - 1);
            }
            K::Char('b' | 'w') => view.column = word(s, view.column, view.row, k == K::Char('w')),
            K::Char(' ' | 'v' | 'V') => {
                let line = k == K::Char('V');
                if view.anchor.is_some() && view.line_mode == line {
                    view.anchor = None;
                    view.columns = None;
                    view.reverse = false;
                } else {
                    view.mark(s.offset(), line);
                }
            }
            _ => {}
        }
        view.column = base(s, view.column, view.row);
        if old != view.column || location != view.location(s.offset()) {
            view.extend(s.offset());
        }
        self.overlay = Overlay::Copy(view);
    }
    pub(super) fn begin_selection(&mut self, id: Id, r: Rect, pos: Position) {
        if r.width <= 2 || r.height <= 2 {
            return;
        }
        let Some(s) = self.screens.get(&id) else {
            return;
        };
        let mut origin = view::origin(s, r.width - 2, r.height - 2);
        let in_copy = matches!(self.overlay, Overlay::Copy(_));
        if let Overlay::Copy(old) = self.overlay {
            origin = old.origin(r.width - 2, r.height - 2);
        }
        let bounds = Rect::new(
            r.x + 1,
            r.y + 1,
            (r.width - 2).min(s.size.cols),
            (r.height - 2).min(s.size.rows),
        );
        if !bounds.contains(pos) {
            return;
        }
        let mut selection = CopyView {
            row: pos.y - bounds.y + origin.1,
            column: pos.x - bounds.x + origin.0,
            ..Default::default()
        };
        let clicks = self
            .clicks
            .as_ref()
            .filter(|(old, at, when, _)| {
                old == &id && *at == pos && when.elapsed() < Duration::from_millis(400)
            })
            .map_or(1, |(_, _, _, n)| n % 3 + 1);
        self.clicks = Some((id.clone(), pos, Instant::now(), clicks));
        selection.column = base(s, selection.column, selection.row);
        if clicks == 2 {
            let class = kind(s, selection.column, selection.row);
            while selection.column > 0 && kind(s, selection.column - 1, selection.row) == class {
                selection.column -= 1;
            }
            selection.mark(s.offset(), false);
            while selection.column + 1 < s.size.cols
                && kind(s, selection.column + 1, selection.row) == class
            {
                selection.column += 1;
            }
            selection.extend(s.offset());
        } else {
            selection.mark(s.offset(), clicks == 3);
        }
        self.selection_drag = Some(Drag {
            id,
            bounds,
            origin,
            down: pos,
            clicks,
            in_copy,
        });
        self.overlay = Overlay::Copy(selection);
    }
    pub(super) fn move_selection(&mut self, pos: Position, release: bool) {
        let Some(drag) = self.selection_drag.take() else {
            return;
        };
        let Overlay::Copy(mut view) = self.overlay else {
            return;
        };
        let Some(s) = self.screens.get(&drag.id) else {
            return;
        };
        if self.focus.as_ref() != Some(&drag.id) {
            return;
        }
        let moved = drag.down != pos;
        if moved {
            self.clicks = None;
            let r = drag.bounds;
            view.column =
                (pos.x.saturating_sub(r.x).min(r.width - 1) + drag.origin.0).min(s.size.cols - 1);
            view.row =
                (pos.y.saturating_sub(r.y).min(r.height - 1) + drag.origin.1).min(s.size.rows - 1);
            view.column = base(s, view.column, view.row);
            view.offscreen = 0;
            view.extend(s.offset());
        }
        if !release {
            self.selection_drag = Some(drag);
            self.overlay = Overlay::Copy(view);
        } else if moved || drag.clicks > 1 {
            self.copy_selection(view, true);
        } else if drag.in_copy {
            view.anchor = None;
            view.columns = None;
            self.overlay = Overlay::Copy(view);
        } else {
            self.overlay = Overlay::None;
        }
    }
    pub(super) fn cancel_selection(&mut self) {
        if let Some(d) = self.selection_drag.take()
            && !d.in_copy
            && matches!(self.overlay, Overlay::Copy(_))
        {
            self.overlay = Overlay::None;
        }
        self.clicks = None;
    }
}
impl CopyView {
    pub(super) fn origin(self, w: u16, h: u16) -> (u16, u16) {
        (
            self.column.saturating_add(1).saturating_sub(w),
            self.row.saturating_add(1).saturating_sub(h),
        )
    }
}
