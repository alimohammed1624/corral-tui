//! Ghostty v1 as documented by Ghostty's src/terminal/snapshot/snapshot.ksy
//! (83fb956). CRC32C protects each record. Pages contain packed cell grids.
//! History pages arrive in reverse chronological order.
mod kitty;
use crate::{Error, Result};
use std::{collections::HashMap, fmt::Write};

pub(crate) const MAX: usize = 64 * 1024 * 1024;
const BAD: Error = Error::Protocol("invalid Ghostty snapshot");

#[derive(Debug)]
pub struct Snapshot {
    pub columns: u16,
    pub rows: u16,
    pub alternate: bool,
    pub history_rows: u64,
    /// Replay into a fresh emulator at the indicated size, before live output.
    pub vt: Vec<u8>,
    /// The original snapshot contained Kitty graphics records.
    pub has_graphics: bool,
}

#[derive(Clone, Copy)]
struct Read<'a>(&'a [u8]);
impl<'a> Read<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (part, rest) = self.0.split_at_checked(n).ok_or(BAD)?;
        self.0 = rest;
        Ok(part)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| BAD)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    fn string(&mut self) -> Result<&'a [u8]> {
        let len = self.u32()?;
        self.take(len as usize)
    }
}

/// Incremental framing: never rescan previous records or search for magic in PTY data.
#[derive(Default)]
pub(crate) struct Framer {
    buf: Vec<u8>,
    offset: usize,
}
impl Framer {
    pub fn push(&mut self, chunk: &[u8]) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        if chunk.len() > MAX + 65536 - self.buf.len() {
            return Err(Error::TooLarge);
        }
        self.buf.extend_from_slice(chunk);
        if self.offset == 0 {
            if self.buf.len() < 10 {
                return Ok(None);
            }
            let mut r = Read(&self.buf);
            if r.take(8)? != b"GHOSTSNP" {
                return Err(BAD);
            }
            let version = r.u16()?;
            if version != 1 {
                return Err(Error::SnapshotVersion(version));
            }
            self.offset = 10;
        }
        while self.buf.len() - self.offset >= 10 {
            let mut r = Read(&self.buf[self.offset..]);
            let tag = r.u16()?;
            let end = (self.offset + 10)
                .checked_add(r.u32()? as usize)
                .ok_or(Error::TooLarge)?;
            if end > MAX {
                return Err(Error::TooLarge);
            }
            if end > self.buf.len() {
                break;
            }
            self.offset = end;
            if tag == 6 {
                let rest = self.buf.split_off(end);
                return Ok(Some((std::mem::take(&mut self.buf), rest)));
            }
        }
        Ok(None)
    }
}

#[derive(Default)]
struct Screen<'a> {
    images: kitty::Images<'a>,
    header: &'a [u8],
    pages: Vec<&'a [u8]>,
    history: Vec<&'a [u8]>,
}
impl Snapshot {
    /// Decode exactly one framed v1 snapshot. Unknown optional records are skipped.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX {
            return Err(Error::TooLarge);
        }
        let mut r = Read(bytes);
        if r.take(8)? != b"GHOSTSNP" {
            return Err(BAD);
        }
        let version = r.u16()?;
        if version != 1 {
            return Err(Error::SnapshotVersion(version));
        }
        let mut screens = [Screen::default(), Screen::default()];
        let mut header = &[][..];
        let mut continuation = &[][..];
        let mut key = 0;
        let mut history = false;
        let mut graphics = false;
        let mut count = 0;
        loop {
            let start = r.0;
            let tag = r.u16()?;
            let len = r.u32()? as usize;
            let crc = r.u32()?;
            let payload = r.take(len)?;
            if crc32c::crc32c_append(crc32c::crc32c(&start[..6]), payload) != crc {
                return Err(Error::Protocol("bad snapshot CRC32C"));
            }
            match tag {
                1 => header = payload,
                2 | 4 => {
                    key = Read(payload).u16()? as usize;
                    let screen = screens.get_mut(key).ok_or(BAD)?;
                    history = tag == 4;
                    if !history {
                        screen.header = payload;
                    }
                }
                3 => {
                    count += 1;
                    if count > 65536 {
                        return Err(Error::TooLarge);
                    }
                    let screen = &mut screens[key];
                    if history {
                        screen.history.push(payload)
                    } else {
                        screen.pages.push(payload)
                    }
                }
                6 if len == 0 && r.0.is_empty() => break,
                6 => return Err(BAD),
                7 => continuation = payload,
                8 | 9 => {
                    graphics = true;
                    let mut image = Read(payload);
                    let screen = screens.get_mut(image.u16()? as usize).ok_or(BAD)?;
                    screen.images.record(tag, image)?;
                }
                10 => graphics = true,
                _ => (),
            }
        }
        let mut t = Read(header);
        let columns = t.u16()?;
        let rows = t.u16()?;
        if columns == 0 || rows == 0 {
            return Err(BAD);
        }
        t.take(8)?;
        let top = t.u16()?;
        let bottom = t.u16()?;
        t.take(5)?;
        let active = t.u16()? as usize;
        if active > 1 || top > bottom || bottom >= rows {
            return Err(BAD);
        }
        t.take(16)?;
        let modes = t.u64()?;
        let mut vt = String::from("\x1bc");
        palette(&mut vt, header, columns)?;
        let mut history_rows = 0;
        for (i, screen) in screens[..=active].iter().enumerate() {
            if i == 1 {
                let mode = if modes & (1 << 16) != 0 {
                    47
                } else if modes & (1 << 33) != 0 {
                    1047
                } else {
                    1049
                };
                let _ = write!(vt, "\x1b[?{mode}h\x0f\x1b(B\x1b[0m\x1b[H\x1b[2J");
            }
            let mut s = Read(screen.header);
            s.take(4)?;
            let history = s.u64()?;
            if i == 0 {
                history_rows = history;
            }
            let x = s.u16()?;
            let y = s.u16()?;
            let shape = s.byte()?;
            let pending = s.byte()? & 1 != 0;
            let pen = s.array()?;
            let mut line_count = 0u64;
            let mut wrap = Wrap::default();
            if pending {
                wrap.pending_line = history.checked_add(u64::from(y));
            }
            for page in screen.history.iter().rev() {
                render_page(&mut vt, page, columns, &mut line_count, &mut wrap)?;
            }
            let mut starts = Vec::new();
            let mut start = line_count;
            for page in &screen.pages {
                starts.push(start);
                let mut header = Read(page);
                header.u16()?;
                start += u64::from(header.u16()?);
            }
            screen
                .images
                .render(&mut vt, &starts, &mut wrap.pins, columns, rows)?;
            for page in &screen.pages {
                render_page(&mut vt, page, columns, &mut line_count, &mut wrap)?;
            }
            if history.checked_add(u64::from(rows)) != Some(line_count) || x >= columns || y >= rows
            {
                return Err(BAD);
            }
            restore_screen(&mut vt, s, columns, rows)?;
            if i == active {
                if top != 0 || bottom != rows - 1 {
                    let _ = write!(vt, "\x1b[{};{}r", top + 1, bottom + 1);
                }
                restore_modes(&mut vt, modes, shape);
            }
            let row = if i == active && modes & (1 << 8) != 0 {
                y.saturating_sub(top)
            } else {
                y
            };
            // CUP clears pending wrap. Repaint the final glyph at the right
            // margin so a following printable byte advances to the next row.
            if let Some((col, style, text, uri)) = wrap.margin {
                let _ = write!(vt, "\x1b[{};{}H", row + 1, col + 1);
                sgr(&mut vt, style);
                link(&mut vt, uri.as_deref());
                vt.push_str(&text);
                if uri.is_some() {
                    link(&mut vt, None);
                }
            } else {
                let _ = write!(vt, "\x1b[{};{}H", row + 1, x + 1);
            }
            sgr(&mut vt, pen);
            charset(&mut vt, screen.header[38], screen.header[39]);
        }
        if vt.len() + continuation.len() > MAX {
            return Err(Error::TooLarge);
        }
        let mut vt = vt.into_bytes();
        vt.extend_from_slice(continuation);
        Ok(Self {
            columns,
            rows,
            alternate: active == 1,
            history_rows,
            vt,
            has_graphics: graphics,
        })
    }
}

fn palette(out: &mut String, header: &[u8], columns: u16) -> Result<()> {
    let mut t = Read(header);
    t.take(63)?;
    for index in [11, 10, 12] {
        t.take(4)?;
        let [set, r, g, b] = t.array()?;
        if set == 1 {
            let _ = write!(out, "\x1b]{index};#{r:02x}{g:02x}{b:02x}\x1b\\");
        }
    }
    t.take(16)?;
    let stops = t.take(usize::from(columns).div_ceil(8))?;
    let at = |col: usize| stops[col / 8] & (1 << (col % 8)) != 0;
    if (0..usize::from(columns)).any(|col| at(col) != (col > 0 && col % 8 == 0)) {
        out.push_str("\x1b[3g");
        for col in (0..usize::from(columns)).filter(|&col| at(col)) {
            let _ = write!(out, "\x1b[{}G\x1bH", col + 1);
        }
        out.push_str("\x1b[H");
    }
    t.take(768)?;
    let mask = t.take(32)?;
    for i in 0..256 {
        if mask[i / 8] & (1 << (i % 8)) != 0 {
            let [r, g, b] = t.array()?;
            let _ = write!(out, "\x1b]4;{i};#{r:02x}{g:02x}{b:02x}\x1b\\");
        }
    }
    Ok(())
}

// Four two-bit designations, followed by the GL/GR selectors.
fn charset(out: &mut String, sets: u8, selectors: u8) {
    for (i, slot) in ['(', ')', '*', '+'].into_iter().enumerate() {
        let kind = if (sets >> (2 * i)) & 3 == 3 { '0' } else { 'B' };
        let _ = write!(out, "\x1b{slot}{kind}");
    }
    out.push_str(["\x0f", "\x0e", "\x1bn", "\x1bo"][usize::from(selectors & 3)]);
}

fn restore_screen(out: &mut String, mut screen: Read<'_>, cols: u16, rows: u16) -> Result<()> {
    screen.take(7)?;
    // Ghostty stores an eight-slot circular keyboard stack per screen.
    // Replay from the oldest nonempty entry, retaining nested zero modes.
    let top = usize::from(screen.byte()?);
    let flags = screen.take(8)?;
    if top >= flags.len() {
        return Err(BAD);
    }
    for &flag in flags[top + 1..]
        .iter()
        .chain(&flags[..=top])
        .skip_while(|&&b| b == 0)
    {
        let _ = write!(out, "\x1b[>{}u", flag & 31);
    }
    screen.take(2)?;
    if screen.byte()? != 0 {
        let x = screen.u16()?;
        let y = screen.u16()?;
        let _ = write!(out, "\x1b[{};{}H", y.min(rows - 1) + 1, x.min(cols - 1) + 1);
        sgr(out, screen.array()?);
        screen.byte()?;
        charset(out, screen.byte()?, screen.byte()?);
        out.push_str("\x1b7\x0f\x1b(B");
    }
    Ok(())
}

fn restore_modes(vt: &mut String, modes: u64, shape: u8) {
    let enabled = |bit: u32| modes & (1u64 << bit) != 0;
    for (bit, mode) in [(1, 4), (3, 20)] {
        if enabled(bit) {
            let _ = write!(vt, "\x1b[{mode}h");
        }
    }
    // Do not replay DECCOLM or the alternate-screen bits here: both can
    // erase the picture just constructed.
    for (bit, mode) in [
        (4, 1),
        (7, 5),
        (8, 6),
        (9, 7),
        (10, 8),
        (11, 9),
        (12, 12),
        (13, 25),
        (15, 45),
        (17, 66),
        (18, 67),
        (20, 1000),
        (21, 1002),
        (22, 1003),
        (23, 1004),
        (24, 1005),
        (25, 1006),
        (26, 1007),
        (27, 1015),
        (28, 1016),
        (36, 2004),
        (37, 2026),
        (38, 2027),
    ] {
        let action = if enabled(bit) { 'h' } else { 'l' };
        let _ = write!(vt, "\x1b[?{mode}{action}");
    }
    // A v1 snapshot cannot distinguish an untouched default block
    // from an explicit block. Do not override the user's outer default.
    let style = match shape {
        0 => 5 + i32::from(!enabled(12)),
        2 => 3 + i32::from(!enabled(12)),
        _ => 0,
    };
    let _ = write!(vt, "\x1b[{style} q");
}
type Style = [u8; 16];
fn sgr(out: &mut String, style: Style) {
    out.push_str("\x1b[0");
    for (i, code) in [1, 3, 2, 5, 7, 8, 9, 53].iter().enumerate() {
        if style[12] & (1 << i) != 0 {
            let _ = write!(out, ";{code}");
        }
    }
    match style[13] & 7 {
        1 => out.push_str(";4"),
        u @ 2..=5 => {
            let _ = write!(out, ";4:{u}");
        }
        _ => (),
    }
    for (c, n) in style.as_chunks::<4>().0.iter().zip([38, 48, 58]) {
        match c {
            [1, i, _, _] => {
                let _ = write!(out, ";{n};5;{i}");
            }
            [2, r, g, b] => {
                let _ = write!(out, ";{n};2;{r};{g};{b}");
            }
            _ => (),
        }
    }
    out.push('m');
}

fn scalar(cp: u32) -> char {
    if cp == 0 {
        ' '
    } else {
        char::from_u32(cp)
            .filter(|c| !c.is_control())
            .unwrap_or(char::REPLACEMENT_CHARACTER)
    }
}

#[derive(Default)]
struct Wrap {
    pins: HashMap<u64, String>,
    soft: bool,
    pending_line: Option<u64>,
    margin: Option<(u16, Style, String, Option<String>)>,
}

// Page strings are untrusted. Only reconstruct links the viewer can show,
// never interpolate the peer's OSC parameters or explicit IDs.
/// OSC 8 targets safe to forward across a local or remote terminal boundary.
pub fn safe_uri(bytes: &[u8]) -> Option<&str> {
    if bytes.len() > 2048 {
        return None;
    }
    let uri = std::str::from_utf8(bytes).ok()?;
    if uri.chars().any(|c|c.is_control() || c.is_whitespace() ||
        matches!(c,'\\'|'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{10eeee}')) {
        return None;
    }
    if let Some(mail) = uri.strip_prefix("mailto:") {
        return (!mail.is_empty()
            && !mail.starts_with('/')
            && !mail
                .as_bytes()
                .windows(3)
                .any(|w| w.eq_ignore_ascii_case(b"%0a") || w.eq_ignore_ascii_case(b"%0d")))
        .then_some(uri);
    }
    let authority = uri
        .strip_prefix("https://")
        .or_else(|| uri.strip_prefix("http://"))?
        .split(['/', '?', '#'])
        .next()?;
    (!authority.is_empty()
        && authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b)))
    .then_some(uri)
}

fn link(out: &mut String, uri: Option<&str>) {
    out.push_str("\x1b]8;;");
    out.push_str(uri.unwrap_or_default());
    out.push_str("\x1b\\");
}

fn render_page(
    out: &mut String,
    page: &[u8],
    columns: u16,
    lines: &mut u64,
    wrap: &mut Wrap,
) -> Result<()> {
    let mut r = Read(page);
    if r.u16()? != columns {
        return Err(BAD);
    }
    let rows = r.u16()?;
    let styles = r.u16()?;
    let links = r.u16()?;
    r.take(12)?;
    let mut table = HashMap::new();
    for _ in 0..styles {
        table.insert(r.u16()?, r.array::<16>()?);
    }
    let mut uris = HashMap::new();
    for _ in 0..links {
        let id = r.u16()?;
        match r.byte()? {
            1 => {
                r.u32()?;
            }
            2 => {
                r.string()?;
            }
            _ => return Err(BAD),
        }
        if let Some(uri) = safe_uri(r.string()?) {
            uris.insert(id, uri);
        }
    }
    // Grapheme suffixes follow the grid in row/column order. Walk the
    // packed rows twice so no allocation depends on the declared grid area.
    let mut grid = r;
    for _ in 0..rows {
        let width = (r.byte()? >> 4) & 3;
        let count = r.u16()?;
        if count > columns {
            return Err(BAD);
        }
        r.take(usize::from(count) << width)?;
    }
    let mut extras = r.u32()?;
    let mut last = [0; 16];
    out.push_str("\x1b[0m");
    for y in 0..rows {
        if out.len() > MAX {
            return Err(Error::TooLarge);
        }
        let continued = wrap.soft;
        if *lines > 0 && !continued {
            // Scrolling at the bottom uses the current background to
            // erase the next row. Its omitted cells have the default color.
            if last != [0; 16] {
                out.push_str("\x1b[0m");
                last = [0; 16];
            }
            out.push_str("\r\n")
        }
        *lines += 1;
        let flags = grid.byte()?;
        wrap.soft = flags & 1 != 0;
        let width = (flags >> 4) & 3;
        let count = grid.u16()?;
        let mut active = None;
        for x in 0..count {
            let word = match width {
                0 => u64::from(grid.byte()?) << 2,
                1 => u64::from(grid.u16()?) << 2,
                2 => u64::from(grid.u32()?),
                _ => grid.u64()?,
            };
            if (word >> 42) & 3 >= 2 {
                continue;
            }
            let uri = if word & (1 << 45) != 0 {
                uris.get(&((word >> 48) as u16)).copied()
            } else {
                None
            };
            if uri != active {
                if out.len() + 2100 > MAX {
                    return Err(Error::TooLarge);
                }
                link(out, uri);
                active = uri;
            }
            let id = (word >> 26) as u16;
            let mut style = if id == 0 {
                [0; 16]
            } else {
                *table.get(&id).ok_or(BAD)?
            };
            let content = ((word >> 2) & 0xffffff) as u32;
            let kind = word & 3;
            if kind >= 2 {
                let [a, b, c, _] = content.to_le_bytes();
                style[4..8].copy_from_slice(&[if kind == 2 { 1 } else { 2 }, a, b, c]);
            }
            if style != last {
                sgr(out, style);
                last = style;
            }
            let start = out.len();
            out.push(if kind >= 2 { ' ' } else { scalar(content) });
            if kind == 1 {
                if out.len() > MAX {
                    return Err(Error::TooLarge);
                }
                if extras == 0 || r.u16()? != y || r.u16()? != x {
                    return Err(BAD);
                }
                extras -= 1;
                for _ in 0..r.u16()? {
                    out.push(scalar(r.u32()?));
                }
            }
            let cell_width = if (word >> 42) & 3 == 1 { 2 } else { 1 };
            if wrap.pending_line == Some(*lines - 1) && columns - x == cell_width {
                wrap.margin = Some((x, style, out[start..].into(), uri.map(str::to_owned)));
            }
        }
        if active.is_some() {
            link(out, None);
        }
        if continued && count == 0 && !wrap.soft {
            // The first printable cell triggers the pending wrap. A hard
            // newline alone would consume the continuation's blank row.
            out.push_str("\x1b[0m \r\x1b[K");
            last = [0; 16];
        }
        if continued && !wrap.soft && count > 0 && count < columns {
            // A soft wrap can also have scrolled in a colored blank row.
            out.push_str("\x1b[0m\x1b[K");
            last = [0; 16];
        }
        if wrap.soft && count < columns {
            if last != [0; 16] {
                sgr(out, [0; 16]);
                last = [0; 16];
            }
            out.extend(std::iter::repeat_n(' ', usize::from(columns - count)));
        }
        if let Some(commands) = wrap.pins.remove(&(*lines - 1)) {
            out.push_str(&commands);
        }
    }
    if extras != 0 || !r.0.is_empty() {
        return Err(BAD);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(tag: u16, bytes: &[u8]) -> Vec<u8> {
        let mut out = tag.to_le_bytes().to_vec();
        out.extend((bytes.len() as u32).to_le_bytes());
        out.extend(crc32c::crc32c_append(crc32c::crc32c(&out), bytes).to_le_bytes());
        out.extend(bytes);
        out
    }
    fn fixture() -> Vec<u8> {
        let mut header = vec![0; 904];
        header[0] = 4;
        header[2] = 1;
        header[23] = 1;
        let mut screen = vec![0; 54];
        screen[2] = 1;
        let mut page = vec![0; 20];
        page[0] = 4;
        page[2] = 1;
        page.extend(b"\0\x04\0TEST\0\0\0\0");
        let mut data = b"GHOSTSNP\x01\0".to_vec();
        for (tag, payload) in [
            (1, &header[..]),
            (2, &screen),
            (3, &page),
            (500, b"extension"),
            (7, b"\x1b[3"),
            (5, b""),
            (6, b""),
        ] {
            data.extend(record(tag, payload));
        }
        data
    }
    #[test]
    fn only_safe_links_can_enter_replay() {
        assert_eq!(
            safe_uri(b"mailto:me@example.org?subject=hi"),
            Some("mailto:me@example.org?subject=hi")
        );
        assert_eq!(
            safe_uri(b"https://example.org/a"),
            Some("https://example.org/a")
        );
        for bad in [
            "file:///etc/passwd",
            "mailto:",
            "mailto://bad",
            "mailto:a@b%0D%0ACC:c@d",
            "https://bad@ok",
            "https://bad/\x1b]52;;",
            "https://bad/\u{202e}",
            "http:///",
            "http://x/\\danger",
        ] {
            assert_eq!(safe_uri(bad.as_bytes()), None);
        }
        assert!(safe_uri(format!("https://x/{}", "x".repeat(2048)).as_bytes()).is_none());
    }

    #[test]
    fn exact_boundary_and_continuation() {
        let mut data = fixture();
        let mut framer = Framer::default();
        for b in &data[..data.len() - 1] {
            assert!(framer.push(&[*b]).unwrap().is_none());
        }
        let mut tail = vec![data.pop().unwrap()];
        tail.extend(b"1mhi");
        let (bytes, rest) = framer.push(&tail).unwrap().unwrap();
        let snapshot = Snapshot::decode(&bytes).unwrap();
        assert!(snapshot.vt.windows(4).any(|w| w == b"TEST"));
        assert!(snapshot.vt.ends_with(b"\x1b[3"));
        assert_eq!(rest, b"1mhi");
    }
    #[test]
    fn rejects_truncation_crc_version_and_oversize() {
        let mut bytes = fixture();
        for i in 0..bytes.len() {
            assert!(Snapshot::decode(&bytes[..i]).is_err());
        }
        bytes[40] ^= 0x10;
        assert!(Snapshot::decode(&bytes).is_err());
        bytes[8] = 2;
        assert!(matches!(
            Snapshot::decode(&bytes),
            Err(Error::SnapshotVersion(2))
        ));
        bytes[8] = 1;
        bytes[12..16].fill(255);
        assert!(matches!(
            Framer::default().push(&bytes),
            Err(Error::TooLarge)
        ));
    }
}
