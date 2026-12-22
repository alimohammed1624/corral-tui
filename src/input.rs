use crate::backend::{Modes, Mouse};
use crossterm::event::{
    KeyCode::{self, *},
    KeyEvent, KeyEventKind, KeyEventState as State, KeyModifiers as Mod, MouseButton, MouseEvent,
    MouseEventKind::{
        Down as Press, Drag, Moved, ScrollDown, ScrollLeft, ScrollRight, ScrollUp, Up as Release,
    },
};

pub fn key(event: KeyEvent, m: Modes) -> Vec<u8> {
    let flags = m.keyboard;
    let release = event.kind == KeyEventKind::Release;
    if release && flags & 2 == 0 {
        return vec![];
    }
    let mods = event.modifiers;
    let alt = mods.contains(Mod::ALT);
    let ctrl = mods.contains(Mod::CONTROL);
    let shift = mods.contains(Mod::SHIFT);
    let n = 1
        + u16::from(shift)
        + 2 * u16::from(alt)
        + 4 * u16::from(ctrl)
        + 8 * u16::from(mods.contains(Mod::SUPER))
        + 16 * u16::from(mods.contains(Mod::HYPER))
        + 32 * u16::from(mods.contains(Mod::META));
    let kind = match event.kind {
        KeyEventKind::Press => "",
        KeyEventKind::Repeat if flags & 2 != 0 => ":2",
        KeyEventKind::Repeat => "",
        KeyEventKind::Release => ":3",
    };
    let locks = 64 * u16::from(event.state.contains(State::CAPS_LOCK))
        + 128 * u16::from(event.state.contains(State::NUM_LOCK));
    let param = format!("{}{kind}", if flags == 0 { n } else { n + locks });
    let modified = n > 1 || !kind.is_empty();
    let all = flags & 8 != 0;
    let disambiguate = flags & 1 != 0;
    let keypad = if flags != 0 && event.state.contains(State::KEYPAD) {
        match event.code {
            Char(c @ '0'..='9') => Some(57399 + c as u32 - '0' as u32),
            code => [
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
                Up,
                Down,
                PageUp,
                PageDown,
                Home,
                End,
                Insert,
                Delete,
                KeypadBegin,
            ]
            .iter()
            .position(|k| *k == code)
            .map(|n| 57409 + n as u32),
        }
    } else {
        None
    };
    let special = keypad.or(match event.code {
        Char(c) if all || (disambiguate && !(mods - Mod::SHIFT).is_empty()) => {
            Some(c.to_ascii_lowercase() as u32)
        }
        Esc if all || disambiguate => Some(27),
        Enter if all || disambiguate && n > 1 => Some(13),
        Tab | BackTab if all || disambiguate && n > 1 => Some(9),
        Backspace if all || disambiguate && n > 1 => Some(127),
        F(f @ 13..=35) if flags != 0 => Some(57363 + u32::from(f)),
        CapsLock if all => Some(57358),
        ScrollLock if all => Some(57359),
        NumLock if all => Some(57360),
        PrintScreen if all => Some(57361),
        Pause if all => Some(57362),
        Menu if all => Some(57363),
        _ => None,
    });
    if let Some(code) = special {
        let text = if let Char(c) = event.code
            && flags & 16 != 0
            && !release
            && !ctrl
            && !alt
        {
            format!(";{}", c as u32)
        } else {
            String::new()
        };
        let shifted = if let Char(c) = event.code
            && shift
            && flags & 4 != 0
            && c as u32 != code
        {
            format!(":{}", c as u32)
        } else {
            String::new()
        };
        let extra = if modified || locks != 0 || !text.is_empty() {
            format!(";{param}{text}")
        } else {
            String::new()
        };
        return format!("\x1b[{code}{shifted}{extra}u").into_bytes();
    }
    let literal = match event.code {
        Char(c) if ctrl => match c.to_ascii_uppercase() {
            '@' | ' ' | '2' => Some('\0'),
            'A'..='_' => Some((c.to_ascii_uppercase() as u8 & 31) as char),
            '3' => Some('\x1b'),
            '4' => Some('\x1c'),
            '5' => Some('\x1d'),
            '6' => Some('\x1e'),
            '7' | '/' => Some('\x1f'),
            '8' | '?' => Some('\x7f'),
            _ => Some(c),
        },
        Char(c) => Some(c),
        Enter => Some('\r'),
        Tab => Some('\t'),
        Backspace => Some(if ctrl { '\x08' } else { '\x7f' }),
        Esc => Some('\x1b'),
        Null => Some('\0'),
        _ => None,
    };
    if let Some(c) = literal {
        if release {
            return vec![];
        }
        return format!("{}{c}", if alt { "\x1b" } else { "" }).into_bytes();
    }
    let suffix = match event.code {
        KeyCode::Up => 'A',
        KeyCode::Down => 'B',
        Right => 'C',
        Left => 'D',
        Home => 'H',
        End => 'F',
        BackTab => 'Z',
        F(f @ 1..=4) => (b'P' + f - 1) as char,
        _ => {
            let code = match event.code {
                Insert => 2,
                Delete => 3,
                PageUp => 5,
                PageDown => 6,
                F(f @ 5..=20) => [
                    15, 17, 18, 19, 20, 21, 23, 24, 25, 26, 28, 29, 31, 32, 33, 34,
                ][(f - 5) as usize],
                _ => return vec![],
            };
            return if modified {
                format!("\x1b[{code};{param}~")
            } else {
                format!("\x1b[{code}~")
            }
            .into_bytes();
        }
    };
    if event.code == BackTab && n <= 2 {
        return b"\x1b[Z".to_vec();
    }
    if modified {
        format!("\x1b[1;{param}{suffix}")
    } else if m.application_cursor || matches!(event.code, F(_)) {
        format!("\x1bO{suffix}")
    } else {
        format!("\x1b[{suffix}")
    }
    .into_bytes()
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
