//! Wayland protocol handlers and window policy.
//!
//! Policy: every toplevel fills the output (maximized, no decorations), the
//! newest toplevel is on top and focused, and clicking a window raises and
//! focuses it.

use smithay::{
    backend::renderer::utils::on_commit_buffer_handler,
    delegate_compositor, delegate_cursor_shape, delegate_data_device, delegate_output,
    delegate_pointer_constraints, delegate_pointer_gestures, delegate_presentation,
    delegate_primary_selection, delegate_relative_pointer, delegate_seat, delegate_shm,
    delegate_viewporter, delegate_xdg_decoration, delegate_xdg_shell,
    desktop::{
        PopupKeyboardGrab, PopupKind, PopupPointerGrab, PopupUngrabStrategy, Window,
        find_popup_root_surface, get_popup_toplevel_coords,
    },
    input::{
        Seat, SeatHandler, SeatState,
        pointer::{CursorImageStatus, Focus, PointerHandle},
    },
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::xdg_toplevel,
        },
        wayland_server::{
            Client, Resource,
            protocol::{wl_buffer, wl_output, wl_seat, wl_surface::WlSurface},
        },
    },
    utils::{Rectangle, Serial, SERIAL_COUNTER},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState,
            SurfaceAttributes, add_blocker, add_pre_commit_hook, get_parent, is_sync_subsurface,
            with_states,
        },
        output::OutputHandler,
        pointer_constraints::{PointerConstraintsHandler, with_pointer_constraint},
        seat::WaylandFocus,
        selection::{
            SelectionHandler,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                set_data_device_focus,
            },
            primary_selection::{
                PrimarySelectionHandler, PrimarySelectionState, set_primary_focus,
            },
        },
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
            XdgToplevelSurfaceData, decoration::XdgDecorationHandler,
        },
        shm::{ShmHandler, ShmState},
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf},
    },
    backend::{allocator::dmabuf::Dmabuf, renderer::ImportDma},
};

use crate::state::{ClientState, State};

struct ReconfiguredAfterMap(std::cell::Cell<bool>);
/// The window's last logged size, to log when it follows a resize.
struct LoggedSize(std::cell::Cell<(i32, i32)>);

impl State {
    fn window_for_surface(&self, surface: &WlSurface) -> Option<Window> {
        self.space
            .elements()
            .find(|w| w.toplevel().is_some_and(|t| t.wl_surface() == surface))
            .cloned()
    }

    /// Give `window` the top of the stack and keyboard focus.
    pub fn focus_window(&mut self, window: Option<Window>, serial: Serial) {
        let keyboard = self.seat.get_keyboard().unwrap();
        if let Some(window) = window {
            self.space.raise_element(&window, true);
            keyboard.set_focus(self, Some(window.toplevel().unwrap().wl_surface().clone()), serial);
        } else {
            keyboard.set_focus(self, Option::<WlSurface>::None, serial);
        }
        for w in self.space.elements() {
            w.toplevel().unwrap().send_pending_configure();
        }
        self.core.term.needs_redraw = true;
    }

    /// Configure a toplevel to fill the output.
    fn apply_fill_policy(&self, toplevel: &ToplevelSurface) {
        let size = self.output_size();
        toplevel.with_pending_state(|s| {
            s.size = Some(size);
            s.bounds = Some(size);
            if !s.states.contains(xdg_toplevel::State::Fullscreen) {
                s.states.set(xdg_toplevel::State::Maximized);
            }
            s.states.set(xdg_toplevel::State::TiledLeft);
            s.states.set(xdg_toplevel::State::TiledRight);
            s.states.set(xdg_toplevel::State::TiledTop);
            s.states.set(xdg_toplevel::State::TiledBottom);
            s.decoration_mode = Some(DecorationMode::ServerSide);
        });
    }

    /// The output changed size: reconfigure every toplevel.
    pub fn reconfigure_all(&mut self) {
        let windows: Vec<Window> = self.space.elements().cloned().collect();
        let size = self.output_size();
        tracing::info!(windows = windows.len(), "configuring windows to {}x{}", size.w, size.h);
        for w in windows {
            let t = w.toplevel().unwrap().clone();
            self.apply_fill_policy(&t);
            if t.is_initial_configure_sent() {
                t.send_pending_configure();
            }
        }
    }

    /// Some clients (notably wlroots' nested wayland backend) ignore the size
    /// in the initial configure. Once the window is mapped with a size other
    /// than the output's, configure it once more, like tiling compositors do
    /// when they arrange a newly mapped window.
    fn reconfigure_after_map(&self, window: &Window) {
        use std::cell::Cell;
        let done = window.user_data().get_or_insert(|| ReconfiguredAfterMap(Cell::new(false)));
        if done.0.get() {
            return;
        }
        let size = window.geometry().size;
        if size.w <= 0 || size.h <= 0 {
            return; // not mapped yet
        }
        done.0.set(true);
        if size != self.output_size() {
            tracing::debug!(?size, "window mapped with wrong size; reconfiguring");
            let t = window.toplevel().unwrap();
            self.apply_fill_policy(t);
            t.send_configure();
        }
    }

    fn unconstrain_popup(&self, popup: &PopupSurface) {
        let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else {
            return;
        };
        let Some(window) = self.window_for_surface(&root) else {
            return;
        };
        let output_geo = Rectangle::from_size(self.output_size());
        let window_geo = self.space.element_geometry(&window).unwrap_or_default();
        let mut target = output_geo;
        target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        target.loc -= window_geo.loc;
        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }
}

// --- wl_compositor / wl_subcompositor ---------------------------------------

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientState>().unwrap().compositor_state
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        if self.dmabuf_global.is_none() {
            return;
        }
        // Apply a commit only once the client's rendering into its dmabuf
        // has finished (implicit sync), so the CPU never reads a half-drawn
        // frame.
        add_pre_commit_hook::<Self, _>(surface, |state, _dh, surface| {
            let dmabuf = with_states(surface, |states| {
                match states.cached_state.get::<SurfaceAttributes>().pending().buffer.as_ref() {
                    Some(BufferAssignment::NewBuffer(buffer)) => get_dmabuf(buffer).cloned().ok(),
                    _ => None,
                }
            });
            let Some(dmabuf) = dmabuf else { return };
            let Some(client) = surface.client() else { return };
            if let Ok((blocker, source)) = dmabuf.generate_blocker(smithay::reexports::calloop::Interest::READ) {
                let inserted = state.loop_handle.insert_source(source, move |_, _, state| {
                    let dh = state.display_handle.clone();
                    state.client_compositor_state(&client).blocker_cleared(state, &dh);
                    Ok(())
                });
                if inserted.is_ok() {
                    add_blocker(surface, blocker);
                }
            }
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        self.core.term.note_commit();
        if tracing::enabled!(tracing::Level::TRACE) {
            smithay::backend::renderer::utils::with_renderer_surface_state(surface, |s| {
                tracing::trace!(
                    buffer = ?s.buffer_size(),
                    scale = s.buffer_scale(),
                    surface_size = ?s.surface_size(),
                    "commit"
                );
            });
        }

        if !is_sync_subsurface(surface) {
            let mut root = surface.clone();
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            if let Some(window) = self.window_for_surface(&root) {
                window.on_commit();
            }
        }

        // Initial configure for toplevels.
        if let Some(window) = self.window_for_surface(surface) {
            let initial_configure_sent = with_states(surface, |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .initial_configure_sent
            });
            if !initial_configure_sent {
                window.toplevel().unwrap().send_configure();
            } else {
                self.reconfigure_after_map(&window);
                // Log size changes, so a window that doesn't follow a resize shows up in the log.
                let size = window.geometry().size;
                let logged = window.user_data().get_or_insert(|| LoggedSize(std::cell::Cell::new((0, 0))));
                if size.w > 0 && logged.0.get() != (size.w, size.h) {
                    logged.0.set((size.w, size.h));
                    tracing::info!("window is {}x{}", size.w, size.h);
                }
            }
        }

        // Popups.
        self.popups.commit(surface);
        if let Some(PopupKind::Xdg(xdg)) = self.popups.find_popup(surface)
            && !xdg.is_initial_configure_sent() {
                let _ = xdg.send_configure();
            }
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
        if crate::profile::on() {
            crate::profile::dmabuf_info(&dmabuf);
        }
        // Map it now so an unusable buffer fails at creation, not at render.
        match self.renderer.import_dmabuf(&dmabuf, None) {
            Ok(_) => {
                let _ = notifier.successful::<State>();
            }
            Err(e) => {
                tracing::warn!("dmabuf import failed: {e}");
                notifier.failed();
            }
        }
    }
}

delegate_compositor!(State);
delegate_shm!(State);
smithay::delegate_dmabuf!(State);

// --- wl_seat ------------------------------------------------------------------

impl SeatHandler for State {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<State> {
        &mut self.seat_state
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.core.term.set_pointer_shape(crate::compositor::pointer_shape(&image));
        self.cursor_status = image;
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        let dh = &self.display_handle;
        let client = focused.and_then(|s| dh.get_client(s.id()).ok());
        set_data_device_focus(dh, seat, client.clone());
        set_primary_focus(dh, seat, client);
    }
}

delegate_seat!(State);

// --- data device / primary selection -------------------------------------------

impl SelectionHandler for State {
    type SelectionUserData = ();
}

impl DataDeviceHandler for State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl ClientDndGrabHandler for State {}
impl ServerDndGrabHandler for State {}

delegate_data_device!(State);

impl PrimarySelectionHandler for State {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary_selection_state
    }
}

delegate_primary_selection!(State);

// --- wl_output / xdg-output ---------------------------------------------------

impl OutputHandler for State {}
delegate_output!(State);

// --- xdg-shell ------------------------------------------------------------------

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        self.apply_fill_policy(&surface);
        surface.with_pending_state(|s| {
            s.states.set(xdg_toplevel::State::Activated);
        });
        let window = Window::new_wayland_window(surface);
        self.space.map_element(window.clone(), (0, 0), true);
        self.focus_window(Some(window), SERIAL_COUNTER.next_serial());
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            self.space.unmap_elem(&window);
        }
        // Focus the window now on top, if any.
        let top = self.space.elements().last().cloned();
        if let Some(top) = &top {
            top.set_activated(true);
        }
        self.focus_window(top, SERIAL_COUNTER.next_serial());
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        self.unconstrain_popup(&surface);
        if let Err(e) = self.popups.track_popup(PopupKind::Xdg(surface)) {
            tracing::warn!("failed to track popup: {e}");
        }
    }

    fn popup_destroyed(&mut self, _surface: PopupSurface) {
        self.core.term.needs_redraw = true;
    }

    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }

    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let Some(seat) = Seat::<State>::from_resource(&seat) else {
            return;
        };
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        if self.window_for_surface(&root).is_none() {
            return;
        }
        let Ok(mut grab) = self.popups.grab_popup(root, kind, &seat, serial) else {
            return;
        };
        if let Some(keyboard) = seat.get_keyboard() {
            if keyboard.is_grabbed()
                && !(keyboard.has_grab(serial)
                    || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            keyboard.set_focus(self, grab.current_grab(), serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
        if let Some(pointer) = seat.get_pointer() {
            if pointer.is_grabbed()
                && !(pointer.has_grab(serial)
                    || pointer.has_grab(grab.previous_serial().unwrap_or_else(|| grab.serial())))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.apply_fill_policy(&surface);
        if surface.is_initial_configure_sent() {
            surface.send_pending_configure();
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        // Every window fills the output; just re-assert the current state.
        if surface.is_initial_configure_sent() {
            surface.send_pending_configure();
        }
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<wl_output::WlOutput>) {
        surface.with_pending_state(|s| {
            s.states.unset(xdg_toplevel::State::Maximized);
            s.states.set(xdg_toplevel::State::Fullscreen);
        });
        self.apply_fill_policy(&surface);
        if surface.is_initial_configure_sent() {
            surface.send_pending_configure();
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|s| {
            s.states.unset(xdg_toplevel::State::Fullscreen);
        });
        self.apply_fill_policy(&surface);
        if surface.is_initial_configure_sent() {
            surface.send_pending_configure();
        }
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        // No minimized state: send the window to the bottom of the stack instead.
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            let others: Vec<Window> =
                self.space.elements().filter(|w| **w != window).cloned().collect();
            for w in others {
                self.space.raise_element(&w, false);
            }
            let top = self.space.elements().last().cloned();
            self.focus_window(top, SERIAL_COUNTER.next_serial());
        }
    }
}

delegate_xdg_shell!(State);

// --- xdg-decoration: always server side (and we draw none) -------------------

impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|s| s.decoration_mode = Some(DecorationMode::ServerSide));
    }
    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {
        toplevel.with_pending_state(|s| s.decoration_mode = Some(DecorationMode::ServerSide));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }
    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|s| s.decoration_mode = Some(DecorationMode::ServerSide));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }
}

delegate_xdg_decoration!(State);

// --- misc protocols used (optionally) by nested wlroots -------------------------

delegate_viewporter!(State);
delegate_presentation!(State);
delegate_relative_pointer!(State);
delegate_pointer_gestures!(State);
// Lets clients pick named cursors, which we forward to the terminal (OSC 22).
impl smithay::wayland::tablet_manager::TabletSeatHandler for State {}
delegate_cursor_shape!(State);

impl PointerConstraintsHandler for State {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        // We can't warp or capture the terminal's pointer, but activating the
        // constraint lets clients switch to relative motion.
        if pointer.current_focus().as_ref().and_then(|f| f.wl_surface()).as_deref() == Some(surface) {
            with_pointer_constraint(surface, pointer, |c| {
                if let Some(c) = c {
                    c.activate();
                }
            });
        }
    }

    fn cursor_position_hint(
        &mut self,
        _surface: &WlSurface,
        _pointer: &PointerHandle<Self>,
        _location: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) {
    }
}

delegate_pointer_constraints!(State);

// Globals KWin's wayland backend requires from its host.
smithay::delegate_single_pixel_buffer!(State);
impl smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitHandler for State {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState {
        &mut self.keyboard_shortcuts_inhibit_state
    }
    fn new_inhibitor(&mut self, inhibitor: smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitor) {
        // waytty has no shortcuts of its own besides the quit combo; always grant.
        inhibitor.activate();
    }
}
smithay::delegate_keyboard_shortcuts_inhibit!(State);
impl smithay::wayland::xdg_toplevel_icon::XdgToplevelIconHandler for State {}
smithay::delegate_xdg_toplevel_icon!(State);
