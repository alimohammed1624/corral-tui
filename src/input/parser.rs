//! Incremental tty decoder. No OSC, APC or device replies are keystrokes.
//! Pasted text has a separate streaming path, never re-entering key parsing.
use super::*;
use crossterm::event::Event;
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Eq)]
pub enum Outer {
    Key(Key),
    Event(Event),
    PasteStart,
    Paste(String),
    PasteEnd,
    Palette(Vec<u8>),
    GraphicsSupported,
    KittyVersion,
}

#[derive(Default)]
enum State {
    #[default]
    Ground,
    Escape(Instant),
    Control(bool, Instant),
    Response(u8, Instant),
    X10(Instant),
    Utf8(bool),
    Paste(usize),
}

const END: &[u8] = b"\x1b[201~";
const PASTE_CHUNK: usize = 32768;
#[derive(Default)]
pub struct Parser {
    state: State,
    buf: Vec<u8>,
    awaiting_version: bool,
}

impl Parser {
    /// Only consider ESC P a DCS while waiting for the startup XTVERSION.
    pub fn expect_version(&mut self) {
        self.awaiting_version = true;
    }

    pub fn push(&mut self, bytes: &[u8], mut emit: impl FnMut(Outer)) {
        for &b in bytes {
            match self.state {
                State::Ground => self.start(b, false, &mut emit),
                State::Escape(_) => self.escape(b, &mut emit),
                State::Utf8(alt) => {
                    if b & 0xc0 != 0x80 {
                        self.buf.clear();
                        self.start(b, false, &mut emit);
                        continue;
                    }
                    self.buf.push(b);
                    match std::str::from_utf8(&self.buf) {
                        Ok(s) => emit(typed(s.chars().next().unwrap(), alt)),
                        Err(e) if e.error_len().is_none() => continue,
                        _ => {}
                    }
                    self.buf.clear();
                    self.state = State::Ground;
                }
                State::Response(intro, _) => {
                    // Reject non-matching prefixes immediately. ESC P in
                    // particular is a common pair of Vim commands.
                    let esc = self.buf.last() == Some(&27);
                    if esc && b != b'\\' {
                        self.buf.pop();
                        self.literal(intro, &mut emit);
                        self.escape(b, &mut emit);
                        continue;
                    }
                    if esc || b == 7 {
                        if esc {
                            self.buf.pop();
                        }
                        if intro == b'P' && self.buf.starts_with(b">|") {
                            self.awaiting_version = false;
                            if self.buf.starts_with(b">|kitty(") && self.buf.ends_with(b")") {
                                emit(Outer::KittyVersion);
                            }
                        } else if intro == b'_' && self.buf == b"Gi=4288711;OK" {
                            emit(Outer::GraphicsSupported);
                        } else if intro == b']' && self.buf.windows(4).any(|s| s == b"rgb:") {
                            emit(Outer::Palette(std::mem::take(&mut self.buf)));
                        } else if intro != b'_' || !self.buf.starts_with(b"Gi=") {
                            self.literal(intro, &mut emit);
                            if esc {
                                emit(legacy(b'\\', true))
                            } else {
                                emit(legacy(7, false))
                            }
                        }
                        self.buf.clear();
                        self.state = State::Ground;
                    } else if b == 27 {
                        self.buf.push(b);
                    } else if !b.is_ascii_graphic() && b != b' ' || self.buf.len() >= 128 {
                        self.literal(intro, &mut emit);
                        self.start(b, false, &mut emit);
                    } else {
                        self.buf.push(b);
                        let expected: &[&[u8]] = if intro == b']' {
                            &[b"4;", b"10;", b"11;", b"12;"]
                        } else if intro == b'P' {
                            &[b">|"]
                        } else {
                            &[b"Gi="]
                        };
                        if !expected
                            .iter()
                            .any(|s| s.starts_with(&self.buf) || self.buf.starts_with(s))
                        {
                            self.literal(intro, &mut emit);
                        }
                    }
                }
                State::Control(ss3, _) => {
                    let intro = if ss3 { b'O' } else { b'[' };
                    if (64..=126).contains(&b) {
                        self.state = State::Ground;
                        if !ss3 && b == b'c' && self.buf.starts_with(b"?") {
                            self.awaiting_version = false;
                        }
                        if !ss3 && b == b'~' && self.buf == b"200" {
                            self.state = State::Paste(0);
                            emit(Outer::PasteStart);
                        } else if !ss3 && b == b'M' && self.buf.is_empty() {
                            self.state = State::X10(Instant::now());
                        } else if let Some(e) = control_event(&self.buf, b, ss3) {
                            emit(e)
                        } else if !(!ss3
                            && (matches!(b, b'u' | b'c') && self.buf.starts_with(b"?")
                                || b == b'R' && self.buf.contains(&b';')
                                || matches!(b, b'M' | b'm') && self.buf.starts_with(b"<")
                                || b == b'u' && !self.buf.is_empty()))
                        {
                            self.buf.push(b);
                            self.literal(intro, &mut emit);
                        }
                        self.buf.clear();
                    } else if self.buf.len() >= 4096 || !(32..=63).contains(&b) {
                        self.literal(intro, &mut emit);
                        self.start(b, false, &mut emit);
                    } else {
                        self.buf.push(b)
                    }
                }
                State::X10(_) => {
                    if b < 32 {
                        self.literal(b'[', &mut emit);
                        self.start(b, false, &mut emit);
                        continue;
                    }
                    self.buf.push(b);
                    if let [code, x, y] = *self.buf.as_slice() {
                        if let Some(e) = pointer(
                            code.saturating_sub(32),
                            x.saturating_sub(32).into(),
                            y.saturating_sub(32).into(),
                            false,
                        ) {
                            emit(e)
                        }
                        self.buf.clear();
                        self.state = State::Ground;
                    }
                }
                State::Paste(mut matched) => {
                    if b != END[matched] {
                        self.buf.extend_from_slice(&END[..matched]);
                        matched = 0;
                    }
                    if b == END[matched] {
                        matched += 1
                    } else {
                        self.buf.push(b)
                    }
                    if matched == END.len() {
                        self.flush_paste(true, &mut emit);
                        emit(Outer::PasteEnd);
                        self.state = State::Ground;
                    } else {
                        if self.buf.len() >= PASTE_CHUNK {
                            self.flush_paste(false, &mut emit)
                        }
                        self.state = State::Paste(matched);
                    }
                }
            }
        }
    }
    fn flush_paste(&mut self, end: bool, emit: &mut impl FnMut(Outer)) {
        let mut n = self.buf.len();
        if !end {
            if let Err(e) = std::str::from_utf8(&self.buf)
                && e.error_len().is_none()
            {
                n = e.valid_up_to()
            }
            if self.buf[..n].ends_with(b"\r") {
                n -= 1
            }
        }
        if n > 0 {
            emit(Outer::Paste(
                String::from_utf8_lossy(&self.buf[..n]).into_owned(),
            ));
            self.buf.drain(..n);
        }
    }
    fn escape(&mut self, b: u8, emit: &mut impl FnMut(Outer)) {
        match b {
            b'[' | b'O' => self.state = State::Control(b == b'O', Instant::now()),
            b'P' if self.awaiting_version => self.state = State::Response(b, Instant::now()),
            b'_' | b']' => self.state = State::Response(b, Instant::now()),
            27 => {
                emit(legacy(27, false));
                self.state = State::Escape(Instant::now())
            }
            _ => self.start(b, true, emit),
        }
    }
    fn start(&mut self, b: u8, alt: bool, emit: &mut impl FnMut(Outer)) {
        self.state = match b {
            27 => State::Escape(Instant::now()),
            0..=127 => {
                emit(legacy(b, alt));
                State::Ground
            }
            194..=244 => {
                self.buf.push(b);
                State::Utf8(alt)
            }
            _ => State::Ground,
        }
    }
    fn literal(&mut self, intro: u8, emit: &mut impl FnMut(Outer)) {
        emit(legacy(intro, true));
        if matches!(self.state, State::X10(_)) {
            emit(legacy(b'M', false));
        }
        for b in self.buf.drain(..) {
            emit(legacy(b, false));
        }
        self.state = State::Ground;
    }
    /// On legacy ttys an Alt key or a rapid Escape and another key can
    /// share a prefix with a reply. Never hold a partial candidate forever.
    pub fn expire(&mut self, mut emit: impl FnMut(Outer)) {
        let (intro, at) = match self.state {
            State::Escape(at) if at.elapsed() >= Duration::from_millis(35) => {
                self.state = State::Ground;
                emit(legacy(27, false));
                return;
            }
            State::Response(intro, at) => (intro, at),
            State::Control(ss3, at) => (if ss3 { b'O' } else { b'[' }, at),
            State::X10(at) => (b'[', at),
            _ => return,
        };
        if at.elapsed() >= Duration::from_millis(100) {
            self.literal(intro, &mut emit);
        }
    }
}

fn typed(c: char, alt: bool) -> Outer {
    Outer::Key(KeyEvent::new(Char(c), if alt { Mod::ALT } else { Mod::NONE }).into())
}
fn legacy(b: u8, alt: bool) -> Outer {
    let mut mods = if alt { Mod::ALT } else { Mod::NONE };
    let code = match b {
        27 => Esc,
        13 => Enter,
        9 => Tab,
        127 => Backspace,
        0..=31 => {
            mods |= Mod::CONTROL;
            Char(match b {
                0 => ' ',
                1..=26 => (96 + b) as char,
                _ => (64 + b) as char,
            })
        }
        _ => Char(b as char),
    };
    Outer::Key(KeyEvent::new(code, mods).into())
}

fn pointer(b: u8, x: u16, y: u16, up: bool) -> Option<Outer> {
    let button = match b & 3 {
        0 => MouseButton::Left,
        1 => MouseButton::Middle,
        _ => MouseButton::Right,
    };
    let kind = match b & 0xe3 {
        0..=2 if !up => Press(button),
        0..=3 => Release(button),
        32..=34 => Drag(button),
        35 => Moved,
        64 => ScrollUp,
        65 => ScrollDown,
        66 => ScrollLeft,
        67 => ScrollRight,
        _ => return None,
    };
    Some(Outer::Event(Event::Mouse(MouseEvent {
        kind,
        column: x.checked_sub(1)?,
        row: y.checked_sub(1)?,
        modifiers: modifiers((b >> 2) & 7),
    })))
}

fn control_event(buf: &[u8], suffix: u8, ss3: bool) -> Option<Outer> {
    let s = std::str::from_utf8(buf).ok()?;
    if let Some(p) = s.strip_prefix('<')
        && matches!(suffix, b'M' | b'm')
    {
        let mut p = p.split(';');
        return pointer(
            p.next()?.parse().ok()?,
            p.next()?.parse().ok()?,
            p.next()?.parse().ok()?,
            suffix == b'm',
        );
    }
    if !ss3 && s.is_empty() {
        match suffix {
            b'I' => return Some(Outer::Event(Event::FocusGained)),
            b'O' => return Some(Outer::Event(Event::FocusLost)),
            _ => {}
        }
    }
    let mut fields = s.split(';');
    let mut codes = fields.next()?.split(':');
    let mut props = fields.next().unwrap_or_default().split(':');
    let num = |s: &str| {
        if s.is_empty() {
            Some(1u32)
        } else {
            s.parse().ok()
        }
    };
    let n = num(codes.next()?)?;
    let mut mods = u8::try_from(num(props.next()?)?.checked_sub(1)?).ok()?;
    let kind = match props.next().unwrap_or("1") {
        "1" => Kind::Press,
        "2" => Kind::Repeat,
        "3" => Kind::Release,
        _ => return None,
    };
    let scalar = |p: &str| char::from_u32(p.parse().ok()?);
    let mut alternate = || match codes.next() {
        None | Some("") => Some(None),
        Some(p) => scalar(p).map(Some),
    };
    let shifted = alternate()?;
    let base = alternate()?;
    if props.next().is_some() || codes.next().is_some() {
        return None;
    }
    let mut text = String::new();
    if let Some(t) = fields.next()
        && !t.is_empty()
    {
        for p in t.split(':') {
            text.push(scalar(p)?)
        }
    }
    if fields.next().is_some() {
        return None;
    }
    if ss3 && !matches!(suffix, b'A'..=b'F' | b'H' | b'P'..=b'S' | b'p'..=b'y' | b'M') {
        return None;
    }
    let number = match suffix {
        b'u' if !s.is_empty() && char::from_u32(n).is_some() => n,
        b'A' => 57352,
        b'B' => 57353,
        b'C' => 57351,
        b'D' => 57350,
        b'H' => 57356,
        b'F' => 57357,
        b'R' if !ss3 => return None, // cursor position report
        b'P'..=b'S' if n == 1 => 57364 + u32::from(suffix - b'P'),
        b'Z' => {
            mods |= 1;
            9
        }
        b'E' => 57427,
        b'~' => match n {
            1 | 7 => 57356,
            2 => 57348,
            3 => 57349,
            4 | 8 => 57357,
            5 => 57354,
            6 => 57355,
            29 => 57363,
            // xterm modifyOtherKeys
            27 => text.chars().next()? as u32,
            _ => 57364 + FN_TILDE.iter().position(|&v| v == n)? as u32,
        },
        b'p'..=b'y' if ss3 => 57399 + u32::from(suffix - b'p'),
        b'M' if ss3 => 57414,
        _ => return None,
    };
    if suffix == b'~' && n == 27 {
        text.clear()
    }
    Some(Outer::Key(Key {
        number,
        shifted,
        base,
        modifiers: mods,
        kind,
        text,
        enhanced: suffix == b'u' || s.contains(':'),
    }))
}
