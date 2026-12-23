//! A tape of source glyphs. Indices, never glyph equality, are identities:
//! both halves of a wide character have the same index. Tab filler has its
//! own identity and points at the tab that generated it. Unwritten cells
//! and padding before a wrapped wide glyph have no identity.
//!
//! Copy either half once, keep combining/ZWJ sequences intact. A selected
//! tab head copies HT, filler alone copies spaces. Join soft wraps without
//! a separator and hard breaks with LF. A character selection preserves
//! printed spaces, while line mode trims trailing spaces like tmux.
//!
//! All content mutations target the live grid. Only a resize or an
//! explicit scroll affects the snapshot. Increase CORRAL_COPY_CASES for
//! longer local runs.
use super::*;

#[derive(Clone, Copy, Debug)]
enum Op {
    Resize(u16, u16),
    Append(usize),
    Scroll(i32),
    Region(bool),
    Clear,
    History,
    Alternate,
    Overwrite(usize),
}

#[derive(Clone, Debug)]
struct Case {
    width: usize,
    lines: Vec<Vec<&'static str>>,
    a: usize,
    b: usize,
    line: bool,
    ops: Vec<Op>,
}

struct Rng(u64);

impl Rng {
    fn pick(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        (self.0 >> 32) as usize % n
    }
}

fn generate(seed: u64) -> Case {
    let mut rng = Rng(seed);
    let width = 4 + rng.pick(14);
    let mut lines = vec![vec!["a"; width - rng.pick(3)]];
    lines[0].push(["界", "b", "👩‍💻", "e\u{301}"][rng.pick(4)]);
    for _ in 0..2 + rng.pick(3) {
        let mut line = vec![];
        if rng.pick(4) == 0 {
            line.extend(["a", "\t", "Z"]);
        }
        for _ in 0..rng.pick(12) {
            line.push([" ", "a", "b", "界", "e\u{301}", "👩‍💻", "🍡"][rng.pick(7)]);
        }
        if rng.pick(3) == 0 {
            line.extend([" ", " "]);
        }
        lines.push(line);
    }
    let mut ops = vec![];
    match rng.pick(10) {
        0 | 1 => ops.push(Op::Region(rng.pick(2) == 0)),
        2 => ops.push(Op::Alternate),
        3 => {
            ops.push(Op::Append(rng.pick(8)));
            ops.push(if rng.pick(2) == 0 {
                Op::Clear
            } else {
                Op::History
            });
        }
        4 => ops.push(Op::Overwrite(rng.pick(65536))),
        _ => {
            ops.push(Op::Append(rng.pick(5)));
            ops.push(Op::Scroll(rng.pick(11) as i32));
            for w in [2 + rng.pick(5), 18 + rng.pick(8), 3 + rng.pick(6), width] {
                ops.push(Op::Resize(w as u16, (3 + rng.pick(10)) as u16));
            }
        }
    }
    if seed % 2048 == 1 {
        ops = vec![Op::Append(HISTORY + 8)];
    }
    Case {
        width,
        lines,
        a: rng.pick(65536),
        b: rng.pick(65536),
        line: rng.pick(5) == 0,
        ops,
    }
}

#[derive(Clone, Copy)]
enum Glyph {
    Text(&'static str),
    TabFill(usize),
    Break,
}

fn width(g: Glyph) -> usize {
    match g {
        Glyph::Text("界" | "👩‍💻" | "🍡") => 2,
        _ => 1,
    }
}

impl Case {
    fn tape(&self) -> Vec<Glyph> {
        let mut tape = vec![];
        for line in &self.lines {
            let mut col = 0;
            for &text in line {
                if text == "\t" {
                    let id = tape.len();
                    tape.push(Glyph::Text(text));
                    let stop = (8 * (col / 8 + 1)).min(self.width - 1);
                    tape.extend((col + 1..stop).map(|_| Glyph::TabFill(id)));
                    col = stop;
                } else {
                    let glyph = Glyph::Text(text);
                    let w = width(glyph);
                    if col + w > self.width {
                        col = 0;
                    }
                    col += w;
                    tape.push(glyph);
                }
            }
            tape.push(Glyph::Break);
        }
        tape.push(Glyph::Text("#"));
        tape
    }
}

// No terminal API in the reference. Each physical row holds the source
// indices for its occupied columns and the ID of its hard break, if any.
#[derive(Default)]
struct Row {
    cells: Vec<usize>,
    end: Option<usize>,
}

fn layout(tape: &[Glyph], cols: usize) -> Vec<Row> {
    let mut rows = vec![];
    let mut row = Row::default();
    for (id, &g) in tape.iter().enumerate() {
        if matches!(g, Glyph::Break) {
            row.end = Some(id);
            rows.push(std::mem::take(&mut row));
        } else {
            if row.cells.len() + width(g) > cols {
                rows.push(std::mem::take(&mut row));
            }
            row.cells.extend(std::iter::repeat_n(id, width(g)));
        }
    }
    rows.push(row);
    rows
}

fn selected(rows: &[Row], cols: usize, a: usize, b: usize) -> Vec<usize> {
    let mut result = vec![];
    for pos in a..=b {
        let row = &rows[pos / cols];
        if let Some(&id) = row.cells.get(pos % cols)
            && result.last() != Some(&id)
        {
            result.push(id);
        }
        if pos % cols == cols - 1
            && pos < b
            && let Some(end) = row.end
        {
            result.push(end);
        }
    }
    result
}

fn contents(tape: &[Glyph], ids: &[usize], line: bool) -> String {
    let mut result = String::new();
    for &id in ids {
        match tape[id] {
            Glyph::Text(" ")
                if line
                    && matches!(
                        tape[id + 1..]
                            .iter()
                            .find(|g| !matches!(g, Glyph::Text(" "))),
                        Some(Glyph::Break)
                    ) => {}
            Glyph::Text(s) => result.push_str(s),
            Glyph::TabFill(head) if head < ids[0] => result.push(' '),
            Glyph::TabFill(_) => (),
            Glyph::Break => result.push('\n'),
        }
    }
    result
}

impl Case {
    fn check(&self) -> Result<(), String> {
        let tape = self.tape();
        let rows = layout(&tape, self.width);
        let n = rows.len();
        let a = self.a % ((n - 1) * self.width);
        let b = self.b % ((n - 1) * self.width);
        // Generate both directions on one row, as well as across rows.
        let b = if self.a.is_multiple_of(4) {
            a / self.width * self.width + b % self.width
        } else {
            b
        };
        let (mut lo, mut hi) = (a.min(b), a.max(b));
        if self.line {
            let (mut first, mut last) = (lo / self.width, hi / self.width);
            while first > 0 && rows[first - 1].end.is_none() {
                first -= 1;
            }
            while rows[last].end.is_none() {
                last += 1;
            }
            lo = first * self.width;
            hi = (last + 1) * self.width - 1;
        }
        let ids = selected(&rows, self.width, lo, hi);
        let expected = contents(&tape, &ids, self.line);
        let mut screen = Screen::new(Size::new(self.width as u16, n as u16));
        let mut bytes = String::new();
        for line in &self.lines {
            bytes.push_str(&line.concat());
            bytes.push_str("\r\n");
        }
        bytes.push_str("#\r");
        screen.apply(Output::Live(bytes.into_bytes()));
        let mut live = screen;
        let mut screen = live.freeze();
        // Exercise the same endpoint transitions as keyboard and mouse.
        // Only the independent tape above decides what should be copied.
        let mut view = CopyView {
            row: (a / self.width) as u16,
            column: (a % self.width) as u16,
            ..CopyView::default()
        };
        view.mark(0, self.line);
        view.row = (b / self.width) as u16;
        view.column = (b % self.width) as u16;
        view.extend(0);
        view = screen.selection_extent(view);
        for op in std::iter::once(None).chain(self.ops.iter().copied().map(Some)) {
            if let Some(op) = op {
                let mut send = |data: String| {
                    live.apply(Output::Live(data.into_bytes()));
                };
                match op {
                    Op::Overwrite(index) => {
                        // Both the initial anchor and another arbitrary cell.
                        for pos in [a, index % (self.width * n)] {
                            send(format!(
                                "\x1b[{};{}H!",
                                pos / self.width + 1,
                                pos % self.width + 1
                            ));
                        }
                    }
                    Op::Append(lines) => send("\r\nx".repeat(lines)),
                    Op::Resize(w, h) => {
                        let size = Size::new(w, h);
                        live.resize(size);
                        if !screen.resize_copy(size, &mut view) {
                            return Err(format!("{op:?}: snapshot lost its selection"));
                        }
                    }
                    Op::Scroll(delta) => {
                        let prev = screen.offset() as i32;
                        screen.scroll(delta);
                        view.offscreen += screen.offset() as i32 - prev;
                    }
                    Op::Clear => send("\x1b[2J".into()),
                    Op::History => send("\x1b[3J".into()),
                    Op::Alternate => send("\x1b[?1049hother\x1b[?1049l".into()),
                    Op::Region(up) => send(format!(
                        "\x1b[2;{}r\x1b[{}",
                        n - 1,
                        if up { 'S' } else { 'T' }
                    )),
                }
            }
            let y = i32::from(view.row) + view.offscreen - screen.offset() as i32;
            if (a / self.width != b / self.width || !self.line) && view.reverse != (a > b) {
                return Err(format!("{op:?}: active endpoint reversed {a}..{b}"));
            }
            if view.anchor != Some(y) && (y < view.anchor.unwrap()) != view.reverse {
                return Err(format!("{op:?}: anchor and cursor swapped {a}..{b}"));
            }
            let got = screen.selected_text(view);
            if got != expected {
                return Err(format!("{op:?}: {a}..{b} {got:?} != {expected:?}"));
            }
        }
        Ok(())
    }
    fn minimize(&mut self) {
        for i in (0..self.ops.len()).rev() {
            let op = self.ops.remove(i);
            if self.check().is_ok() {
                self.ops.insert(i, op);
            }
        }
        for row in (0..self.lines.len()).rev() {
            if self.lines.len() > 2 {
                let line = self.lines.remove(row);
                if self.check().is_err() {
                    continue;
                }
                self.lines.insert(row, line);
            }
            for i in (0..self.lines[row].len()).rev() {
                if self.lines[row][i] == "\t" || self.lines[row].get(i + 1) == Some(&"\t") {
                    continue;
                }
                let item = self.lines[row].remove(i);
                if self.check().is_ok() {
                    self.lines[row].insert(i, item);
                }
            }
        }
    }
}

#[test]
fn copy_by_glyph_identity() {
    std::thread::scope(|scope| {
        for worker in 0..4 {
            scope.spawn(move || {
                let cases = std::env::var("CORRAL_COPY_CASES")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(20_480u64)
                    .max(20_480);
                for seed in (worker..cases).step_by(4) {
                    let mut case = generate(seed);
                    if case.check().is_err() {
                        case.minimize();
                        panic!(
                            "seed {seed}, minimized {case:?}: {}",
                            case.check().unwrap_err()
                        );
                    }
                }
            });
        }
    });
}
