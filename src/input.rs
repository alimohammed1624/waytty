//! Translate terminal input events into Wayland seat events.

use smithay::{
    backend::input::{Axis, AxisSource, ButtonState, KeyState},
    input::{
        keyboard::FilterResult,
        pointer::{AxisFrame, ButtonEvent, MotionEvent, RelativeMotionEvent},
    },
    utils::{Logical, Point, SERIAL_COUNTER},
};

use crate::keymap::{self, evdev};
use crate::parser::{KeyKind, MouseAction, MouseButton, ScrollDir, TermEvent, keys, mods};
use crate::state::State;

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

impl State {
    pub fn handle_term_event(&mut self, ev: TermEvent) {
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
                    self.loop_signal.stop();
                    self.quit_requested = true;
                    return;
                }
                self.handle_key(code, base, m, kind, legacy);
            }
            TermEvent::Mouse { action, x, y, mods: _ } => self.handle_mouse(action, x, y),
            TermEvent::FocusOut => self.release_all_keys(),
            TermEvent::FocusIn => {}
            TermEvent::GraphicsReply { id, .. } if id & 0xffff_0000 == crate::backend::ACK_ID_BASE => {
                self.term.ack(id)
            }
            TermEvent::WindowPixels { width, height } => {
                if width > 0 && height > 0 {
                    self.term.awaiting_cell_size = false;
                    self.apply_resize(width, height);
                }
            }
            TermEvent::CellPixels { width, height } => {
                if self.term.awaiting_cell_size {
                    self.term.awaiting_cell_size = false;
                    let ws = self.term.tty.winsize();
                    self.apply_resize(width * ws.cols as u32, height * ws.rows as u32);
                }
            }
            TermEvent::StatusOk
            | TermEvent::KeyboardFlags(_)
            | TermEvent::DeviceAttributes
            | TermEvent::GraphicsReply { .. } => {}
        }
    }

    fn send_key(&mut self, evdev_code: u32, pressed: bool) {
        if pressed {
            self.pressed_keys.insert(evdev_code);
        } else if !self.pressed_keys.remove(&evdev_code) {
            return;
        }
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.now_ms();
        tracing::trace!(evdev_code, pressed, "key");
        let keyboard = self.seat.get_keyboard().unwrap();
        keyboard.input::<(), _>(
            self,
            (evdev_code + 8).into(),
            if pressed { KeyState::Pressed } else { KeyState::Released },
            serial,
            time,
            |_, _, _| FilterResult::Forward,
        );
    }

    /// Make the held modifier keys agree with the modifier bits of an event.
    fn sync_modifiers(&mut self, m: u8) {
        for (bit, left, right) in MOD_KEYS {
            let held = self.pressed_keys.contains(&left) || self.pressed_keys.contains(&right);
            if m & bit != 0 && !held {
                self.send_key(left, true);
            } else if m & bit == 0 && held {
                self.send_key(left, false);
                self.send_key(right, false);
            }
        }
    }

    fn handle_key(&mut self, code: u32, base: Option<u32>, m: u8, kind: KeyKind, legacy: bool) {
        let Some(mapped) = keymap::map_key(code, base, self.prefer_base_layout) else {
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
            let before = self.pressed_keys.clone();
            self.sync_modifiers(want);
            self.send_key(k, true);
            self.send_key(k, false);
            for (_, left, right) in MOD_KEYS {
                for key in [left, right] {
                    if self.pressed_keys.contains(&key) && !before.contains(&key) {
                        self.send_key(key, false);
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
                self.handle_key(code, base, m, kind, true);
            }
            return;
        }
        if !keys::is_modifier(code) && kind != KeyKind::Release {
            self.sync_modifiers(m);
        }
        match kind {
            KeyKind::Press => {
                if self.pressed_keys.contains(&k) {
                    self.send_key(k, false);
                }
                self.send_key(k, true);
            }
            // The terminal's own auto-repeat drives repeats (client-side repeat
            // is disabled), so long-latency links can't cause runaway repeats.
            KeyKind::Repeat => {
                self.send_key(k, false);
                self.send_key(k, true);
            }
            KeyKind::Release => self.send_key(k, false),
        }
    }

    pub fn release_all_keys(&mut self) {
        let keys: Vec<u32> = self.pressed_keys.iter().copied().collect();
        for k in keys {
            self.send_key(k, false);
        }
    }

    fn handle_mouse(&mut self, action: MouseAction, x: i32, y: i32) {
        let size = self.output_size();
        let pos: Point<f64, Logical> = (
            (x as f64).clamp(0.0, (size.w - 1).max(0) as f64),
            (y as f64).clamp(0.0, (size.h - 1).max(0) as f64),
        )
            .into();
        let pointer = self.seat.get_pointer().unwrap();
        let time = self.now_ms();

        // Every report carries a position; move first if it changed.
        let last = pointer.current_location();
        if pos != last || matches!(action, MouseAction::Motion) {
            let under = self.surface_under(pos);
            tracing::trace!(?pos, under = ?under.as_ref().map(|(_, l)| *l), "pointer motion");
            // Relative motion first, then the absolute position: nested
            // wlroots applies relative deltas to its cursor, and the
            // absolute event that follows snaps it to the exact spot.
            // (The reverse order makes the nested cursor overshoot.)
            let delta = pos - last;
            pointer.relative_motion(
                self,
                under.clone(),
                &RelativeMotionEvent {
                    delta,
                    delta_unaccel: delta,
                    utime: self.start_time.elapsed().as_micros() as u64,
                },
            );
            let prev_focus = pointer.current_focus();
            let serial = SERIAL_COUNTER.next_serial();
            pointer.motion(self, under.clone(), &MotionEvent { location: pos, serial, time });
            // Entering a surface only sends wl_pointer.enter; nested wlroots
            // doesn't move its cursor on enter, so follow up with a motion.
            let new_focus = under.as_ref().map(|(s, _)| s.clone());
            if new_focus.is_some() && new_focus != prev_focus {
                pointer.frame(self);
                let serial = SERIAL_COUNTER.next_serial();
                pointer.motion(self, under, &MotionEvent { location: pos, serial, time });
            }
            // Motion gets its own frame so clients update hover state
            // (e.g. menu item selection) before seeing a button event.
            if !matches!(action, MouseAction::Motion) {
                pointer.frame(self);
            }
        }

        match action {
            MouseAction::Motion => {}
            MouseAction::Press(b) | MouseAction::Release(b) => {
                let pressed = matches!(action, MouseAction::Press(_));
                let button = match b {
                    MouseButton::Left => evdev::BTN_LEFT,
                    MouseButton::Middle => evdev::BTN_MIDDLE,
                    MouseButton::Right => evdev::BTN_RIGHT,
                    MouseButton::Extra(n) => evdev::BTN_SIDE + n as u32,
                };
                let serial = SERIAL_COUNTER.next_serial();
                if pressed && !pointer.is_grabbed() {
                    // Click to focus.
                    let window = self.space.element_under(pos).map(|(w, _)| w.clone());
                    if let Some(window) = window {
                        let keyboard = self.seat.get_keyboard().unwrap();
                        let focused = keyboard.current_focus();
                        let surface = window.toplevel().unwrap().wl_surface().clone();
                        if focused.as_ref() != Some(&surface)
                            || self.space.elements().last() != Some(&window)
                        {
                            self.focus_window(Some(window), serial);
                        }
                    }
                }
                pointer.button(
                    self,
                    &ButtonEvent {
                        button,
                        state: if pressed { ButtonState::Pressed } else { ButtonState::Released },
                        serial,
                        time,
                    },
                );
            }
            MouseAction::Scroll(dir) => {
                let (axis, sign) = match dir {
                    ScrollDir::Up => (Axis::Vertical, -1.0),
                    ScrollDir::Down => (Axis::Vertical, 1.0),
                    ScrollDir::Left => (Axis::Horizontal, -1.0),
                    ScrollDir::Right => (Axis::Horizontal, 1.0),
                };
                let frame = AxisFrame::new(time)
                    .source(AxisSource::Wheel)
                    .value(axis, 15.0 * sign)
                    .v120(axis, (120.0 * sign) as i32);
                pointer.axis(self, frame);
            }
        }
        pointer.frame(self);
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
