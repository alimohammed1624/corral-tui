//! Older cores format both soft and hard line endings as CR LF. Repair
//! only row boundaries witnessed in the same order by terminal.read. No
//! bytes from the second representation enter the output stream.
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const HOME: &str = "\x1b[H";
const CLEAR: &str = "\x1b[H\x1b[2J";
const TABS: &str = "\x1b[3g";

struct Row {
    text: String,
    end: usize,
    width: usize,
    // A cursor advance at column zero cancels pending wrap.
    printable_start: bool,
}

fn csi(s: &str) -> Option<(&str, char, &str)> {
    let s = s.strip_prefix("\x1b[")?;
    let at = s.find(|c: char| !matches!(c, '0'..='9' | ';' | ':' | '?'))?;
    let (args, tail) = s.split_at(at);
    let mut chars = tail.chars();
    Some((args, chars.next()?, chars.as_str()))
}

// Only the small subset emitted inside formatted rows is safe to reflow.
// Keep all original escape sequences, including SGR resets either side
// of a wrap. Unsupported controls are a reason to skip the repair.
fn row(raw: &str, offset: usize, cols: usize) -> Option<Row> {
    let mut s = raw;
    let mut text = String::new();
    let mut printable_start = true;
    while !s.is_empty() {
        if s.starts_with('\x1b') {
            let (args, op, tail) = csi(s)?;
            match op {
                'm' => {}
                'C' => {
                    let n = args.parse::<usize>().ok()?;
                    if n == 0 || n > cols || text.len() + n > cols * 8 {
                        return None;
                    }
                    printable_start &= !text.is_empty();
                    text.extend(std::iter::repeat_n(' ', n));
                }
                _ => return None,
            }
            s = tail;
        } else {
            let n = s.find('\x1b').unwrap_or(s.len());
            let run = &s[..n];
            if run.chars().any(char::is_control) {
                return None;
            }
            text.push_str(run);
            s = &s[n..];
        }
    }
    let width = text.width();
    (width <= cols).then_some(Row {
        text,
        end: offset + raw.len(),
        width,
        printable_start,
    })
}

// Only parse the suffix the logical dump could possibly cover. Keep the
// original byte offsets and bound expansion of cursor-forward sequences.
fn rows(raw: &str, offset: usize, cols: usize, limit: usize) -> Option<Vec<Row>> {
    let mut end = offset + raw.len() + 2;
    let mut budget = 2 * 1024 * 1024_usize;
    let mut result = Vec::new();
    for line in raw.rsplit("\r\n").take(limit) {
        end -= line.len() + 2;
        let row = row(line, end, cols)?;
        budget = budget.checked_sub(row.text.len() + std::mem::size_of::<Row>())?;
        result.push(row);
    }
    result.reverse();
    Some(result)
}

fn page(
    paint: &str,
    cols: usize,
    height: usize,
    history_limit: usize,
) -> Option<(Vec<Row>, usize)> {
    let (header, formatted) = paint.rsplit_once(TABS)?;
    let (tabs, content) = formatted.split_once(HOME)?;
    // The prologue programs tab stops before moving to the origin.
    let mut rest = tabs;
    while !rest.is_empty() {
        let (_, 'G', tail) = csi(rest)? else {
            return None;
        };
        rest = tail.strip_prefix("\x1bH")?;
    }
    // Absolute cursor restoration ends the grid. No status report, partial
    // continuation, or coalesced live data after this point participates.
    let mut tail = content;
    loop {
        tail = &tail[tail.find("\x1b[")?..];
        let (args, op, next) = csi(tail)?;
        if op == 'H' {
            let (x, y) = args.split_once(';')?;
            x.parse::<u16>().ok()?;
            y.parse::<u16>().ok()?;
            break;
        }
        tail = next;
    }
    let body = &content[..content.len() - tail.len()];
    let mut visible = rows(body, paint.len() - content.len(), cols, height + 1)?;
    if visible.len() > height {
        return None;
    }
    while visible
        .last()
        .is_some_and(|r| r.text.trim_end_matches(' ').is_empty())
    {
        visible.pop();
    }
    let mut all = Vec::new();
    if !header.contains("\x1b[?1049h") {
        let (_, history) = header.split_once(CLEAR)?;
        if let Some((history, _)) = history.split_once(CLEAR) {
            let raw = history.trim_end_matches('\n');
            if history.len() - raw.len() != height {
                return None;
            }
            let raw = raw.strip_suffix("\x1b[0m\r")?;
            let start = header.find(CLEAR)? + CLEAR.len();
            all = rows(raw, start, cols, history_limit)?;
        }
    }
    let boundary = all.len();
    all.extend(visible);
    Some((all, boundary))
}

#[derive(Default)]
struct Edits {
    remove: Vec<usize>,
    bridge: Option<(usize, char)>,
}

fn breaks(paint: &str, text: &str, cols: usize, height: usize) -> Option<Edits> {
    if paint.contains("\x1b[?7l") {
        return None;
    }
    // A wrapped row consumes at least cols-1 bytes, even if a wide
    // character had to move to the next line. The dump contains at most
    // height logical lines. Older history cannot provide evidence.
    let history_limit = height + text.len() / cols.saturating_sub(1).max(1);
    let (rows, boundary) = page(paint, cols, height, history_limit)?;
    let mut i = rows.len();
    let mut edits = Edits::default();
    // Both representations end at the last nonblank row. Work backwards:
    // core may have retained more history than requested, and lines=0
    // returns at most one screen of logical (not physical) lines.
    for line in text.rsplit('\n') {
        let mut rest = line;
        let last = i;
        loop {
            i = i.checked_sub(1)?;
            let row = &rows[i];
            let part = if i + 1 == last {
                row.text.trim_end_matches(' ')
            } else {
                &row.text
            };
            if part.is_empty() && !rest.is_empty() {
                return None;
            }
            rest = rest.strip_suffix(part)?;
            if rest.is_empty() {
                break;
            }
            let prior = rows.get(i.checked_sub(1)?)?;
            if prior.width < cols
                && rest.len() == cols - prior.width
                && rest.bytes().all(|b| b == b' ')
                && line.width() > cols
                && i + 1 == last
            {
                // Core can prepend exactly the previous short row's unused
                // columns after a region scroll. This is a hard boundary.
                break;
            }
            let glyph = row.text.chars().next()?;
            let first = glyph.width()?;
            if !row.printable_start || first == 0 || prior.width + first <= cols {
                return None;
            }
            if i == boundary {
                // The last history row must wrap before the screen clear.
                // As in core's size-control paint, let the first screen glyph
                // trigger that wrap in place of one scroll LF. The subsequent
                // clear and complete visible page overwrite the scratch cell.
                edits.bridge = Some((prior.end, glyph));
            } else {
                edits.remove.push(prior.end);
            }
        }
    }
    (i <= boundary).then_some(edits)
}

pub(crate) fn restore(data: &mut Vec<u8>, text: &str, cols: u16, height: u16) {
    if !data.starts_with(super::paint::START) || cols == 0 || height == 0 {
        return;
    }
    let Some(end) = data
        .windows(8)
        .position(|s| matches!(s, b"\x1b[?9001h" | b"\x1b[?9001l"))
    else {
        return;
    };
    let Ok(paint) = std::str::from_utf8(&data[..end]) else {
        return;
    };
    let Some(edits) = breaks(paint, text, cols.into(), height.into()) else {
        return;
    };
    if let Some((end, glyph)) = edits.bridge {
        let scroll = b"\x1b[0m\r\n";
        if !data[end..].starts_with(scroll) {
            return;
        }
        // Insert after the other edits so all byte offsets remain valid.
        let skipped = edits.remove.iter().filter(|&&at| at < end).count() * 2;
        compact(data, edits.remove);
        let at = end - skipped;
        data.remove(at + scroll.len() - 1);
        data.splice(at..at, glyph.encode_utf8(&mut [0; 4]).bytes());
    } else {
        compact(data, edits.remove);
    }
}

fn compact(data: &mut Vec<u8>, offsets: Vec<usize>) {
    if offsets.is_empty() {
        return;
    }
    let mut start = 0;
    let mut dest = 0;
    for end in offsets.into_iter().rev() {
        debug_assert_eq!(&data[end..end + 2], b"\r\n");
        data.copy_within(start..end, dest);
        dest += end - start;
        start = end + 2;
    }
    data.copy_within(start.., dest);
    data.truncate(dest + data.len() - start);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(body: &str) -> Vec<u8> {
        let mut paint = super::super::paint::START.to_vec();
        paint.extend(format!("{CLEAR}{TABS}{HOME}{body}\x1b[2;2H\x1b[0m\x1b[?9001l").bytes());
        paint
    }

    #[test]
    fn remove_only_proven_wraps_keep_hard_breaks_styles_and_live_output() {
        for (body, text, expected) in [
            (
                "abcd\r\nef\r\n1234\r\ng",
                "abcdef\n1234\ng",
                "abcdef\r\n1234\r\ng",
            ),
            ("abc\r\n界x", "abc界x", "abc界x"),
            ("ab界\r\nx", "ab界x", "ab界x"),
            (
                "\x1b[31mabcd\x1b[m\r\n\x1b[31me",
                "abcde",
                "\x1b[31mabcd\x1b[m\x1b[31me",
            ),
            (
                "\x1b[44ma   \x1b[m\r\nb   ",
                "a   b",
                "\x1b[44ma   \x1b[mb   ",
            ),
            (
                "abcd\r\nX\r\nx\r\nzz",
                "abcdX\nx\n   zz",
                "abcdX\r\nx\r\nzz",
            ),
            (
                "abcd\r\nx\x1b[2;1H\x1b[?1049h\x1b[!p\x1b[3g\x1b[H0123\r\ny",
                "0123y",
                "abcd\r\nx\x1b[2;1H\x1b[?1049h\x1b[!p\x1b[3g\x1b[H0123y",
            ),
        ] {
            let mut bytes = fixture(body);
            let live = b"\x1b[3g\x1b[Habcd\r\nef\x1b[2;2H\x1b[?9001l\xff";
            bytes.extend(live);
            restore(&mut bytes, text, 4, 4);
            let mut wanted = fixture(expected);
            wanted.extend(live);
            assert_eq!(bytes, wanted, "{body:?}");
        }
    }

    #[test]
    fn mismatch_missing_witness_and_cursor_controls_preserve_original() {
        for (body, text) in [
            ("four\r\nA", "four\nA"),
            ("four\r\nA", "fourB"),
            ("four\r\nA\r\nlast", "fourAlast"),
            ("abc\r\nA", "abcA"),
            ("abcd\r\n\x1b[1CA", "abcd A"),
            ("four\r\nA\r\nlast", "fourA\nlater"),
            ("four\r\nx\r\nextra", "fourx"),
            ("four\r\nx\r\n    ", "four\nx"),
        ] {
            let mut data = fixture(body);
            restore(&mut data, text, 4, 4);
            assert_eq!(data, fixture(body));
        }
    }

    #[test]
    fn history_suffix_and_wrap_onto_screen() {
        let paint = |history: &str, scroll: &str, screen: &str| {
            let mut bytes = super::super::paint::START.to_vec();
            bytes.extend(format!("{CLEAR}{history}\x1b[0m\r{scroll}{CLEAR}{TABS}{HOME}{screen}\x1b[2;2H\x1b[?9001l").bytes());
            bytes
        };
        let mut bytes = paint("OLD!\r\nz\r\nabcd\r\nefgh", "\n\n\n", "ij\r\nend");
        restore(&mut bytes, "abcdefghij\nend", 4, 3);
        assert_eq!(bytes, paint("OLD!\r\nz\r\nabcdefghi", "\n\n", "ij\r\nend"));
    }
}
