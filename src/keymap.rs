//! Map terminal key identities (unicode codepoints / kitty functional key
//! codes) to Linux evdev keycodes, assuming a US PC-105 layout on the
//! compositor side.

use crate::parser::keys as k;

/// Linux input event codes we need.
pub mod evdev {
    pub const KEY_ESC: u32 = 1;
    pub const KEY_BACKSPACE: u32 = 14;
    pub const KEY_TAB: u32 = 15;
    pub const KEY_ENTER: u32 = 28;
    pub const KEY_LEFTCTRL: u32 = 29;
    pub const KEY_LEFTSHIFT: u32 = 42;
    pub const KEY_RIGHTSHIFT: u32 = 54;
    pub const KEY_LEFTALT: u32 = 56;
    pub const KEY_SPACE: u32 = 57;
    pub const KEY_CAPSLOCK: u32 = 58;
    pub const KEY_RIGHTCTRL: u32 = 97;
    pub const KEY_RIGHTALT: u32 = 100;
    pub const KEY_LEFTMETA: u32 = 125;
    pub const KEY_RIGHTMETA: u32 = 126;

    pub const BTN_LEFT: u32 = 0x110;
    pub const BTN_RIGHT: u32 = 0x111;
    pub const BTN_MIDDLE: u32 = 0x112;
    pub const BTN_SIDE: u32 = 0x113;
}

/// Result of mapping a key: the evdev code and whether Shift must be held to
/// produce the reported character (only relevant for legacy input).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapped {
    pub evdev: u32,
    pub shift: bool,
}

const fn m(evdev: u32) -> Option<Mapped> {
    Some(Mapped { evdev, shift: false })
}
const fn s(evdev: u32) -> Option<Mapped> {
    Some(Mapped { evdev, shift: true })
}

/// Map a codepoint as typed on a US keyboard.
fn map_char(c: u32) -> Option<Mapped> {
    let ch = char::from_u32(c)?;
    match ch {
        'a'..='z' => {
            const LETTERS: [u32; 26] = [
                30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20,
                22, 47, 17, 45, 21, 44,
            ];
            m(LETTERS[(ch as u8 - b'a') as usize])
        }
        'A'..='Z' => map_char(ch.to_ascii_lowercase() as u32).map(|x| Mapped { shift: true, ..x }),
        '1'..='9' => m(2 + (ch as u32 - '1' as u32)),
        '0' => m(11),
        ' ' => m(evdev::KEY_SPACE),
        '-' => m(12),
        '=' => m(13),
        '[' => m(26),
        ']' => m(27),
        ';' => m(39),
        '\'' => m(40),
        '`' => m(41),
        '\\' => m(43),
        ',' => m(51),
        '.' => m(52),
        '/' => m(53),
        '!' => s(2),
        '@' => s(3),
        '#' => s(4),
        '$' => s(5),
        '%' => s(6),
        '^' => s(7),
        '&' => s(8),
        '*' => s(9),
        '(' => s(10),
        ')' => s(11),
        '_' => s(12),
        '+' => s(13),
        '{' => s(26),
        '}' => s(27),
        ':' => s(39),
        '"' => s(40),
        '~' => s(41),
        '|' => s(43),
        '<' => s(51),
        '>' => s(52),
        '?' => s(53),
        _ => None,
    }
}

fn map_functional(c: u32) -> Option<Mapped> {
    Some(Mapped {
        evdev: match c {
            k::ESCAPE => evdev::KEY_ESC,
            k::ENTER => evdev::KEY_ENTER,
            k::TAB => evdev::KEY_TAB,
            k::BACKSPACE => evdev::KEY_BACKSPACE,
            k::INSERT => 110,
            k::DELETE => 111,
            k::LEFT => 105,
            k::RIGHT => 106,
            k::UP => 103,
            k::DOWN => 108,
            k::PAGE_UP => 104,
            k::PAGE_DOWN => 109,
            k::HOME => 102,
            k::END => 107,
            k::CAPS_LOCK => evdev::KEY_CAPSLOCK,
            k::SCROLL_LOCK => 70,
            k::NUM_LOCK => 69,
            k::PRINT_SCREEN => 99,
            k::PAUSE => 119,
            k::MENU => 127,
            f if (k::F1..k::F1 + 10).contains(&f) => 59 + (f - k::F1),
            f if f == k::F1 + 10 => 87,
            f if f == k::F1 + 11 => 88,
            f if (k::F1 + 12..k::F1 + 24).contains(&f) => 183 + (f - k::F1 - 12),
            f if (k::KP_0..k::KP_0 + 10).contains(&f) => {
                [82, 79, 80, 81, 75, 76, 77, 71, 72, 73][(f - k::KP_0) as usize]
            }
            k::KP_DECIMAL => 83,
            k::KP_DIVIDE => 98,
            k::KP_MULTIPLY => 55,
            k::KP_SUBTRACT => 74,
            k::KP_ADD => 78,
            k::KP_ENTER => 96,
            k::KP_EQUAL => 117,
            k::KP_SEPARATOR => 121,
            k::KP_LEFT => 75,
            k::KP_RIGHT => 77,
            k::KP_UP => 72,
            k::KP_DOWN => 80,
            k::KP_PAGE_UP => 73,
            k::KP_PAGE_DOWN => 81,
            k::KP_HOME => 71,
            k::KP_END => 79,
            k::KP_INSERT => 82,
            k::KP_DELETE => 83,
            k::KP_BEGIN => 76,
            k::MEDIA_PLAY => 207,
            k::MEDIA_PAUSE => 201,
            k::MEDIA_PLAY_PAUSE => 164,
            k::MEDIA_STOP => 166,
            k::MEDIA_FAST_FORWARD => 208,
            k::MEDIA_REWIND => 168,
            k::MEDIA_TRACK_NEXT => 163,
            k::MEDIA_TRACK_PREVIOUS => 165,
            k::MEDIA_RECORD => 167,
            k::LOWER_VOLUME => 114,
            k::RAISE_VOLUME => 115,
            k::MUTE_VOLUME => 113,
            k::LEFT_SHIFT => evdev::KEY_LEFTSHIFT,
            k::LEFT_CONTROL => evdev::KEY_LEFTCTRL,
            k::LEFT_ALT => evdev::KEY_LEFTALT,
            k::LEFT_SUPER | k::LEFT_META | k::LEFT_HYPER => evdev::KEY_LEFTMETA,
            k::RIGHT_SHIFT => evdev::KEY_RIGHTSHIFT,
            k::RIGHT_CONTROL => evdev::KEY_RIGHTCTRL,
            k::RIGHT_ALT | k::ISO_LEVEL3_SHIFT => evdev::KEY_RIGHTALT,
            k::RIGHT_SUPER | k::RIGHT_META | k::RIGHT_HYPER => evdev::KEY_RIGHTMETA,
            _ => return None,
        },
        shift: false,
    })
}

/// Map a key as reported by the terminal.
///
/// With the default US keymap on the compositor side, the reported key is
/// used first, so the guest produces the character the user typed (this
/// keeps e.g. Dvorak users' letters intact), falling back to `base` (the
/// key's position in the US PC-101 layout, reported by kitty with the
/// "alternate keys" flag) for keys the US layout can't produce, such as
/// letters of non-Latin layouts.
///
/// With `prefer_base` (the user configured the guest keymap to match their
/// local layout) the physical position wins, so the guest keymap does the
/// translation exactly like it would with a real keyboard.
pub fn map_key(code: u32, base: Option<u32>, prefer_base: bool) -> Option<Mapped> {
    let order = if prefer_base { [base, Some(code)] } else { [Some(code), base] };
    for c in order.into_iter().flatten() {
        let r = if c >= k::ESCAPE { map_functional(c) } else { map_char(c) };
        if r.is_some() {
            return r;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_digits_symbols() {
        assert_eq!(map_key('a' as u32, None, false), m(30));
        assert_eq!(map_key('q' as u32, None, false), m(16));
        assert_eq!(map_key('z' as u32, None, false), m(44));
        assert_eq!(map_key('1' as u32, None, false), m(2));
        assert_eq!(map_key('0' as u32, None, false), m(11));
        assert_eq!(map_key('/' as u32, None, false), m(53));
        assert_eq!(map_key('?' as u32, None, false), s(53));
        assert_eq!(map_key('A' as u32, None, false), s(30));
    }

    #[test]
    fn base_layout_key_is_fallback() {
        // Cyrillic 'ф' on the physical 'a' key.
        assert_eq!(map_key(0x444, Some('a' as u32), false), m(30));
        assert_eq!(map_key(0x444, None, false), None);
        // Dvorak: 'o' typed on the physical 's' key stays 'o'.
        assert_eq!(map_key('o' as u32, Some('s' as u32), false), m(24));
        // Matching local/guest layouts: physical position wins.
        assert_eq!(map_key('o' as u32, Some('s' as u32), true), m(31));
    }

    #[test]
    fn functional() {
        assert_eq!(map_key(k::ENTER, None, false), m(28));
        assert_eq!(map_key(k::F1, None, false), m(59));
        assert_eq!(map_key(k::F1 + 9, None, false), m(68));
        assert_eq!(map_key(k::F1 + 11, None, false), m(88));
        assert_eq!(map_key(k::F1 + 12, None, false), m(183));
        assert_eq!(map_key(k::LEFT_SUPER, None, false), m(125));
        assert_eq!(map_key(k::KP_0 + 5, None, false), m(76));
        assert_eq!(map_key(k::UP, None, false), m(103));
    }
}
