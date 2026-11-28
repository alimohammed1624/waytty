//! Incremental parser for everything the terminal sends us on stdin.
//!
//! Handles the kitty keyboard protocol (`CSI ... u` plus the legacy-compatible
//! `CSI ... ~` / `CSI 1;m X` forms), SGR mouse reports, focus events, replies
//! to our queries (DSR, DA1, kitty keyboard flags, window/cell pixel sizes,
//! graphics protocol replies) and, as a fallback, plain legacy bytes.

/// Functional key codes, using kitty's private-use numbering so that every key
/// has a single `u32` identity regardless of how the terminal encoded it.
#[allow(dead_code)]
pub mod keys {
    pub const ESCAPE: u32 = 57344;
    pub const ENTER: u32 = 57345;
    pub const TAB: u32 = 57346;
    pub const BACKSPACE: u32 = 57347;
    pub const INSERT: u32 = 57348;
    pub const DELETE: u32 = 57349;
    pub const LEFT: u32 = 57350;
    pub const RIGHT: u32 = 57351;
    pub const UP: u32 = 57352;
    pub const DOWN: u32 = 57353;
    pub const PAGE_UP: u32 = 57354;
    pub const PAGE_DOWN: u32 = 57355;
    pub const HOME: u32 = 57356;
    pub const END: u32 = 57357;
    pub const CAPS_LOCK: u32 = 57358;
    pub const SCROLL_LOCK: u32 = 57359;
    pub const NUM_LOCK: u32 = 57360;
    pub const PRINT_SCREEN: u32 = 57361;
    pub const PAUSE: u32 = 57362;
    pub const MENU: u32 = 57363;
    /// F1; F2..F35 follow consecutively.
    pub const F1: u32 = 57364;
    pub const F35: u32 = 57398;
    /// KP_0; KP_1..KP_9 follow consecutively.
    pub const KP_0: u32 = 57399;
    pub const KP_DECIMAL: u32 = 57409;
    pub const KP_DIVIDE: u32 = 57410;
    pub const KP_MULTIPLY: u32 = 57411;
    pub const KP_SUBTRACT: u32 = 57412;
    pub const KP_ADD: u32 = 57413;
    pub const KP_ENTER: u32 = 57414;
    pub const KP_EQUAL: u32 = 57415;
    pub const KP_SEPARATOR: u32 = 57416;
    pub const KP_LEFT: u32 = 57417;
    pub const KP_RIGHT: u32 = 57418;
    pub const KP_UP: u32 = 57419;
    pub const KP_DOWN: u32 = 57420;
    pub const KP_PAGE_UP: u32 = 57421;
    pub const KP_PAGE_DOWN: u32 = 57422;
    pub const KP_HOME: u32 = 57423;
    pub const KP_END: u32 = 57424;
    pub const KP_INSERT: u32 = 57425;
    pub const KP_DELETE: u32 = 57426;
    pub const KP_BEGIN: u32 = 57427;
    pub const MEDIA_PLAY: u32 = 57428;
    pub const MEDIA_PAUSE: u32 = 57429;
    pub const MEDIA_PLAY_PAUSE: u32 = 57430;
    pub const MEDIA_REVERSE: u32 = 57431;
    pub const MEDIA_STOP: u32 = 57432;
    pub const MEDIA_FAST_FORWARD: u32 = 57433;
    pub const MEDIA_REWIND: u32 = 57434;
    pub const MEDIA_TRACK_NEXT: u32 = 57435;
    pub const MEDIA_TRACK_PREVIOUS: u32 = 57436;
    pub const MEDIA_RECORD: u32 = 57437;
    pub const LOWER_VOLUME: u32 = 57438;
    pub const RAISE_VOLUME: u32 = 57439;
    pub const MUTE_VOLUME: u32 = 57440;
    pub const LEFT_SHIFT: u32 = 57441;
    pub const LEFT_CONTROL: u32 = 57442;
    pub const LEFT_ALT: u32 = 57443;
    pub const LEFT_SUPER: u32 = 57444;
    pub const LEFT_HYPER: u32 = 57445;
    pub const LEFT_META: u32 = 57446;
    pub const RIGHT_SHIFT: u32 = 57447;
    pub const RIGHT_CONTROL: u32 = 57448;
    pub const RIGHT_ALT: u32 = 57449;
    pub const RIGHT_SUPER: u32 = 57450;
    pub const RIGHT_HYPER: u32 = 57451;
    pub const RIGHT_META: u32 = 57452;
    pub const ISO_LEVEL3_SHIFT: u32 = 57453;
    pub const ISO_LEVEL5_SHIFT: u32 = 57454;

    pub fn is_modifier(code: u32) -> bool {
        (LEFT_SHIFT..=ISO_LEVEL5_SHIFT).contains(&code)
    }
}

/// Modifier bits as encoded by the kitty keyboard protocol (value - 1).
#[allow(dead_code)]
pub mod mods {
    pub const SHIFT: u8 = 1;
    pub const ALT: u8 = 2;
    pub const CTRL: u8 = 4;
    pub const SUPER: u8 = 8;
    pub const HYPER: u8 = 16;
    pub const META: u8 = 32;
    pub const CAPS_LOCK: u8 = 64;
    pub const NUM_LOCK: u8 = 128;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Press,
    Repeat,
    Release,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    /// Buttons 8..11 (back, forward, ...), as 0..3.
    Extra(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollDir {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    Press(MouseButton),
    Release(MouseButton),
    Motion,
    Scroll(ScrollDir),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermEvent {
    /// A key event. `code` is a lowercase unicode codepoint or one of [`keys`].
    /// `base` is the key in the standard US PC-101 layout, if the terminal reported it.
    /// `legacy` is set when the event was decoded from legacy bytes, which carry no
    /// release events; the consumer must synthesize the release.
    Key {
        code: u32,
        shifted: Option<u32>,
        base: Option<u32>,
        mods: u8,
        kind: KeyKind,
        legacy: bool,
    },
    /// SGR mouse report; with mode 1016 the coordinates are pixels.
    Mouse {
        action: MouseAction,
        x: i32,
        y: i32,
        mods: u8,
    },
    FocusIn,
    FocusOut,
    /// `CSI 0 n`, the reply to a DSR status request; we use it as a frame ack.
    StatusOk,
    /// Reply to primary device attributes (`CSI c`).
    DeviceAttributes,
    /// Reply to `CSI ? u`: kitty keyboard protocol supported, with current flags.
    KeyboardFlags(u32),
    /// Reply to `CSI 14 t`: text area size in pixels.
    WindowPixels { width: u32, height: u32 },
    /// Reply to `CSI 16 t`: cell size in pixels.
    CellPixels { width: u32, height: u32 },
    /// A kitty graphics protocol reply (`ESC _ G i=..;msg ESC \`).
    GraphicsReply { id: u32, message: String },
}

#[derive(Default)]
pub struct Parser {
    buf: Vec<u8>,
    /// Treat a lone trailing ESC as the Escape key (legacy keyboard mode).
    pub legacy_escape: bool,
}

enum Step {
    /// Consumed `n` bytes, maybe producing an event.
    Done(usize, Option<TermEvent>),
    /// Need more bytes.
    Incomplete,
}

const MAX_PENDING: usize = 1 << 20;

impl Parser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw bytes; complete events are appended to `out`.
    pub fn feed(&mut self, data: &[u8], out: &mut Vec<TermEvent>) {
        self.buf.extend_from_slice(data);
        let mut pos = 0;
        while pos < self.buf.len() {
            match parse_one(&self.buf[pos..], self.legacy_escape) {
                Step::Done(n, ev) => {
                    pos += n;
                    if let Some(ev) = ev {
                        out.push(ev);
                    }
                }
                Step::Incomplete => break,
            }
        }
        self.buf.drain(..pos);
        if self.buf.len() > MAX_PENDING {
            // Garbage (e.g. an unterminated string sequence); don't grow forever.
            self.buf.clear();
        }
    }

    /// Called after a quiet period: a pending lone ESC is the Escape key.
    pub fn flush_timeout(&mut self, out: &mut Vec<TermEvent>) {
        if self.buf == [0x1b] {
            self.buf.clear();
            out.push(legacy_key(keys::ESCAPE, 0));
        }
    }

    pub fn has_pending(&self) -> bool {
        !self.buf.is_empty()
    }
}

fn legacy_key(code: u32, mods: u8) -> TermEvent {
    TermEvent::Key { code, shifted: None, base: None, mods, kind: KeyKind::Press, legacy: true }
}

fn parse_one(b: &[u8], legacy_escape: bool) -> Step {
    match b[0] {
        0x1b => {
            if b.len() < 2 {
                if legacy_escape {
                    return Step::Done(1, Some(legacy_key(keys::ESCAPE, 0)));
                }
                return Step::Incomplete;
            }
            match b[1] {
                b'[' => parse_csi(b),
                b'O' => parse_ss3(b),
                b'_' | b'P' | b']' | b'^' | b'X' => parse_string_seq(b),
                0x1b => Step::Done(1, Some(legacy_key(keys::ESCAPE, 0))),
                _ => {
                    // Alt + key in legacy encoding.
                    match parse_legacy_byte(&b[1..]) {
                        Step::Done(n, Some(TermEvent::Key { code, mods, .. })) => {
                            Step::Done(n + 1, Some(legacy_key(code, mods | mods::ALT)))
                        }
                        Step::Done(n, other) => Step::Done(n + 1, other),
                        Step::Incomplete => Step::Incomplete,
                    }
                }
            }
        }
        _ => parse_legacy_byte(b),
    }
}

/// Plain bytes, as sent by terminals without the kitty keyboard protocol.
fn parse_legacy_byte(b: &[u8]) -> Step {
    let c = b[0];
    let ev = match c {
        0x0d | 0x0a => legacy_key(keys::ENTER, 0),
        0x09 => legacy_key(keys::TAB, 0),
        0x7f => legacy_key(keys::BACKSPACE, 0),
        0x08 => legacy_key(keys::BACKSPACE, mods::CTRL),
        0x00 => legacy_key(' ' as u32, mods::CTRL),
        0x01..=0x1a => legacy_key((b'a' + c - 1) as u32, mods::CTRL),
        0x1c..=0x1f => legacy_key((b'\\' + c - 0x1c) as u32, mods::CTRL),
        b'A'..=b'Z' => legacy_key(c.to_ascii_lowercase() as u32, mods::SHIFT),
        0x20..=0x7e => legacy_key(c as u32, 0),
        0x80..=0xff => {
            // UTF-8 text: decode and pass the codepoint through.
            let len = match c {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => return Step::Done(1, None),
            };
            if b.len() < len {
                return Step::Incomplete;
            }
            return match std::str::from_utf8(&b[..len]).ok().and_then(|s| s.chars().next()) {
                Some(ch) => Step::Done(len, Some(legacy_key(ch as u32, 0))),
                None => Step::Done(1, None),
            };
        }
        _ => return Step::Done(1, None),
    };
    Step::Done(1, Some(ev))
}

fn parse_ss3(b: &[u8]) -> Step {
    if b.len() < 3 {
        return Step::Incomplete;
    }
    let code = match b[2] {
        b'A' => keys::UP,
        b'B' => keys::DOWN,
        b'C' => keys::RIGHT,
        b'D' => keys::LEFT,
        b'H' => keys::HOME,
        b'F' => keys::END,
        b'P' => keys::F1,
        b'Q' => keys::F1 + 1,
        b'R' => keys::F1 + 2,
        b'S' => keys::F1 + 3,
        _ => return Step::Done(3, None),
    };
    Step::Done(3, Some(legacy_key(code, 0)))
}

/// APC / DCS / OSC / PM / SOS: skip to the string terminator, decoding kitty
/// graphics replies on the way.
fn parse_string_seq(b: &[u8]) -> Step {
    let kind = b[1];
    let mut i = 2;
    while i < b.len() {
        if b[i] == 0x07 && kind == b']' {
            return Step::Done(i + 1, None);
        }
        if b[i] == 0x1b {
            if i + 1 >= b.len() {
                return Step::Incomplete;
            }
            if b[i + 1] == b'\\' {
                let body = &b[2..i];
                let ev = if kind == b'_' { parse_graphics_reply(body) } else { None };
                return Step::Done(i + 2, ev);
            }
        }
        i += 1;
    }
    Step::Incomplete
}

fn parse_graphics_reply(body: &[u8]) -> Option<TermEvent> {
    let body = body.strip_prefix(b"G")?;
    let s = String::from_utf8_lossy(body);
    let (control, message) = s.split_once(';').unwrap_or((&s, ""));
    let mut id = 0;
    for kv in control.split(',') {
        if let Some(v) = kv.strip_prefix("i=") {
            id = v.parse().unwrap_or(0);
        }
    }
    Some(TermEvent::GraphicsReply { id, message: message.to_string() })
}

/// A parsed CSI parameter list: `;`-separated params with `:`-separated sub-params.
struct Params(Vec<Vec<Option<u32>>>);

impl Params {
    fn parse(s: &[u8]) -> Params {
        if s.is_empty() {
            return Params(Vec::new());
        }
        Params(
            s.split(|&c| c == b';')
                .map(|p| {
                    p.split(|&c| c == b':')
                        .map(|v| std::str::from_utf8(v).ok().and_then(|v| v.parse().ok()))
                        .collect()
                })
                .collect(),
        )
    }
    fn get(&self, i: usize, sub: usize) -> Option<u32> {
        self.0.get(i).and_then(|p| p.get(sub).copied().flatten())
    }
    fn len(&self) -> usize {
        self.0.len()
    }
}

fn parse_csi(b: &[u8]) -> Step {
    // ESC [ <private?> params intermediates final
    let mut i = 2;
    while i < b.len() && !(0x40..=0x7e).contains(&b[i]) {
        if !(0x20..=0x3f).contains(&b[i]) {
            // Malformed: drop the introducer and resync.
            return Step::Done(2, None);
        }
        i += 1;
    }
    if i >= b.len() {
        return if b.len() > 256 { Step::Done(2, None) } else { Step::Incomplete };
    }
    let fin = b[i];
    let len = i + 1;
    let mut body = &b[2..i];
    let private = match body.first() {
        Some(&p @ (b'?' | b'<' | b'>' | b'=')) => {
            body = &body[1..];
            Some(p)
        }
        _ => None,
    };
    // Strip intermediates (e.g. `$` in DECRPM replies).
    let params_end = body.iter().position(|&c| (0x20..=0x2f).contains(&c)).unwrap_or(body.len());
    let has_intermediate = params_end != body.len();
    let p = Params::parse(&body[..params_end]);

    if has_intermediate {
        return Step::Done(len, None);
    }

    let ev = match (private, fin) {
        (Some(b'<'), b'M' | b'm') => parse_sgr_mouse(&p, fin == b'M'),
        (Some(b'?'), b'u') => Some(TermEvent::KeyboardFlags(p.get(0, 0).unwrap_or(0))),
        (Some(b'?'), b'c') => Some(TermEvent::DeviceAttributes),
        (Some(_), _) => None,
        (None, b'n') if p.get(0, 0) == Some(0) => Some(TermEvent::StatusOk),
        (None, b't') => match p.get(0, 0) {
            Some(4) => Some(TermEvent::WindowPixels {
                height: p.get(1, 0).unwrap_or(0),
                width: p.get(2, 0).unwrap_or(0),
            }),
            Some(6) => Some(TermEvent::CellPixels {
                height: p.get(1, 0).unwrap_or(0),
                width: p.get(2, 0).unwrap_or(0),
            }),
            _ => None,
        },
        (None, b'I') if p.len() == 0 => Some(TermEvent::FocusIn),
        (None, b'O') if p.len() == 0 => Some(TermEvent::FocusOut),
        (None, b'u') => {
            let code = p.get(0, 0).map(normalize_u_code);
            code.map(|code| key_event(code, &p))
        }
        (None, b'~') => tilde_key(p.get(0, 0).unwrap_or(0)).map(|code| key_event(code, &p)),
        (None, b'A' | b'B' | b'C' | b'D' | b'E' | b'F' | b'H' | b'P' | b'Q' | b'R' | b'S') => {
            let code = match fin {
                b'A' => keys::UP,
                b'B' => keys::DOWN,
                b'C' => keys::RIGHT,
                b'D' => keys::LEFT,
                b'E' => keys::KP_BEGIN,
                b'F' => keys::END,
                b'H' => keys::HOME,
                b'P' => keys::F1,
                b'Q' => keys::F1 + 1,
                b'R' => keys::F1 + 2,
                _ => keys::F1 + 3,
            };
            Some(key_event(code, &p))
        }
        (None, b'Z') => Some(TermEvent::Key {
            code: keys::TAB,
            shifted: None,
            base: None,
            mods: mods::SHIFT,
            kind: KeyKind::Press,
            legacy: true,
        }),
        _ => None,
    };
    Step::Done(len, ev)
}

/// In `CSI ... u`, a few functional keys use their C0/DEL codepoints.
fn normalize_u_code(code: u32) -> u32 {
    match code {
        27 => keys::ESCAPE,
        13 => keys::ENTER,
        9 => keys::TAB,
        127 | 8 => keys::BACKSPACE,
        c => c,
    }
}

fn tilde_key(n: u32) -> Option<u32> {
    Some(match n {
        1 | 7 => keys::HOME,
        2 => keys::INSERT,
        3 => keys::DELETE,
        4 | 8 => keys::END,
        5 => keys::PAGE_UP,
        6 => keys::PAGE_DOWN,
        11..=15 => keys::F1 + (n - 11),
        17..=21 => keys::F1 + 5 + (n - 17),
        23 | 24 => keys::F1 + 10 + (n - 23),
        25 | 26 => keys::F1 + 12 + (n - 25),
        28 | 29 => keys::F1 + 14 + (n - 28),
        31..=34 => keys::F1 + 16 + (n - 31),
        57427 => keys::KP_BEGIN,
        _ => return None,
    })
}

fn key_event(code: u32, p: &Params) -> TermEvent {
    let mods = p.get(1, 0).unwrap_or(1).saturating_sub(1) as u8;
    let kind = match p.get(1, 1).unwrap_or(1) {
        2 => KeyKind::Repeat,
        3 => KeyKind::Release,
        _ => KeyKind::Press,
    };
    TermEvent::Key {
        code,
        shifted: p.get(0, 1),
        base: p.get(0, 2).map(normalize_u_code),
        mods,
        kind,
        legacy: false,
    }
}

fn parse_sgr_mouse(p: &Params, pressed: bool) -> Option<TermEvent> {
    let cb = p.get(0, 0)?;
    // SGR coordinates are 1-based (cells, or pixels with mode 1016).
    let x = p.get(1, 0)? as i32 - 1;
    let y = p.get(2, 0)? as i32 - 1;
    let low = (cb & 3) as u8;
    let mut mods = 0;
    if cb & 4 != 0 {
        mods |= mods::SHIFT;
    }
    if cb & 8 != 0 {
        mods |= mods::ALT;
    }
    if cb & 16 != 0 {
        mods |= mods::CTRL;
    }
    let action = if cb & 64 != 0 {
        MouseAction::Scroll(match low {
            0 => ScrollDir::Up,
            1 => ScrollDir::Down,
            2 => ScrollDir::Left,
            _ => ScrollDir::Right,
        })
    } else if cb & 32 != 0 {
        MouseAction::Motion
    } else {
        let button = if cb & 128 != 0 {
            MouseButton::Extra(low)
        } else {
            match low {
                0 => MouseButton::Left,
                1 => MouseButton::Middle,
                2 => MouseButton::Right,
                _ => return Some(TermEvent::Mouse { action: MouseAction::Motion, x, y, mods }),
            }
        };
        if pressed { MouseAction::Press(button) } else { MouseAction::Release(button) }
    };
    Some(TermEvent::Mouse { action, x, y, mods })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(bytes: &[u8]) -> Vec<TermEvent> {
        let mut p = Parser::new();
        let mut out = Vec::new();
        p.feed(bytes, &mut out);
        out
    }

    fn key(code: u32, mods: u8, kind: KeyKind) -> TermEvent {
        TermEvent::Key { code, shifted: None, base: None, mods, kind, legacy: false }
    }

    #[test]
    fn kitty_plain_letter_press_and_release() {
        assert_eq!(
            parse(b"\x1b[97u\x1b[97;1:3u"),
            vec![key(97, 0, KeyKind::Press), key(97, 0, KeyKind::Release)]
        );
    }

    #[test]
    fn kitty_alternate_keys_and_mods() {
        // shift+a with alternate keys: code 97, shifted 65, base 97, mods shift, repeat
        assert_eq!(
            parse(b"\x1b[97:65:97;2:2u"),
            vec![TermEvent::Key {
                code: 97,
                shifted: Some(65),
                base: Some(97),
                mods: mods::SHIFT,
                kind: KeyKind::Repeat,
                legacy: false
            }]
        );
        // base layout key present but no shifted key (e.g. cyrillic layout)
        assert_eq!(
            parse(b"\x1b[1092::97;5u"),
            vec![TermEvent::Key {
                code: 1092,
                shifted: None,
                base: Some(97),
                mods: mods::CTRL,
                kind: KeyKind::Press,
                legacy: false
            }]
        );
    }

    #[test]
    fn kitty_functional_keys() {
        assert_eq!(parse(b"\x1b[27u"), vec![key(keys::ESCAPE, 0, KeyKind::Press)]);
        assert_eq!(parse(b"\x1b[13;1:3u"), vec![key(keys::ENTER, 0, KeyKind::Release)]);
        assert_eq!(parse(b"\x1b[127;5u"), vec![key(keys::BACKSPACE, mods::CTRL, KeyKind::Press)]);
        assert_eq!(parse(b"\x1b[A"), vec![key(keys::UP, 0, KeyKind::Press)]);
        assert_eq!(
            parse(b"\x1b[1;3:3D"),
            vec![key(keys::LEFT, mods::ALT, KeyKind::Release)]
        );
        assert_eq!(parse(b"\x1b[5~"), vec![key(keys::PAGE_UP, 0, KeyKind::Press)]);
        assert_eq!(parse(b"\x1b[13~"), vec![key(keys::F1 + 2, 0, KeyKind::Press)]);
        assert_eq!(parse(b"\x1b[24;1:2~"), vec![key(keys::F1 + 11, 0, KeyKind::Repeat)]);
        assert_eq!(parse(b"\x1b[1;5P"), vec![key(keys::F1, mods::CTRL, KeyKind::Press)]);
        assert_eq!(
            parse(b"\x1b[57441;2u"),
            vec![key(keys::LEFT_SHIFT, mods::SHIFT, KeyKind::Press)]
        );
        assert_eq!(parse(b"\x1b[57399u"), vec![key(keys::KP_0, 0, KeyKind::Press)]);
    }

    #[test]
    fn quit_combo_is_parsed() {
        // ctrl+alt+shift+q = 1 + (1|2|4) = 8
        assert_eq!(
            parse(b"\x1b[113;8u"),
            vec![key(113, mods::CTRL | mods::ALT | mods::SHIFT, KeyKind::Press)]
        );
    }

    #[test]
    fn split_sequences_across_reads() {
        let mut p = Parser::new();
        let mut out = Vec::new();
        p.feed(b"\x1b", &mut out);
        p.feed(b"[9", &mut out);
        p.feed(b"7;1:", &mut out);
        assert!(out.is_empty());
        assert!(p.has_pending());
        p.feed(b"3u\x1b[<35;10", &mut out);
        assert_eq!(out, vec![key(97, 0, KeyKind::Release)]);
        p.feed(b";20M", &mut out);
        assert_eq!(out.len(), 2);
        assert!(!p.has_pending());
    }

    #[test]
    fn sgr_mouse() {
        assert_eq!(
            parse(b"\x1b[<0;101;51M\x1b[<0;101;51m"),
            vec![
                TermEvent::Mouse {
                    action: MouseAction::Press(MouseButton::Left),
                    x: 100,
                    y: 50,
                    mods: 0
                },
                TermEvent::Mouse {
                    action: MouseAction::Release(MouseButton::Left),
                    x: 100,
                    y: 50,
                    mods: 0
                },
            ]
        );
        assert_eq!(
            parse(b"\x1b[<35;5;6M"),
            vec![TermEvent::Mouse { action: MouseAction::Motion, x: 4, y: 5, mods: 0 }]
        );
        assert_eq!(
            parse(b"\x1b[<65;5;6M"),
            vec![TermEvent::Mouse {
                action: MouseAction::Scroll(ScrollDir::Down),
                x: 4,
                y: 5,
                mods: 0
            }]
        );
        assert_eq!(
            parse(b"\x1b[<18;1;1M"),
            vec![TermEvent::Mouse {
                action: MouseAction::Press(MouseButton::Right),
                x: 0,
                y: 0,
                mods: mods::CTRL
            }]
        );
        assert_eq!(
            parse(b"\x1b[<128;1;1M"),
            vec![TermEvent::Mouse {
                action: MouseAction::Press(MouseButton::Extra(0)),
                x: 0,
                y: 0,
                mods: 0
            }]
        );
    }

    #[test]
    fn replies() {
        assert_eq!(
            parse(b"\x1b_Gi=31;OK\x1b\\\x1b[?15u\x1b[4;1000;1600t\x1b[6;20;10t\x1b[?62;22c\x1b[0n"),
            vec![
                TermEvent::GraphicsReply { id: 31, message: "OK".into() },
                TermEvent::KeyboardFlags(15),
                TermEvent::WindowPixels { width: 1600, height: 1000 },
                TermEvent::CellPixels { width: 10, height: 20 },
                TermEvent::DeviceAttributes,
                TermEvent::StatusOk,
            ]
        );
    }

    #[test]
    fn focus_and_ignored_sequences() {
        assert_eq!(
            parse(b"\x1b[I\x1b]11;rgb:0000/0000/0000\x1b\\\x1b[?2026;2$y\x1b[O"),
            vec![TermEvent::FocusIn, TermEvent::FocusOut]
        );
    }

    #[test]
    fn legacy_bytes() {
        let ev = parse(b"aA\r\x03\x1bx");
        let codes: Vec<(u32, u8)> = ev
            .iter()
            .map(|e| match e {
                TermEvent::Key { code, mods, legacy: true, .. } => (*code, *mods),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(
            codes,
            vec![
                (97, 0),
                (97, mods::SHIFT),
                (keys::ENTER, 0),
                (99, mods::CTRL),
                (120, mods::ALT)
            ]
        );
    }

    #[test]
    fn lone_escape() {
        let mut p = Parser::new();
        let mut out = Vec::new();
        p.feed(b"\x1b", &mut out);
        assert!(out.is_empty());
        p.flush_timeout(&mut out);
        assert!(matches!(out[0], TermEvent::Key { code: keys::ESCAPE, .. }));

        let mut p = Parser { legacy_escape: true, ..Default::default() };
        let mut out = Vec::new();
        p.feed(b"\x1b", &mut out);
        assert!(matches!(out[0], TermEvent::Key { code: keys::ESCAPE, .. }));
    }
}
