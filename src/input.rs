//! Decode the outer terminal once. Keep the physical key independent of its
//! associated text until either the UI or a pane has taken ownership.
mod parser;
pub use parser::{Outer, Parser};

use crate::backend::{Modes, Mouse};
use crossterm::event::{
    KeyCode::{self, *},
    KeyEvent, KeyEventKind as Kind, KeyEventState as State, KeyModifiers as Mod, MouseButton,
    MouseEvent,
    MouseEventKind::{
        Down as Press, Drag, Moved, ScrollDown, ScrollLeft, ScrollRight, ScrollUp, Up as Release,
    },
};

/// Numbers follow the Kitty keyboard protocol, including functional keys.
/// The modifier bit order is Kitty's (not Crossterm's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub number: u32,
    pub shifted: Option<char>,
    pub base: Option<char>,
    pub modifiers: u8,
    pub kind: Kind,
    pub text: String,
    pub enhanced: bool,
}

const KEYPAD: [KeyCode; 29] = [
    Char('0'),
    Char('1'),
    Char('2'),
    Char('3'),
    Char('4'),
    Char('5'),
    Char('6'),
    Char('7'),
    Char('8'),
    Char('9'),
    Char('.'),
    Char('/'),
    Char('*'),
    Char('-'),
    Char('+'),
    Enter,
    Char('='),
    Char(','),
    Left,
    Right,
    KeyCode::Up,
    KeyCode::Down,
    PageUp,
    PageDown,
    Home,
    End,
    Insert,
    Delete,
    KeypadBegin,
];
const FUNCTIONS: [KeyCode; 16] = [
    Insert,
    Delete,
    Left,
    Right,
    KeyCode::Up,
    KeyCode::Down,
    PageUp,
    PageDown,
    Home,
    End,
    CapsLock,
    ScrollLock,
    NumLock,
    PrintScreen,
    Pause,
    Menu,
];
const FN_TILDE: [u32; 12] = [11, 12, 13, 14, 15, 17, 18, 19, 20, 21, 23, 24];

fn number(code: KeyCode) -> u32 {
    match code {
        Esc => 27,
        Enter => 13,
        Tab | BackTab => 9,
        Backspace => 127,
        Char(c) => c as u32,
        F(n) => 57363 + u32::from(n),
        _ => FUNCTIONS
            .iter()
            .position(|&k| k == code)
            .map_or(0, |i| 57348 + i as u32),
    }
}
// These bit layouts differ only by the transposition of Alt and Ctrl.
fn modifiers(bits: u8) -> Mod {
    Mod::from_bits_retain(bits & 0x39 | ((bits & 2) << 1) | ((bits & 4) >> 1))
}
impl From<KeyEvent> for Key {
    fn from(k: KeyEvent) -> Self {
        let mut number = number(k.code);
        if k.state.contains(State::KEYPAD)
            && let Some(i) = KEYPAD.iter().position(|&code| code == k.code)
        {
            number = 57399 + i as u32;
        }
        let text = if let Char(c) = k.code
            && k.kind != Kind::Release
            && (k.modifiers - Mod::SHIFT).is_empty()
        {
            c.to_string()
        } else {
            String::new()
        };
        Self {
            number,
            shifted: None,
            base: None,
            modifiers: modifiers(k.modifiers.bits()).bits()
                | if k.code == BackTab { 1 } else { 0 }
                | (64 * u8::from(k.state.contains(State::CAPS_LOCK)))
                | (128 * u8::from(k.state.contains(State::NUM_LOCK))),
            kind: k.kind,
            text,
            enhanced: false,
        }
    }
}
fn shifted_base(c: char) -> char {
    const BASE: &str = r#"`1234567890-=[]\;',./"#;
    const SHIFT: &str = r#"~!@#$%^&*()_+{}|:"<>?"#;
    BASE.find(c)
        .map_or_else(|| c.to_ascii_uppercase(), |i| SHIFT.as_bytes()[i] as char)
}
impl Key {
    fn code(&self) -> KeyCode {
        match self.number {
            27 => Esc,
            13 => Enter,
            9 => Tab,
            127 => Backspace,
            n @ 57348..=57363 => FUNCTIONS[(n - 57348) as usize],
            n @ 57364..=57398 => F((n - 57363) as u8),
            n @ 57399..=57427 => KEYPAD[(n - 57399) as usize],
            57428..=57454 => Null,
            n => char::from_u32(n).map_or(Null, Char),
        }
    }
    pub fn modifier_only(&self) -> bool {
        matches!(self.number,57358..=57360|57441..=57454)
    }
    /// For non-Latin shortcuts use the physical base layout. Text editing
    /// instead uses the composed text, including AltGr and dead keys.
    pub fn ui(&self, shortcut: bool) -> KeyEvent {
        let mut code = self.code();
        if let Char(c) = code {
            let actual = self.text.chars().next().or(self.shifted).unwrap_or(c);
            let shift = self.modifiers & 1 != 0;
            let ch = if !shortcut {
                actual
            } else if self.enhanced && actual.is_ascii_alphabetic() {
                // Associated text already includes Caps Lock. Only physical
                // Shift selects the capital (potentially destructive) command.
                if shift {
                    actual.to_ascii_uppercase()
                } else {
                    actual.to_ascii_lowercase()
                }
            } else if !shift
                && !matches!(
                    actual,
                    '&' | '"' | '-' | '[' | ']' | '|' | '%' | '$' | '!' | ',' | '?'
                )
                && let Some(d @ '0'..='9') = self.base
                && "&é\"'(-è_çà"
                    .chars()
                    .nth((d.to_digit(10).unwrap() as usize + 9) % 10)
                    == Some(c)
            {
                // Only fall back to an AZERTY digit if its symbol has no command.
                d
            } else if let Some(base) = self.base
                && !actual.is_ascii()
                && !matches!(actual, '\u{00c0}'..='\u{024f}')
            {
                if shift { shifted_base(base) } else { base }
            } else if !self.enhanced
                && let Some(i) = "йцукенгшщзхъфывапролджэячсмитьбю"
                    .chars()
                    .position(|v| Some(v) == actual.to_lowercase().next())
            {
                // Legacy tmux has no Kitty base-key field. Map Russian
                // letters only in shortcut context, never when inserting.
                let base = "qwertyuiop[]asdfghjkl;'zxcvbnm,.".as_bytes()[i] as char;
                if actual.is_uppercase() {
                    shifted_base(base)
                } else {
                    base
                }
            } else {
                actual
            };
            code = Char(ch);
        }
        KeyEvent::new_with_kind(code, modifiers(self.modifiers), self.kind)
    }
    pub fn encode(&self, m: Modes) -> Vec<u8> {
        let flags = m.keyboard;
        let all = flags & 8 != 0;
        let disambiguate = all || flags & 1 != 0;
        let release = self.kind == Kind::Release;
        if (release && flags & 2 == 0) || (!all && self.modifier_only()) {
            return vec![];
        }
        let mods = self.modifiers & 63;
        let code = self.code();
        let keypad = matches!(self.number, 57399..=57427);
        let special = matches!(code, Enter | Tab | Backspace) && !keypad;
        if !all {
            if release && special {
                return vec![];
            }
            if !release && !self.text.is_empty() {
                return self.text.as_bytes().to_vec();
            }
            if !release
                && (special && mods == 0
                    || !disambiguate && matches!(code, Enter | Tab | Backspace | Esc) && mods < 8)
            {
                let mut bytes = Vec::new();
                if mods & 2 != 0 {
                    bytes.push(27)
                }
                match code {
                    Tab if mods & 1 != 0 => bytes.extend_from_slice(b"\x1b[Z"),
                    Backspace if mods & 4 != 0 => bytes.push(8),
                    _ => bytes.push(number(code) as u8),
                }
                return bytes;
            }
            if !release
                && !disambiguate
                && let Char(c) = code
                && mods <= 7
            {
                let base = if c.is_ascii() {
                    c
                } else {
                    self.base.unwrap_or(c)
                };
                if (mods == 3 && !self.shifted.unwrap_or(c).is_ascii() || mods == 5 || mods == 7)
                    && c != ' '
                {
                    return self.csi(flags, mods);
                }
                let value = if mods & 4 != 0 {
                    control(base)
                } else if mods & 1 != 0 {
                    self.shifted.unwrap_or_else(|| c.to_ascii_uppercase())
                } else {
                    base
                };
                return format!("{}{value}", if mods & 2 != 0 { "\x1b" } else { "" }).into_bytes();
            }
        }
        let report_mods = if disambiguate { self.modifiers } else { mods };
        let plain = report_mods == 0 && (!release && (self.kind != Kind::Repeat || flags & 2 == 0));
        if code == KeypadBegin || !(keypad && disambiguate) {
            let suffix = match code {
                KeypadBegin => 'E',
                KeyCode::Up => 'A',
                KeyCode::Down => 'B',
                Right => 'C',
                Left => 'D',
                Home => 'H',
                End => 'F',
                F(n @ 1..=4) if n != 3 || (!disambiguate && plain) => (b'P' + n - 1) as char,
                _ => '\0',
            };
            if suffix != '\0' {
                return if plain {
                    format!(
                        "\x1b{}{suffix}",
                        if !disambiguate && (m.application_cursor || matches!(code, F(_))) {
                            "O"
                        } else {
                            "["
                        }
                    )
                } else {
                    format!("\x1b[1;{}{suffix}", self.param(flags, report_mods))
                }
                .into_bytes();
            }
            let tilde = match code {
                Insert => 2,
                Delete => 3,
                PageUp => 5,
                PageDown => 6,
                Menu if !disambiguate => 29,
                F(n @ 1..=12) => FN_TILDE[usize::from(n) - 1],
                _ => 0,
            };
            if tilde > 0 {
                return if plain {
                    format!("\x1b[{tilde}~")
                } else {
                    format!("\x1b[{tilde};{}~", self.param(flags, report_mods))
                }
                .into_bytes();
            }
        }
        self.csi(flags, report_mods)
    }
    fn param(&self, flags: u8, mods: u8) -> String {
        let kind = match self.kind {
            Kind::Release => ":3",
            Kind::Repeat if flags & 2 != 0 => ":2",
            _ => "",
        };
        if mods == 0 && kind.is_empty() {
            String::new()
        } else {
            format!("{}{kind}", u16::from(mods) + 1)
        }
    }
    fn csi(&self, flags: u8, mods: u8) -> Vec<u8> {
        use std::fmt::Write;
        let mut out = format!("\x1b[{}", self.number);
        if flags & 4 != 0 {
            if self.shifted.is_some() || self.base.is_some() {
                out.push(':')
            }
            if let Some(c) = self.shifted {
                write!(out, "{}", c as u32).unwrap()
            }
            if let Some(c) = self.base {
                write!(out, ":{}", c as u32).unwrap()
            }
        }
        let param = self.param(flags, mods);
        let text = flags & 16 != 0 && !self.text.is_empty() && self.kind != Kind::Release;
        if !param.is_empty() || text {
            out.push(';');
            out.push_str(&param);
        }
        if text {
            for (i, c) in self.text.chars().enumerate() {
                write!(out, "{}{}", if i == 0 { ';' } else { ':' }, c as u32).unwrap();
            }
        }
        out.push('u');
        out.into_bytes()
    }
}
fn control(c: char) -> char {
    match c.to_ascii_uppercase() {
        '@' | ' ' | '2' => '\0',
        'A'..='_' => (c.to_ascii_uppercase() as u8 & 31) as char,
        '3' => '\x1b',
        '4' => '\x1c',
        '5' => '\x1d',
        '6' | '~' => '\x1e',
        '7' | '/' => '\x1f',
        '8' | '?' => '\x7f',
        _ => c,
    }
}
pub fn key(event: KeyEvent, mode: Modes) -> Vec<u8> {
    Key::from(event).encode(mode)
}
pub fn paste(s: &str, mode: Modes) -> Vec<u8> {
    if mode.bracketed_paste {
        format!("\x1b[200~{}\x1b[201~", s.replace(['\x1b', '\u{9b}'], "")).into_bytes()
    } else {
        s.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

/// Coordinates are one-based, relative to the pane content.
pub fn mouse(event: MouseEvent, x: u16, y: u16, m: Modes) -> Vec<u8> {
    if m.mouse == Mouse::Off {
        return vec![];
    }
    let mut b = match event.kind {
        ScrollUp => 64,
        ScrollDown => 65,
        ScrollLeft => 66,
        ScrollRight => 67,
        Moved if m.mouse == Mouse::Motion => 35,
        Drag(_) if m.mouse == Mouse::Click => return vec![],
        Press(button) | Release(button) | Drag(button) => {
            let n = match button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
            };
            if matches!(event.kind, Drag(_)) {
                n + 32
            } else if matches!(event.kind, Release(_)) && !m.sgr_mouse {
                3
            } else {
                n
            }
        }
        _ => return vec![],
    };
    if event.modifiers.contains(Mod::SHIFT) {
        b += 4
    }
    if event.modifiers.contains(Mod::ALT) {
        b += 8
    }
    if event.modifiers.contains(Mod::CONTROL) {
        b += 16
    }
    if m.sgr_mouse {
        let end = if matches!(event.kind, Release(_)) {
            'm'
        } else {
            'M'
        };
        format!("\x1b[<{b};{x};{y}{end}").into_bytes()
    } else {
        let mut bytes = vec![27, b'[', b'M', 32 + b];
        for v in [x, y] {
            if m.utf8_mouse && v <= 2015 {
                bytes.extend_from_slice(
                    char::from_u32(32 + u32::from(v))
                        .unwrap()
                        .encode_utf8(&mut [0; 4])
                        .as_bytes(),
                )
            } else if v <= 223 {
                bytes.push(32 + v as u8)
            } else {
                return vec![];
            }
        }
        bytes
    }
}
