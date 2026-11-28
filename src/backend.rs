//! The terminal backend: renders the space with Pixman into an offscreen
//! buffer and ships the damaged parts to the terminal as kitty graphics.
//!
//! Frame pacing: a frame is "in flight" from the moment its bytes are queued
//! until the terminal answers the DSR (`CSI 5 n`) we append after it. While a
//! frame is in flight, nothing new is rendered; damage keeps accumulating in
//! the damage tracker and is sent as one update when the ack arrives. Client
//! frame callbacks and presentation feedback are released on the ack, so
//! clients draw no faster than the terminal (and the link) can display.

use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use smithay::{
    backend::renderer::{
        Bind, Offscreen,
        damage::OutputDamageTracker,
        element::surface::WaylandSurfaceRenderElement,
        pixman::PixmanRenderer,
    },
    desktop::{
        space::render_output,
        utils::{
            OutputPresentationFeedback, surface_presentation_feedback_flags_from_states,
        },
    },
    input::pointer::CursorImageStatus,
    output::Mode,
    reexports::{
        calloop::RegistrationToken,
        pixman,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
    },
    utils::Monotonic,
    wayland::presentation::Refresh,
};

use crate::kitty::{self, Rect};
use crate::parser::Parser;
use crate::state::State;
use crate::tty::Tty;
use crate::writer::Writer;

/// Give up waiting for a frame ack this long after the frame was fully written.
const ACK_TIMEOUT: Duration = Duration::from_secs(3);
/// Max damage rectangles per frame.
const MAX_RECTS: usize = 12;
const CLEAR_COLOR: [f32; 4] = [0.12, 0.12, 0.14, 1.0];

#[derive(Default, Debug, Clone, Copy)]
pub struct Stats {
    pub frames: u64,
    pub full_frames: u64,
    pub frame_bytes: u64,
    pub last_frame_bytes: usize,
}

pub struct TermBackend {
    pub tty: Tty,
    pub writer: Writer,
    pub writer_token: Option<RegistrationToken>,
    pub writer_enabled: bool,
    pub parser: Parser,
    pub last_input: Instant,
    #[allow(dead_code)]
    pub kitty_kbd: bool,
    /// Waiting for a `CSI 16 t` reply to compute the size from cells.
    pub awaiting_cell_size: bool,

    /// Output size in pixels.
    pub size: (u32, u32),
    pub max_fps: u32,
    pub zlib_level: u32,
    pub image_id: u32,

    renderer: PixmanRenderer,
    fb: Option<pixman::Image<'static, 'static>>,
    damage_tracker: Option<OutputDamageTracker>,
    /// Next frame must transmit the whole image (startup / resize).
    full_pending: bool,
    image_live: bool,

    pub needs_redraw: bool,
    /// Number of DSR acks outstanding.
    in_flight: u32,
    /// When the in-flight frame finished writing.
    written_at: Option<Instant>,
    last_frame: Instant,
    pending_feedback: Option<OutputPresentationFeedback>,
    frame_callbacks_due: bool,
    seq: u64,
    pointer_shape: &'static str,
    rgb: Vec<u8>,
    pub stats: Stats,
}

impl TermBackend {
    pub fn new(tty: Tty, size: (u32, u32), max_fps: u32, zlib_level: u32, kitty_kbd: bool) -> anyhow::Result<Self> {
        let out: OwnedFd = tty.output.try_clone()?;
        Ok(TermBackend {
            writer: Writer::new(out),
            tty,
            writer_token: None,
            writer_enabled: true,
            parser: Parser::new(),
            last_input: Instant::now(),
            kitty_kbd,
            awaiting_cell_size: false,
            size,
            max_fps: max_fps.max(1),
            zlib_level,
            image_id: 0x5754_0000 | (std::process::id() & 0xffff),
            renderer: PixmanRenderer::new()?,
            fb: None,
            damage_tracker: None,
            full_pending: true,
            image_live: false,
            needs_redraw: true,
            in_flight: 0,
            written_at: None,
            last_frame: Instant::now() - Duration::from_secs(1),
            pending_feedback: None,
            frame_callbacks_due: false,
            seq: 0,
            pointer_shape: "default",
            rgb: Vec::new(),
            stats: Stats::default(),
        })
    }

    pub fn refresh_mhz(&self) -> i32 {
        (self.max_fps * 1000) as i32
    }

    fn frame_interval(&self) -> Duration {
        Duration::from_secs(1) / self.max_fps
    }

    /// The terminal acknowledged a frame (DSR reply).
    pub fn ack(&mut self) {
        self.in_flight = self.in_flight.saturating_sub(1);
        if self.in_flight == 0 {
            self.written_at = None;
            self.frame_callbacks_due = true;
        }
    }

    /// Set the terminal's mouse pointer shape (OSC 22) to match the client's.
    pub fn set_pointer_shape(&mut self, image: &CursorImageStatus) {
        let name = match image {
            CursorImageStatus::Named(icon) => icon.name(),
            _ => "default",
        };
        if name != self.pointer_shape {
            self.pointer_shape = name;
            self.writer.push(format!("\x1b]22;{name}\x1b\\").into_bytes());
            self.kick_writer();
        }
    }

    /// Try to flush now; if blocked, make sure the writable source is enabled.
    pub fn kick_writer(&mut self) {
        match self.writer.flush() {
            Ok(crate::writer::Flush::Done) => {
                if self.in_flight > 0 && self.written_at.is_none() {
                    self.written_at = Some(Instant::now());
                }
            }
            Ok(crate::writer::Flush::Blocked) => {}
            Err(e) => tracing::warn!("terminal write failed: {e}"),
        }
    }

    pub fn resized(&mut self, size: (u32, u32)) {
        self.size = size;
        self.fb = None;
        self.full_pending = true;
        self.needs_redraw = true;
    }

    /// How long the main loop may sleep before `tick` has work to do.
    pub fn next_timeout(&self) -> Option<Duration> {
        let mut t: Option<Duration> = None;
        let mut min = |d: Duration| t = Some(t.map_or(d, |x: Duration| x.min(d)));
        if self.parser.has_pending() {
            min(Duration::from_millis(50));
        }
        if self.in_flight > 0 {
            if let Some(at) = self.written_at {
                min((at + ACK_TIMEOUT).saturating_duration_since(Instant::now()));
            }
        } else if self.frame_callbacks_due {
            min(Duration::ZERO);
        } else if self.needs_redraw && self.writer.pending() == 0 {
            // (While the writer is busy, its writable source wakes us.)
            min((self.last_frame + self.frame_interval()).saturating_duration_since(Instant::now()));
        }
        t
    }
}

impl State {
    /// Called once per event-loop iteration.
    pub fn tick(&mut self) {
        let now = Instant::now();
        let term = &mut self.term;

        if term.parser.has_pending() && now.duration_since(term.last_input) > Duration::from_millis(50) {
            let mut evs = Vec::new();
            term.parser.flush_timeout(&mut evs);
            for ev in evs {
                self.handle_term_event(ev);
            }
        }
        let term = &mut self.term;

        if term.in_flight > 0 {
            if let Some(at) = term.written_at {
                if now.duration_since(at) > ACK_TIMEOUT {
                    tracing::warn!("no frame ack from terminal after {ACK_TIMEOUT:?}; continuing");
                    term.in_flight = 0;
                    term.written_at = None;
                    term.frame_callbacks_due = true;
                }
            }
        }

        if term.frame_callbacks_due {
            term.frame_callbacks_due = false;
            self.frame_done();
        }

        let term = &self.term;
        let ready = term.in_flight == 0
            && term.writer.pending() == 0
            && now >= term.last_frame + term.frame_interval();
        if term.needs_redraw && ready {
            self.render_frame();
        }

        self.space.refresh();
        self.popups.cleanup();
    }

    /// The previous frame is on screen: notify clients.
    fn frame_done(&mut self) {
        let time = self.clock.now();
        if let Some(mut fb) = self.term.pending_feedback.take() {
            self.term.seq += 1;
            fb.presented::<_, Monotonic>(
                time,
                Refresh::Fixed(self.term.frame_interval()),
                self.term.seq,
                wp_presentation_feedback::Kind::empty(),
            );
        }
        let output = self.output.clone();
        let elapsed = self.start_time.elapsed();
        for window in self.space.elements() {
            window.send_frame(&output, elapsed, Some(Duration::ZERO), |_, _| Some(output.clone()));
        }
    }

    fn render_frame(&mut self) {
        let term = &mut self.term;
        term.needs_redraw = false;
        term.last_frame = Instant::now();
        let (w, h) = term.size;

        let mut age = 1;
        if term.fb.is_none() {
            match term.renderer.create_buffer(
                smithay::backend::allocator::Fourcc::Xrgb8888,
                (w as i32, h as i32).into(),
            ) {
                Ok(img) => term.fb = Some(img),
                Err(e) => {
                    tracing::error!("failed to create framebuffer: {e}");
                    return;
                }
            }
            term.damage_tracker = Some(OutputDamageTracker::from_output(&self.output));
            age = 0;
        }

        let fb_img = term.fb.as_mut().unwrap();
        let tracker = term.damage_tracker.as_mut().unwrap();
        let mut target = match term.renderer.bind(fb_img) {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("bind failed: {e}");
                return;
            }
        };
        let result = render_output::<_, WaylandSurfaceRenderElement<PixmanRenderer>, _, _>(
            &self.output,
            &mut term.renderer,
            &mut target,
            1.0,
            age,
            [&self.space],
            &[],
            tracker,
            CLEAR_COLOR,
        );
        drop(target);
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

        let term = &mut self.term;
        if !term.full_pending && damage.is_empty() {
            // Nothing visible changed; let clients continue right away.
            let mut feedback = feedback;
            feedback.presented::<_, Monotonic>(
                self.clock.now(),
                Refresh::Fixed(term.frame_interval()),
                term.seq,
                wp_presentation_feedback::Kind::empty(),
            );
            term.frame_callbacks_due = true;
            return;
        }
        if let Some(mut old) = term.pending_feedback.replace(feedback) {
            old.discarded();
        }

        let fb_img = term.fb.as_ref().unwrap();
        let stride_px = fb_img.stride() / 4;
        let pixels: &[u32] =
            unsafe { std::slice::from_raw_parts(fb_img.data(), stride_px * fb_img.height()) };

        let mut segs: Vec<Vec<u8>> = Vec::new();
        segs.push(b"\x1b[?2026h".to_vec());
        let rects;
        if term.full_pending {
            if term.image_live {
                segs.push(kitty::delete(term.image_id));
            }
            segs.push(b"\x1b[2J\x1b[H".to_vec());
            let full = Rect::new(0, 0, w, h);
            kitty::xrgb_to_rgb(pixels, stride_px, full, &mut term.rgb);
            let z = kitty::zlib(&term.rgb, term.zlib_level);
            kitty::transmit_and_place(term.image_id, w, h, &z, &mut segs);
            term.full_pending = false;
            term.image_live = true;
            term.stats.full_frames += 1;
            rects = 1;
        } else {
            let merged = kitty::merge_rects(damage, MAX_RECTS);
            rects = merged.len();
            for r in merged {
                kitty::encode_patches(term.image_id, pixels, stride_px, r, term.zlib_level, &mut term.rgb, &mut segs);
            }
        }
        segs.push(b"\x1b[?2026l".to_vec());
        segs.push(b"\x1b[5n".to_vec());

        let bytes: usize = segs.iter().map(|s| s.len()).sum();
        term.stats.frames += 1;
        term.stats.frame_bytes += bytes as u64;
        term.stats.last_frame_bytes = bytes;
        tracing::debug!(frame = term.stats.frames, rects, bytes, "frame queued");
        if tracing::enabled!(tracing::Level::TRACE) {
            for seg in &segs {
                if seg.starts_with(b"\x1b_G") {
                    let end = seg.iter().position(|&c| c == b';').unwrap_or(seg.len());
                    tracing::trace!("graphics command {}", String::from_utf8_lossy(&seg[3..end]));
                }
            }
        }

        term.writer.extend(segs);
        term.in_flight += 1;
        term.written_at = None;
        term.kick_writer();
    }

    /// The terminal size changed (in pixels).
    pub fn apply_resize(&mut self, w: u32, h: u32) {
        if w == 0 || h == 0 || (w, h) == self.term.size {
            return;
        }
        tracing::info!("output resized to {w}x{h}");
        self.term.resized((w, h));
        let mode = Mode { size: (w as i32, h as i32).into(), refresh: self.term.refresh_mhz() };
        self.output.change_current_state(Some(mode), None, None, None);
        self.output.set_preferred(mode);
        self.reconfigure_all();
    }
}
