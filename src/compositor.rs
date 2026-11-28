//! The Smithay compositor as a [`Guest`]: renders the space with Pixman into
//! an offscreen buffer and feeds terminal input to the Wayland seat.

use std::time::Duration;

use smithay::{
    backend::{
        input::{Axis, AxisSource, ButtonState, KeyState},
        renderer::{Bind, Offscreen, element::surface::WaylandSurfaceRenderElement, pixman::PixmanRenderer},
    },
    desktop::{
        PopupManager,
        space::render_output,
        utils::{OutputPresentationFeedback, surface_presentation_feedback_flags_from_states},
    },
    input::{
        keyboard::FilterResult,
        pointer::{AxisFrame, ButtonEvent, CursorImageStatus, MotionEvent, RelativeMotionEvent},
    },
    output::Mode,
    reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
    utils::{Logical, Monotonic, Point, SERIAL_COUNTER},
    wayland::presentation::Refresh,
};

use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

use crate::guest::{Core, Guest};
use crate::keymap::evdev;
use crate::kitty::Rect;
use crate::parser::{MouseAction, MouseButton, ScrollDir};
use crate::state::State;

const CLEAR_COLOR: [f32; 4] = [0.12, 0.12, 0.14, 1.0];

/// The terminal pointer shape (a CSS cursor name) for a client cursor.
pub fn pointer_shape(image: &CursorImageStatus) -> &'static str {
    match image {
        CursorImageStatus::Named(icon) => icon.name(),
        _ => "default",
    }
}

impl Guest for State {
    fn core(&mut self) -> &mut Core {
        &mut self.core
    }

    fn render(&mut self) {
        self.core.term.begin_frame();
        let (w, h) = self.core.term.size;

        let mut age = 1;
        if self.fb.as_ref().is_none_or(|fb| (fb.width() as u32, fb.height() as u32) != (w, h)) {
            match self.renderer.create_buffer(smithay::backend::allocator::Fourcc::Xrgb8888, (w as i32, h as i32).into()) {
                Ok(img) => self.fb = Some(img),
                Err(e) => {
                    tracing::error!("failed to create framebuffer: {e}");
                    return;
                }
            }
            self.damage_tracker = Some(smithay::backend::renderer::damage::OutputDamageTracker::from_output(&self.output));
            age = 0;
        }

        let t_render = std::time::Instant::now();
        if age == 0 {
            self.direct.invalidate();
        }
        if self.dmabuf_global.is_some()
            && let Some(damage) = self.render_direct(w, h)
        {
            self.core.term.note_render(t_render.elapsed(), true);
            if self.direct.wants_recheck() {
                self.core.term.needs_redraw = true;
            }
            let mut feedback = OutputPresentationFeedback::new(&self.output);
            for window in self.space.elements() {
                window.take_presentation_feedback(&mut feedback, |_, _| Some(self.output.clone()), |_, _| {
                    wp_presentation_feedback::Kind::empty()
                });
            }
            self.submit(damage, feedback);
            return;
        }
        if self.direct.is_active() {
            // The framebuffer holds a direct readback: redraw it all.
            self.direct.invalidate();
            self.damage_tracker = Some(smithay::backend::renderer::damage::OutputDamageTracker::from_output(&self.output));
            age = 0;
        }
        let fb_img = self.fb.as_mut().unwrap();
        let tracker = self.damage_tracker.as_mut().unwrap();
        let mut target = match self.renderer.bind(fb_img) {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("bind failed: {e}");
                return;
            }
        };
        let result = render_output::<_, WaylandSurfaceRenderElement<PixmanRenderer>, _, _>(
            &self.output,
            &mut self.renderer,
            &mut target,
            1.0,
            age,
            [&self.space],
            &[],
            tracker,
            CLEAR_COLOR,
        );
        drop(target);
        self.core.term.note_render(t_render.elapsed(), false);
        let result = match result {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("render failed: {e:?}");
                return;
            }
        };

        let damage: Vec<Rect> = result
            .damage
            .map(|d| {
                d.iter()
                    .filter_map(|r| {
                        let x0 = r.loc.x.clamp(0, w as i32) as u32;
                        let y0 = r.loc.y.clamp(0, h as i32) as u32;
                        let x1 = (r.loc.x + r.size.w).clamp(0, w as i32) as u32;
                        let y1 = (r.loc.y + r.size.h).clamp(0, h as i32) as u32;
                        (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
                    })
                    .collect()
            })
            .unwrap_or_default();

        // Presentation feedback for everything we just drew.
        let mut feedback = OutputPresentationFeedback::new(&self.output);
        for window in self.space.elements() {
            window.take_presentation_feedback(
                &mut feedback,
                |_, _| Some(self.output.clone()),
                |surface, _| surface_presentation_feedback_flags_from_states(surface, &result.states),
            );
        }

        self.submit(damage, feedback);
    }

    /// The previous frame is on screen: notify clients.
    fn frame_done(&mut self) {
        let time = self.clock.now();
        if let Some(mut fb) = self.pending_feedback.take() {
            self.present_seq += 1;
            fb.presented::<_, Monotonic>(
                time,
                Refresh::Fixed(self.core.term.frame_interval()),
                self.present_seq,
                wp_presentation_feedback::Kind::empty(),
            );
        }
        let output = self.output.clone();
        let elapsed = self.start_time.elapsed();
        for window in self.space.elements() {
            window.send_frame(&output, elapsed, Some(Duration::ZERO), |_, _| Some(output.clone()));
        }
    }

    fn resized(&mut self, w: u32, h: u32) {
        self.fb = None;
        let mode = Mode { size: (w as i32, h as i32).into(), refresh: self.core.term.refresh_mhz() };
        self.output.change_current_state(Some(mode), None, None, None);
        self.output.set_preferred(mode);
        self.reconfigure_all();
    }

    fn key(&mut self, evdev_code: u32, pressed: bool) {
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.now_ms();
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

    fn mouse(&mut self, action: MouseAction, x: i32, y: i32) {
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

    fn maintain(&mut self) {
        self.space.refresh();
        self.popups.cleanup();
        let _ = self.display_handle.flush_clients();
    }
}

impl State {
    /// Hand the framebuffer to the terminal backend.
    fn submit(&mut self, damage: Vec<Rect>, mut feedback: OutputPresentationFeedback) {
        let (w, h) = self.core.term.size;
        let fb_img = self.fb.as_ref().unwrap();
        let stride_px = fb_img.stride() / 4;
        let pixels: &[u32] = unsafe { std::slice::from_raw_parts(fb_img.data(), stride_px * fb_img.height()) };
        if self.core.term.submit_frame(pixels, stride_px, (w, h), damage) {
            if let Some(mut old) = self.pending_feedback.replace(feedback) {
                old.discarded();
            }
        } else {
            // Nothing visible changed; clients may continue right away.
            let term = &self.core.term;
            feedback.presented::<_, Monotonic>(
                self.clock.now(),
                Refresh::Fixed(term.frame_interval()),
                self.present_seq,
                wp_presentation_feedback::Kind::empty(),
            );
        }
    }

    /// The output is exactly one window whose surface is a dmabuf the size
    /// of the output, with nothing on top: read it without Pixman.
    fn render_direct(&mut self, w: u32, h: u32) -> Option<Vec<Rect>> {
        let (surface, black_beneath) = match self.direct_surface(w, h) {
            Ok(s) => s,
            Err(why) => {
                self.direct.note(Some(why));
                return None;
            }
        };
        let fb_img = self.fb.as_mut()?;
        let stride_px = fb_img.stride() / 4;
        let fb: &mut [u32] = unsafe { std::slice::from_raw_parts_mut(fb_img.data(), stride_px * fb_img.height()) };
        self.direct.read(&surface, black_beneath, (w, h), fb, stride_px)
    }

    /// The surface that is the whole output: the topmost surface with a
    /// buffer in the only window's surface tree, at the window's origin.
    /// KWin 6.8 draws its output into a subsurface, above a single-pixel
    /// background on the toplevel and below empty subsurfaces it keeps for
    /// overlay planes. `DirectReadback::read` checks that it is a dmabuf of
    /// the output's size, and that nothing below it can show through.
    ///
    /// Also returns whether everything below it composes to opaque black:
    /// only black single-pixel buffers, one of them opaque and covering the
    /// output (KWin 6.8's background). Then even a translucent surface reads
    /// right, as its premultiplied colour over black is the colour itself.
    /// KWin 6.8 draws into an alpha format (AR30) and declares no opaque
    /// region.
    fn direct_surface(&self, w: u32, h: u32) -> Result<(WlSurface, bool), &'static str> {
        use smithay::backend::renderer::utils::with_renderer_surface_state;
        use smithay::wayland::compositor::{SubsurfaceCachedState, TraversalAction, with_surface_tree_downward};
        use smithay::wayland::single_pixel_buffer::get_single_pixel_buffer;
        let mut windows = self.space.elements();
        let window = windows.next().ok_or("no window")?;
        if windows.next().is_some() {
            return Err("more than one window");
        }
        if self.space.element_location(window) != Some((0, 0).into()) || window.geometry().loc != (0, 0).into() {
            return Err("window not at the origin");
        }
        let root = window.toplevel().ok_or("not a toplevel")?.wl_surface().clone();
        if PopupManager::popups_for_surface(&root).next().is_some() {
            return Err("window has popups");
        }
        // Every surface of the tree with its position, nearest first.
        let mut tree: Vec<(WlSurface, Point<i32, Logical>)> = Vec::new();
        let offset = |states: &smithay::wayland::compositor::SurfaceData, at: Point<i32, Logical>| {
            if states.role == Some("subsurface") {
                at + states.cached_state.get::<SubsurfaceCachedState>().current().location
            } else {
                at
            }
        };
        with_surface_tree_downward(
            &root,
            Point::<i32, Logical>::from((0, 0)),
            |_, states, at| TraversalAction::DoChildren(offset(states, *at)),
            |surface, states, at| tree.push((surface.clone(), offset(states, *at))),
            |_, _, _| true,
        );
        let mapped = |surface: &WlSurface| with_renderer_surface_state(surface, |s| s.buffer().is_some()).unwrap_or(false);
        let mut mapped_tree = tree.into_iter().filter(|(surface, _)| mapped(surface));
        let (top, at) = mapped_tree.next().ok_or("no buffer")?;
        if at != (0, 0).into() {
            return Err("a surface is above the output's surface");
        }
        // Below the top surface: (black, opaque and covering the output).
        let below: Vec<Option<(bool, bool)>> = mapped_tree
            .map(|(surface, at)| {
                with_renderer_surface_state(&surface, |s| {
                    let px = get_single_pixel_buffer(s.buffer()?).ok()?;
                    let black = px.r == 0 && px.g == 0 && px.b == 0;
                    let covers = at == (0, 0).into() && s.view().is_some_and(|v| v.dst == (w as i32, h as i32).into());
                    Some((black, px.a == u32::MAX && covers))
                })
                .flatten()
            })
            .collect();
        let black_beneath = below.iter().all(|b| b.is_some_and(|(black, _)| black))
            && below.iter().any(|b| b.is_some_and(|(_, opaque_cover)| opaque_cover));
        Ok((top, black_beneath))
    }
}
