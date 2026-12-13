//! Translate key presses into the byte sequences a remote terminal expects
//! (xterm conventions, the same ones PuTTY sends by default).
//!
//! This module has its own small key type so it works with any UI toolkit:
//! the console client converts crossterm events into it, the GUI converts
//! egui events.

/// A key, independent of the UI toolkit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Insert,
    Delete,
    PageUp,
    PageDown,
    /// Function key F1..F12.
    F(u8),
}

/// Modifier keys held during a key press.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl Mods {
    pub const NONE: Mods = Mods {
        shift: false,
        ctrl: false,
        alt: false,
    };
}

/// Bytes to send for a key press, or `None` for keys with no terminal meaning.
///
/// `app_cursor` is the terminal's "application cursor keys" mode (DECCKM),
/// which full-screen programs such as vim turn on; arrows then use `ESC O`.
pub fn encode(key: Key, mods: Mods, app_cursor: bool) -> Option<Vec<u8>> {
    let mut out = match key {
        Key::Char(c) if mods.ctrl => vec![control_byte(c)?],
        Key::Char(c) => c.to_string().into_bytes(),
        Key::Enter => vec![b'\r'],
        Key::Tab if mods.shift => b"\x1b[Z".to_vec(),
        Key::Tab => vec![b'\t'],
        Key::Backspace => vec![0x7f],
        Key::Escape => vec![0x1b],

        Key::Up => cursor_key(b'A', mods, app_cursor),
        Key::Down => cursor_key(b'B', mods, app_cursor),
        Key::Right => cursor_key(b'C', mods, app_cursor),
        Key::Left => cursor_key(b'D', mods, app_cursor),
        Key::Home => cursor_key(b'H', mods, app_cursor),
        Key::End => cursor_key(b'F', mods, app_cursor),

        Key::Insert => tilde_key(2, mods),
        Key::Delete => tilde_key(3, mods),
        Key::PageUp => tilde_key(5, mods),
        Key::PageDown => tilde_key(6, mods),

        Key::F(n) => function_key(n, mods)?,
    };

    // Alt+key is sent as ESC followed by the key ("meta sends escape").
    // Keys that already start with ESC carry Alt in their modifier parameter.
    if mods.alt && out.first() != Some(&0x1b) {
        out.insert(0, 0x1b);
    }
    Some(out)
}

/// Ctrl+letter and the classic Ctrl+symbol combinations.
fn control_byte(c: char) -> Option<u8> {
    Some(match c {
        'a'..='z' => c as u8 - b'a' + 1,
        'A'..='Z' => c as u8 - b'A' + 1,
        ' ' | '@' | '2' => 0x00,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '/' | '7' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    })
}

/// xterm modifier parameter: 1 + Shift(1) + Alt(2) + Ctrl(4). 1 means none.
fn modifier_param(mods: Mods) -> u8 {
    1 + mods.shift as u8 + 2 * mods.alt as u8 + 4 * mods.ctrl as u8
}

/// Arrows, Home, End: `ESC [ A` (or `ESC O A` in application mode),
/// or `ESC [ 1 ; m A` with modifiers.
fn cursor_key(letter: u8, mods: Mods, app_cursor: bool) -> Vec<u8> {
    match modifier_param(mods) {
        1 if app_cursor => vec![0x1b, b'O', letter],
        1 => vec![0x1b, b'[', letter],
        m => format!("\x1b[1;{m}{}", letter as char).into_bytes(),
    }
}

/// Insert, Delete, PageUp, PageDown: `ESC [ n ~`, or `ESC [ n ; m ~`.
fn tilde_key(n: u8, mods: Mods) -> Vec<u8> {
    match modifier_param(mods) {
        1 => format!("\x1b[{n}~").into_bytes(),
        m => format!("\x1b[{n};{m}~").into_bytes(),
    }
}

/// F1-F4 use SS3 (`ESC O P`..`S`); F5-F12 use `ESC [ n ~`.
fn function_key(n: u8, mods: Mods) -> Option<Vec<u8>> {
    let m = modifier_param(mods);
    if (1..=4).contains(&n) {
        let letter = (b'P' + n - 1) as char;
        return Some(match m {
            1 => format!("\x1bO{letter}").into_bytes(),
            m => format!("\x1b[1;{m}{letter}").into_bytes(),
        });
    }
    let code = match n {
        5 => 15,
        6 => 17,
        7 => 18,
        8 => 19,
        9 => 20,
        10 => 21,
        11 => 23,
        12 => 24,
        _ => return None,
    };
    Some(tilde_key(code, mods))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTRL: Mods = Mods {
        ctrl: true,
        ..Mods::NONE
    };
    const ALT: Mods = Mods {
        alt: true,
        ..Mods::NONE
    };
    const SHIFT: Mods = Mods {
        shift: true,
        ..Mods::NONE
    };

    fn key(k: Key, mods: Mods) -> Vec<u8> {
        encode(k, mods, false).unwrap()
    }

    #[test]
    fn plain_and_control_characters() {
        assert_eq!(key(Key::Char('a'), Mods::NONE), b"a");
        assert_eq!(key(Key::Char('é'), Mods::NONE), "é".as_bytes());
        assert_eq!(key(Key::Char('c'), CTRL), [0x03]);
        assert_eq!(key(Key::Char('C'), CTRL), [0x03]);
        assert_eq!(key(Key::Char(' '), CTRL), [0x00]);
        assert_eq!(key(Key::Enter, Mods::NONE), b"\r");
        assert_eq!(key(Key::Backspace, Mods::NONE), [0x7f]);
        assert_eq!(key(Key::Tab, SHIFT), b"\x1b[Z");
    }

    #[test]
    fn alt_prefixes_escape() {
        assert_eq!(key(Key::Char('b'), ALT), b"\x1bb");
        let ctrl_alt = Mods {
            ctrl: true,
            alt: true,
            ..Mods::NONE
        };
        assert_eq!(key(Key::Char('x'), ctrl_alt), [0x1b, 0x18]);
    }

    #[test]
    fn cursor_and_editing_keys() {
        assert_eq!(key(Key::Up, Mods::NONE), b"\x1b[A");
        assert_eq!(key(Key::Left, CTRL), b"\x1b[1;5D");
        assert_eq!(key(Key::Right, ALT), b"\x1b[1;3C");
        assert_eq!(key(Key::Delete, Mods::NONE), b"\x1b[3~");
        assert_eq!(key(Key::PageUp, SHIFT), b"\x1b[5;2~");
    }

    #[test]
    fn application_cursor_mode() {
        assert_eq!(encode(Key::Up, Mods::NONE, true).unwrap(), b"\x1bOA");
        assert_eq!(encode(Key::Home, Mods::NONE, true).unwrap(), b"\x1bOH");
        // Modified keys keep the CSI form in either mode.
        assert_eq!(encode(Key::Up, CTRL, true).unwrap(), b"\x1b[1;5A");
    }

    #[test]
    fn function_keys() {
        assert_eq!(key(Key::F(1), Mods::NONE), b"\x1bOP");
        assert_eq!(key(Key::F(4), SHIFT), b"\x1b[1;2S");
        assert_eq!(key(Key::F(5), Mods::NONE), b"\x1b[15~");
        assert_eq!(key(Key::F(12), Mods::NONE), b"\x1b[24~");
        assert!(encode(Key::F(13), Mods::NONE, false).is_none());
    }
}
