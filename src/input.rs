//! Translate terminal input events into guest input: evdev key presses and
//! releases (with modifiers kept in sync) and mouse reports.

use crate::guest::{self, Guest};
use crate::keymap::{self, evdev};
use crate::parser::{KeyKind, MouseAction, TermEvent, keys, mods};

/// Ctrl+Alt+Shift+Q quits waytty. Chosen to not clash with desktop shortcuts.
pub fn is_quit_combo(code: u32, base: Option<u32>, m: u8) -> bool {
    let relevant = m & (mods::SHIFT | mods::ALT | mods::CTRL | mods::SUPER);
    relevant == (mods::SHIFT | mods::ALT | mods::CTRL)
        && (code == 'q' as u32 || code == 'Q' as u32 || base == Some('q' as u32))
}

/// Modifier bit, and the evdev keys that produce it.
const MOD_KEYS: [(u8, u32, u32); 4] = [
    (mods::SHIFT, evdev::KEY_LEFTSHIFT, evdev::KEY_RIGHTSHIFT),
    (mods::CTRL, evdev::KEY_LEFTCTRL, evdev::KEY_RIGHTCTRL),
    (mods::ALT, evdev::KEY_LEFTALT, evdev::KEY_RIGHTALT),
    (mods::SUPER, evdev::KEY_LEFTMETA, evdev::KEY_RIGHTMETA),
];

pub fn handle_term_event<G: Guest>(g: &mut G, ev: TermEvent) {
    // Never log key events: they are the user's keystrokes. (At trace
    // level, send_key logs evdev keycodes only.)
    let noisy = match &ev {
        TermEvent::Key { .. } | TermEvent::Mouse { action: MouseAction::Motion, .. } => true,
        TermEvent::GraphicsReply { id, .. } => id & 0xffff_0000 == crate::backend::ACK_ID_BASE,
        _ => false,
    };
    if !noisy {
        tracing::debug!(?ev, "terminal event");
    }
    match ev {
        TermEvent::Key { code, shifted: _, base, mods: m, kind, legacy } => {
            if kind != KeyKind::Release && is_quit_combo(code, base, m) {
                tracing::info!("quit key pressed");
                g.core().quit();
                return;
            }
            if kind == KeyKind::Press {
                g.core().term.note_input("key");
            }
            handle_key(g, code, base, m, kind, legacy);
        }
        TermEvent::Mouse { action, x, y, mods: _ } => {
            g.core().term.note_input(match action {
                MouseAction::Motion => "motion",
                MouseAction::Scroll(_) => "scroll",
                _ => "button",
            });
            let (x, y) = g.core().term.to_output(x, y);
            g.mouse(action, x, y)
        }
        TermEvent::FocusOut => release_all_keys(g),
        TermEvent::FocusIn => {}
        TermEvent::GraphicsReply { id, .. } if id & 0xffff_0000 == crate::backend::ACK_ID_BASE => {
            g.core().term.ack(id)
        }
        TermEvent::WindowPixels { width, height } => {
            if width > 0 && height > 0 {
                g.core().term.awaiting_cell_size = false;
                guest::apply_resize(g, width, height);
            }
        }
        TermEvent::CellPixels { width, height } => {
            let term = &mut g.core().term;
            term.set_cell_px((width, height));
            if term.awaiting_cell_size {
                term.awaiting_cell_size = false;
                let ws = term.tty.winsize();
                guest::apply_resize(g, width * ws.cols as u32, height * ws.rows as u32);
            }
        }
        TermEvent::StatusOk
        | TermEvent::KeyboardFlags(_)
        | TermEvent::DeviceAttributes
        | TermEvent::GraphicsReply { .. } => {}
    }
}

fn send_key<G: Guest>(g: &mut G, evdev_code: u32, pressed: bool) {
    let keys = &mut g.core().pressed_keys;
    if pressed {
        keys.insert(evdev_code);
    } else if !keys.remove(&evdev_code) {
        return;
    }
    tracing::trace!(evdev_code, pressed, "key");
    g.key(evdev_code, pressed);
}

fn is_held<G: Guest>(g: &mut G, key: u32) -> bool {
    g.core().pressed_keys.contains(&key)
}

/// Make the held modifier keys agree with the modifier bits of an event.
fn sync_modifiers<G: Guest>(g: &mut G, m: u8) {
    for (bit, left, right) in MOD_KEYS {
        let held = is_held(g, left) || is_held(g, right);
        if m & bit != 0 && !held {
            send_key(g, left, true);
        } else if m & bit == 0 && held {
            send_key(g, left, false);
            send_key(g, right, false);
        }
    }
}

fn handle_key<G: Guest>(g: &mut G, code: u32, base: Option<u32>, m: u8, kind: KeyKind, legacy: bool) {
    let prefer_base = g.core().prefer_base_layout;
    let Some(mapped) = keymap::map_key(code, base, prefer_base) else {
        tracing::debug!("unmapped key");
        return;
    };
    let k = mapped.evdev;

    if legacy {
        // No release events in legacy mode: synthesize a full tap, with
        // modifiers held around it.
        let mut want = m;
        if mapped.shift {
            want |= mods::SHIFT;
        }
        let before = g.core().pressed_keys.clone();
        sync_modifiers(g, want);
        send_key(g, k, true);
        send_key(g, k, false);
        for (_, left, right) in MOD_KEYS {
            for key in [left, right] {
                if is_held(g, key) && !before.contains(&key) {
                    send_key(g, key, false);
                }
            }
        }
        return;
    }

    if mapped.shift && m & mods::SHIFT == 0 {
        // A shifted character reported without Shift held (e.g. from a
        // virtual keyboard with a custom keymap): type it as a tap with
        // Shift around it; the matching release is then a no-op.
        if kind != KeyKind::Release {
            handle_key(g, code, base, m, kind, true);
        }
        return;
    }
    if !keys::is_modifier(code) && kind != KeyKind::Release {
        sync_modifiers(g, m);
    }
    match kind {
        KeyKind::Press => {
            if is_held(g, k) {
                send_key(g, k, false);
            }
            send_key(g, k, true);
        }
        // The terminal's own auto-repeat drives repeats (client-side repeat
        // is disabled), so long-latency links can't cause runaway repeats.
        KeyKind::Repeat => {
            send_key(g, k, false);
            send_key(g, k, true);
        }
        KeyKind::Release => send_key(g, k, false),
    }
}

pub fn release_all_keys<G: Guest>(g: &mut G) {
    let keys: Vec<u32> = g.core().pressed_keys.iter().copied().collect();
    for k in keys {
        send_key(g, k, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quit_combo() {
        let csa = mods::CTRL | mods::ALT | mods::SHIFT;
        assert!(is_quit_combo('q' as u32, None, csa));
        assert!(is_quit_combo('q' as u32, None, csa | mods::CAPS_LOCK | mods::NUM_LOCK));
        assert!(is_quit_combo(0x439, Some('q' as u32), csa));
        assert!(!is_quit_combo('q' as u32, None, mods::CTRL | mods::ALT));
        assert!(!is_quit_combo('q' as u32, None, csa | mods::SUPER));
        assert!(!is_quit_combo('w' as u32, None, csa));
    }
}
