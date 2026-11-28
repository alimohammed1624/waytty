//! Compositor state: the Smithay protocol states, the window space and the
//! terminal backend, all in one struct driven by a calloop event loop.

use std::ffi::OsString;
use std::sync::Arc;
use std::time::Instant;

use smithay::{
    backend::renderer::{damage::OutputDamageTracker, pixman::PixmanRenderer},
    desktop::{PopupManager, Space, Window, WindowSurfaceType, utils::OutputPresentationFeedback},
    input::{Seat, SeatState, keyboard::XkbConfig, pointer::CursorImageStatus},
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        calloop::{Interest, LoopHandle, LoopSignal, Mode as CMode, PostAction, generic::Generic},
        pixman,
        wayland_server::{
            Display, DisplayHandle,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Clock, Logical, Monotonic, Point, Size, Transform},
    wayland::{
        compositor::{CompositorClientState, CompositorState},
        cursor_shape::CursorShapeManagerState,
        output::OutputManagerState,
        pointer_constraints::PointerConstraintsState,
        pointer_gestures::PointerGesturesState,
        presentation::PresentationState,
        relative_pointer::RelativePointerManagerState,
        selection::{data_device::DataDeviceState, primary_selection::PrimarySelectionState},
        shell::xdg::{XdgShellState, decoration::XdgDecorationState},
        shm::ShmState,
        socket::ListeningSocketSource,
        viewporter::ViewporterState,
        single_pixel_buffer::SinglePixelBufferState,
        keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState,
        xdg_toplevel_icon::XdgToplevelIconManager,
        dmabuf::{DmabufFeedbackBuilder, DmabufGlobal, DmabufState},
    },
};
use smithay::backend::renderer::ImportDma;

use crate::backend::TermBackend;
use crate::guest::Core;

#[allow(dead_code)] // protocol states are kept alive here; some are never read
pub struct State {
    pub start_time: Instant,
    pub clock: Clock<Monotonic>,
    pub socket_name: OsString,
    pub display_handle: DisplayHandle,
    pub loop_handle: LoopHandle<'static, State>,

    pub space: Space<Window>,
    pub popups: PopupManager,
    pub output: Output,

    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub xdg_decoration_state: XdgDecorationState,
    pub shm_state: ShmState,
    pub output_manager_state: OutputManagerState,
    pub seat_state: SeatState<State>,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    pub viewporter_state: ViewporterState,
    pub presentation_state: PresentationState,
    pub relative_pointer_state: RelativePointerManagerState,
    pub pointer_constraints_state: PointerConstraintsState,
    pub pointer_gestures_state: PointerGesturesState,
    pub cursor_shape_state: CursorShapeManagerState,
    pub single_pixel_buffer_state: SinglePixelBufferState,
    pub keyboard_shortcuts_inhibit_state: KeyboardShortcutsInhibitState,
    pub xdg_toplevel_icon_manager: XdgToplevelIconManager,
    pub dmabuf_state: DmabufState,
    pub dmabuf_global: Option<DmabufGlobal>,

    pub seat: Seat<State>,
    pub cursor_status: CursorImageStatus,

    pub core: Core,
    pub renderer: PixmanRenderer,
    pub fb: Option<pixman::Image<'static, 'static>>,
    pub damage_tracker: Option<OutputDamageTracker>,
    /// Presentation feedback for the frame in flight.
    pub pending_feedback: Option<OutputPresentationFeedback>,
    pub present_seq: u64,
    /// Reads a fullscreen dmabuf client without Pixman (see `direct`).
    pub direct: crate::direct::DirectReadback,
}

pub struct Options {
    pub xkb_layout: String,
    pub xkb_variant: String,
    pub xkb_options: Option<String>,
    pub repeat_delay: i32,
    pub repeat_rate: i32,
    /// Offer linux-dmabuf (linear buffers, read back by the CPU) with this
    /// DRM render node as the main device.
    pub dmabuf_device: Option<libc::dev_t>,
}

impl State {
    pub fn new(
        display: Display<State>,
        loop_handle: LoopHandle<'static, State>,
        loop_signal: LoopSignal,
        term: TermBackend,
        opts: &Options,
    ) -> anyhow::Result<State> {
        let dh = display.handle();

        let compositor_state = CompositorState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<Self>(&dh);
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let clock = Clock::<Monotonic>::new();
        let presentation_state = PresentationState::new::<Self>(&dh, clock.id() as u32);
        let relative_pointer_state = RelativePointerManagerState::new::<Self>(&dh);
        let pointer_constraints_state = PointerConstraintsState::new::<Self>(&dh);
        let pointer_gestures_state = PointerGesturesState::new::<Self>(&dh);
        let cursor_shape_state = CursorShapeManagerState::new::<Self>(&dh);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<Self>(&dh);
        let keyboard_shortcuts_inhibit_state = KeyboardShortcutsInhibitState::new::<Self>(&dh);
        let xdg_toplevel_icon_manager = XdgToplevelIconManager::new::<Self>(&dh);

        let mut seat_state = SeatState::new();
        let mut seat: Seat<Self> = seat_state.new_wl_seat(&dh, "seat0");
        seat.add_keyboard(
            XkbConfig {
                layout: &opts.xkb_layout,
                variant: &opts.xkb_variant,
                options: opts.xkb_options.clone(),
                ..Default::default()
            },
            opts.repeat_delay,
            opts.repeat_rate,
        )
        .map_err(|e| {
            anyhow::anyhow!(
                "failed to set up the keyboard: {e:?} (is the --xkb-* keymap valid, and are the XKB \
                 data files installed? Only the default `us` keymap works without them)"
            )
        })?;
        seat.add_pointer();

        let (w, h) = term.size;
        let output = Output::new(
            "waytty-0".to_string(),
            PhysicalProperties {
                // assume ~96 dpi
                size: ((w as f64 * 25.4 / 96.0) as i32, (h as f64 * 25.4 / 96.0) as i32).into(),
                subpixel: Subpixel::Unknown,
                make: "waytty".into(),
                model: "kitty graphics terminal".into(),
            },
        );
        let _global = output.create_global::<Self>(&dh);
        let mode = Mode { size: (w as i32, h as i32).into(), refresh: term.refresh_mhz() };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        let mut space = Space::default();
        space.map_output(&output, (0, 0));

        let renderer = PixmanRenderer::new()?;
        let mut dmabuf_state = DmabufState::new();
        let dmabuf_global = match opts.dmabuf_device {
            Some(dev) => {
                let feedback = DmabufFeedbackBuilder::new(dev, renderer.dmabuf_formats())
                    .build()
                    .map_err(|e| anyhow::anyhow!("dmabuf feedback: {e}"))?;
                tracing::info!("offering linux-dmabuf (linear) with main device {dev:#x}");
                Some(dmabuf_state.create_global_with_default_feedback::<Self>(&dh, &feedback))
            }
            None => None,
        };

        let socket_name = init_wayland_listener(display, &loop_handle)?;

        Ok(State {
            start_time: Instant::now(),
            clock,
            socket_name,
            display_handle: dh,
            loop_handle,
            space,
            popups: PopupManager::default(),
            output,
            compositor_state,
            xdg_shell_state,
            xdg_decoration_state,
            shm_state,
            output_manager_state,
            seat_state,
            data_device_state,
            primary_selection_state,
            viewporter_state,
            presentation_state,
            relative_pointer_state,
            pointer_constraints_state,
            pointer_gestures_state,
            cursor_shape_state,
            single_pixel_buffer_state,
            keyboard_shortcuts_inhibit_state,
            xdg_toplevel_icon_manager,
            dmabuf_state,
            dmabuf_global,
            seat,
            cursor_status: CursorImageStatus::default_named(),
            core: Core::new(term, loop_signal, opts.xkb_layout != "us"),
            renderer,
            fb: None,
            damage_tracker: None,
            pending_feedback: None,
            present_seq: 0,
            direct: Default::default(),
        })
    }

    pub fn output_size(&self) -> Size<i32, Logical> {
        (self.core.term.size.0 as i32, self.core.term.size.1 as i32).into()
    }

    pub fn surface_under(&self, pos: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.space.element_under(pos).and_then(|(window, location)| {
            window
                .surface_under(pos - location.to_f64(), WindowSurfaceType::ALL)
                .map(|(s, p)| (s, (p + location).to_f64()))
        })
    }

    pub fn now_ms(&self) -> u32 {
        self.start_time.elapsed().as_millis() as u32
    }
}

fn init_wayland_listener(
    display: Display<State>,
    handle: &LoopHandle<'static, State>,
) -> anyhow::Result<OsString> {
    let listening_socket = ListeningSocketSource::new_auto()?;
    let socket_name = listening_socket.socket_name().to_os_string();
    handle
        .insert_source(listening_socket, |client_stream, _, state| {
            if let Err(e) = state
                .display_handle
                .insert_client(client_stream, Arc::new(ClientState::default()))
            {
                tracing::warn!("failed to insert client: {e}");
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to init wayland socket source: {e}"))?;
    handle
        .insert_source(Generic::new(display, Interest::READ, CMode::Level), |_, display, state| {
            // Safety: we don't drop the display
            unsafe {
                display.get_mut().dispatch_clients(state).unwrap();
            }
            Ok(PostAction::Continue)
        })
        .map_err(|e| anyhow::anyhow!("failed to init display source: {e}"))?;
    Ok(socket_name)
}

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

/// The first DRM render node this user can open, as the `dev_t` that
/// linux-dmabuf feedback names as the main device.
pub fn find_render_node() -> Option<(std::path::PathBuf, libc::dev_t)> {
    use std::os::unix::fs::MetadataExt;
    let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("renderD")))
        .collect();
    nodes.sort();
    nodes.into_iter().find_map(|p| {
        std::fs::OpenOptions::new().read(true).write(true).open(&p).ok()?;
        let rdev = std::fs::metadata(&p).ok()?.rdev();
        Some((p, rdev as libc::dev_t))
    })
}
