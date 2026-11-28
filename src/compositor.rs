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

    /// The surface that is the whole output: the topmost surface Smithay
    /// draws in the only window's surface tree (see `drawn_surfaces`), at the
    /// window's origin.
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
        pick_direct(drawn_surfaces(&root), (w as i32, h as i32).into())
    }
}

/// A surface the renderer draws, with its position in its surface tree.
struct Drawn {
    surface: WlSurface,
    at: Point<i32, Logical>,
    /// Size on the output.
    size: smithay::utils::Size<i32, Logical>,
    /// A single-pixel buffer's (black, opaque).
    single_pixel: Option<(bool, bool)>,
}

/// The surfaces of `root`'s tree that Smithay draws, nearest first, with
/// the same rules as `render_elements_from_surface_tree`: a surface is drawn
/// if its renderer state has a view (it has a buffer, as of its last applied
/// commit, so a synchronized subsurface's pending buffer doesn't count until
/// its parent commits), at its parent's position plus the view's offset. A
/// surface without a view hides its whole subtree.
fn drawn_surfaces(root: &WlSurface) -> Vec<Drawn> {
    use smithay::backend::renderer::utils::{RendererSurfaceStateUserData, SurfaceView};
    use smithay::wayland::compositor::{SurfaceData, TraversalAction, with_surface_tree_downward};
    use smithay::wayland::single_pixel_buffer::get_single_pixel_buffer;
    fn view(states: &SurfaceData) -> Option<SurfaceView> {
        states.data_map.get::<RendererSurfaceStateUserData>()?.lock().unwrap().view()
    }
    let mut drawn = Vec::new();
    with_surface_tree_downward(
        root,
        Point::<i32, Logical>::from((0, 0)),
        |_, states, at| match view(states) {
            Some(v) => TraversalAction::DoChildren(*at + v.offset),
            None => TraversalAction::SkipChildren,
        },
        |surface, states, at| {
            let Some(data) = states.data_map.get::<RendererSurfaceStateUserData>() else { return };
            let data = data.lock().unwrap();
            let (Some(v), Some(buffer)) = (data.view(), data.buffer()) else { return };
            let single_pixel = get_single_pixel_buffer(buffer)
                .ok()
                .map(|px| (px.r == 0 && px.g == 0 && px.b == 0, px.a == u32::MAX));
            drawn.push(Drawn { surface: surface.clone(), at: *at + v.offset, size: v.dst, single_pixel });
        },
        |_, _, _| true,
    );
    drawn
}

/// The surface that is the whole output, from `drawn_surfaces`: the nearest
/// one, which must be at the origin. Also whether everything below it
/// composes to opaque black (see `State::direct_surface`).
fn pick_direct(drawn: Vec<Drawn>, output: smithay::utils::Size<i32, Logical>) -> Result<(WlSurface, bool), &'static str> {
    let mut drawn = drawn.into_iter();
    let top = drawn.next().ok_or("no buffer")?;
    if top.at != (0, 0).into() {
        return Err("a surface is above the output's surface");
    }
    // Below the top surface: (black, opaque and covering the output).
    let below: Vec<Option<(bool, bool)>> = drawn
        .map(|d| d.single_pixel.map(|(black, opaque)| (black, opaque && d.at == (0, 0).into() && d.size == output)))
        .collect();
    let black_beneath = below.iter().all(|b| b.is_some_and(|(black, _)| black))
        && below.iter().any(|b| b.is_some_and(|(_, opaque_cover)| opaque_cover));
    Ok((top.surface, black_beneath))
}

#[cfg(test)]
mod tests {
    //! Real Wayland clients build surface trees against Smithay; the direct
    //! path's idea of what is drawn must match Smithay's renderer.
    use super::*;
    use smithay::backend::renderer::element::{Element, Id, Kind, surface::render_elements_from_surface_tree};
    use smithay::backend::renderer::utils::on_commit_buffer_handler;
    use smithay::reexports::wayland_server::{Client, Display, backend::ClientData, protocol::wl_buffer::WlBuffer};
    use smithay::wayland::buffer::BufferHandler;
    use smithay::wayland::compositor::{CompositorClientState, CompositorHandler, CompositorState};
    use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
    use std::sync::{Arc, mpsc};
    use wayland_client::protocol::{wl_buffer, wl_compositor, wl_registry, wl_subcompositor, wl_subsurface, wl_surface};
    use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop, globals::GlobalListContents};
    use wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1;

    struct Server {
        compositor: CompositorState,
        _spb: SinglePixelBufferState,
        /// In creation order.
        surfaces: Vec<WlSurface>,
    }

    #[derive(Default)]
    struct ClientState(CompositorClientState);
    impl ClientData for ClientState {}

    impl CompositorHandler for Server {
        fn compositor_state(&mut self) -> &mut CompositorState {
            &mut self.compositor
        }
        fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
            &client.get_data::<ClientState>().unwrap().0
        }
        fn new_surface(&mut self, surface: &WlSurface) {
            self.surfaces.push(surface.clone());
        }
        fn commit(&mut self, surface: &WlSurface) {
            on_commit_buffer_handler::<Self>(surface);
        }
    }
    impl BufferHandler for Server {
        fn buffer_destroyed(&mut self, _: &WlBuffer) {}
    }
    smithay::delegate_compositor!(Server);
    smithay::delegate_single_pixel_buffer!(Server);

    struct C;
    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for C {
        fn event(_: &mut C, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<C>) {}
    }
    delegate_noop!(C: wl_compositor::WlCompositor);
    delegate_noop!(C: wl_subcompositor::WlSubcompositor);
    delegate_noop!(C: wl_subsurface::WlSubsurface);
    delegate_noop!(C: WpSinglePixelBufferManagerV1);
    delegate_noop!(C: ignore wl_surface::WlSurface);
    delegate_noop!(C: ignore wl_buffer::WlBuffer);

    struct Ctx {
        qh: QueueHandle<C>,
        compositor: wl_compositor::WlCompositor,
        subcompositor: wl_subcompositor::WlSubcompositor,
        spb: WpSinglePixelBufferManagerV1,
    }

    const MAX: u32 = u32::MAX;
    const BLACK: [u32; 4] = [0, 0, 0, MAX];
    const RED: [u32; 4] = [MAX, 0, 0, MAX];

    impl Ctx {
        fn surface(&self) -> wl_surface::WlSurface {
            self.compositor.create_surface(&self.qh, ())
        }
        fn sub(&self, parent: &wl_surface::WlSurface) -> wl_surface::WlSurface {
            let s = self.surface();
            self.subcompositor.get_subsurface(&s, parent, &self.qh, ());
            s
        }
        /// Attach a single-pixel buffer of `rgba` (premultiplied) and commit.
        fn fill(&self, s: &wl_surface::WlSurface, [r, g, b, a]: [u32; 4]) {
            s.attach(Some(&self.spb.create_u32_rgba_buffer(r, g, b, a, &self.qh, ())), 0, 0);
            s.commit();
        }
    }

    /// Run `build` in a real client, then `check` the server's surfaces (in
    /// creation order) while the client is still connected.
    fn with_tree(build: impl FnOnce(&Ctx) + Send + 'static, check: impl FnOnce(&[WlSurface])) {
        let mut display: Display<Server> = Display::new().unwrap();
        let dh = display.handle();
        let mut server = Server {
            compositor: CompositorState::new::<Server>(&dh),
            _spb: SinglePixelBufferState::new::<Server>(&dh),
            surfaces: Vec::new(),
        };
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        display.handle().insert_client(ours, Arc::new(ClientState::default())).unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let (exit_tx, exit_rx) = mpsc::channel::<()>();
        let client = std::thread::spawn(move || {
            let conn = Connection::from_socket(theirs).unwrap();
            let (globals, mut queue) = wayland_client::globals::registry_queue_init::<C>(&conn).unwrap();
            let qh = queue.handle();
            let ctx = Ctx {
                compositor: globals.bind(&qh, 1..=5, ()).unwrap(),
                subcompositor: globals.bind(&qh, 1..=1, ()).unwrap(),
                spb: globals.bind(&qh, 1..=1, ()).unwrap(),
                qh,
            };
            build(&ctx);
            queue.roundtrip(&mut C).unwrap();
            done_tx.send(()).unwrap();
            let _ = exit_rx.recv();
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while done_rx.try_recv().is_err() {
            assert!(std::time::Instant::now() < deadline, "client timed out");
            display.dispatch_clients(&mut server).unwrap();
            display.flush_clients().unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
        check(&server.surfaces);
        exit_tx.send(()).unwrap();
        client.join().unwrap();
    }

    /// `drawn_surfaces` of `root`, checked against what Smithay's renderer
    /// draws (same surfaces, order and positions).
    fn drawn(root: &WlSurface) -> Vec<Drawn> {
        let mut renderer = smithay::backend::renderer::pixman::PixmanRenderer::new().unwrap();
        let smithay: Vec<WaylandSurfaceRenderElement<smithay::backend::renderer::pixman::PixmanRenderer>> =
            render_elements_from_surface_tree(&mut renderer, root, (0, 0), 1.0, 1.0, Kind::Unspecified);
        let ours = drawn_surfaces(root);
        let ids = |d: &[Drawn]| d.iter().map(|d| (Id::from_wayland_resource(&d.surface), d.at.x, d.at.y)).collect::<Vec<_>>();
        let theirs: Vec<_> =
            smithay.iter().map(|e| (e.id().clone(), e.geometry(1.0.into()).loc.x, e.geometry(1.0.into()).loc.y)).collect();
        assert_eq!(ids(&ours), theirs);
        ours
    }

    fn pick(root: &WlSurface) -> (WlSurface, bool) {
        pick_direct(drawn(root), (1, 1).into()).unwrap()
    }

    #[test]
    fn bufferless_parent_hides_its_subtree() {
        // root (black) > hidden (no buffer) > grandchild (red, at the origin)
        with_tree(
            |c| {
                let root = c.surface();
                let hidden = c.sub(&root);
                let grandchild = c.sub(&hidden);
                c.fill(&grandchild, RED);
                hidden.commit();
                c.fill(&root, BLACK);
            },
            |s| {
                let (root, grandchild) = (&s[0], &s[2]);
                assert!(with_renderer_surface_state_buffer(grandchild), "the grandchild has a buffer");
                assert_eq!(drawn(root).len(), 1);
                assert_eq!(pick(root), (root.clone(), false));
            },
        );
    }

    #[test]
    fn hidden_black_backdrop_does_not_count() {
        // root (translucent black) > [hidden (no buffer) > backdrop (opaque
        // black)], top (red): only the translucent root is below the top.
        with_tree(
            |c| {
                let root = c.surface();
                let hidden = c.sub(&root);
                let backdrop = c.sub(&hidden);
                let top = c.sub(&root);
                c.fill(&backdrop, BLACK);
                hidden.commit();
                c.fill(&top, RED);
                c.fill(&root, [0, 0, 0, MAX / 2]);
            },
            |s| {
                let (root, top) = (&s[0], &s[3]);
                assert_eq!(drawn(root).len(), 2);
                assert_eq!(pick(root), (top.clone(), false));
            },
        );
    }

    #[test]
    fn visible_tree_and_backdrop() {
        // root (opaque black) > parent (opaque black) > child (red)
        with_tree(
            |c| {
                let root = c.surface();
                let parent = c.sub(&root);
                let child = c.sub(&parent);
                c.fill(&child, RED);
                c.fill(&parent, BLACK);
                c.fill(&root, BLACK);
            },
            |s| {
                let (root, child) = (&s[0], &s[2]);
                assert_eq!(drawn(root).len(), 3);
                assert_eq!(pick(root), (child.clone(), true));
            },
        );
    }

    #[test]
    fn pending_synchronized_buffer_is_not_drawn() {
        // A synchronized subsurface's buffer shows once its parent commits.
        with_tree(
            |c| {
                let root = c.surface();
                c.fill(&root, BLACK);
                let sub = c.sub(&root);
                c.fill(&sub, RED);
            },
            |s| {
                let root = &s[0];
                assert_eq!(drawn(root).len(), 1);
                assert_eq!(pick(root), (root.clone(), false));
            },
        );
    }

    fn with_renderer_surface_state_buffer(s: &WlSurface) -> bool {
        smithay::backend::renderer::utils::with_renderer_surface_state(s, |s| s.buffer().is_some()).unwrap_or(false)
    }
}
