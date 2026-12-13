//! Translate key presses into the byte sequences a remote terminal expects
//! (xterm conventions, the same ones PuTTY sends by default).
//!
//! Kept free of I/O so the GUI terminal in Phase 2 can reuse it.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Bytes to send for a key press, or `None` for keys with no terminal meaning.
pub fn key_to_bytes(key: KeyEvent) -> Option<Vec<u8>> {
    let mods = key.modifiers;
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    let alt = mods.contains(KeyModifiers::ALT);

    let mut out = match key.code {
        KeyCode::Char(c) if ctrl => vec![control_byte(c)?],
        KeyCode::Char(c) => c.to_string().into_bytes(),
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Esc => vec![0x1b],

        KeyCode::Up => cursor_key(b'A', mods),
        KeyCode::Down => cursor_key(b'B', mods),
        KeyCode::Right => cursor_key(b'C', mods),
        KeyCode::Left => cursor_key(b'D', mods),
        KeyCode::Home => cursor_key(b'H', mods),
        KeyCode::End => cursor_key(b'F', mods),

        KeyCode::Insert => tilde_key(2, mods),
        KeyCode::Delete => tilde_key(3, mods),
        KeyCode::PageUp => tilde_key(5, mods),
        KeyCode::PageDown => tilde_key(6, mods),

        KeyCode::F(n) => function_key(n, mods)?,
        _ => return None,
    };

    // Alt+key is sent as ESC followed by the key ("meta sends escape").
    // Keys that already start with ESC carry Alt in their modifier parameter.
    if alt && out.first() != Some(&0x1b) {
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
fn modifier_param(mods: KeyModifiers) -> u8 {
    1 + mods.contains(KeyModifiers::SHIFT) as u8
        + 2 * mods.contains(KeyModifiers::ALT) as u8
        + 4 * mods.contains(KeyModifiers::CONTROL) as u8
}

/// Arrows, Home, End: `ESC [ A`, or `ESC [ 1 ; m A` with modifiers.
fn cursor_key(letter: u8, mods: KeyModifiers) -> Vec<u8> {
    match modifier_param(mods) {
        1 => vec![0x1b, b'[', letter],
        m => format!("\x1b[1;{m}{}", letter as char).into_bytes(),
    }
}

/// Insert, Delete, PageUp, PageDown: `ESC [ n ~`, or `ESC [ n ; m ~`.
fn tilde_key(n: u8, mods: KeyModifiers) -> Vec<u8> {
    match modifier_param(mods) {
        1 => format!("\x1b[{n}~").into_bytes(),
        m => format!("\x1b[{n};{m}~").into_bytes(),
    }
}

/// F1-F4 use SS3 (`ESC O P`..`S`); F5-F12 use `ESC [ n ~`.
fn function_key(n: u8, mods: KeyModifiers) -> Option<Vec<u8>> {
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

    fn key(code: KeyCode, mods: KeyModifiers) -> Vec<u8> {
        key_to_bytes(KeyEvent::new(code, mods)).unwrap()
    }

    #[test]
    fn plain_and_control_characters() {
        assert_eq!(key(KeyCode::Char('a'), KeyModifiers::NONE), b"a");
        assert_eq!(key(KeyCode::Char('é'), KeyModifiers::NONE), "é".as_bytes());
        assert_eq!(key(KeyCode::Char('c'), KeyModifiers::CONTROL), [0x03]);
        assert_eq!(key(KeyCode::Char('C'), KeyModifiers::CONTROL), [0x03]);
        assert_eq!(key(KeyCode::Char(' '), KeyModifiers::CONTROL), [0x00]);
        assert_eq!(key(KeyCode::Enter, KeyModifiers::NONE), b"\r");
        assert_eq!(key(KeyCode::Backspace, KeyModifiers::NONE), [0x7f]);
    }

    #[test]
    fn alt_prefixes_escape() {
        assert_eq!(key(KeyCode::Char('b'), KeyModifiers::ALT), b"\x1bb");
        assert_eq!(
            key(KeyCode::Char('x'), KeyModifiers::ALT | KeyModifiers::CONTROL),
            [0x1b, 0x18]
        );
    }

    #[test]
    fn cursor_and_editing_keys() {
        assert_eq!(key(KeyCode::Up, KeyModifiers::NONE), b"\x1b[A");
        assert_eq!(key(KeyCode::Left, KeyModifiers::CONTROL), b"\x1b[1;5D");
        assert_eq!(key(KeyCode::Right, KeyModifiers::ALT), b"\x1b[1;3C");
        assert_eq!(key(KeyCode::Delete, KeyModifiers::NONE), b"\x1b[3~");
        assert_eq!(key(KeyCode::PageUp, KeyModifiers::SHIFT), b"\x1b[5;2~");
        assert_eq!(key(KeyCode::BackTab, KeyModifiers::SHIFT), b"\x1b[Z");
    }

    #[test]
    fn function_keys() {
        assert_eq!(key(KeyCode::F(1), KeyModifiers::NONE), b"\x1bOP");
        assert_eq!(key(KeyCode::F(4), KeyModifiers::SHIFT), b"\x1b[1;2S");
        assert_eq!(key(KeyCode::F(5), KeyModifiers::NONE), b"\x1b[15~");
        assert_eq!(key(KeyCode::F(12), KeyModifiers::NONE), b"\x1b[24~");
        assert!(key_to_bytes(KeyEvent::new(KeyCode::F(13), KeyModifiers::NONE)).is_none());
    }
}
