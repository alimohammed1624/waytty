//! The terminal backend: ships frames to the terminal as kitty graphics and
//! paces them against the terminal's acknowledgements. It knows nothing about
//! where frames come from; a [`Guest`](crate::guest::Guest) renders them and
//! hands them over with [`TermBackend::submit_frame`].
//!
//! Frame pacing: a frame is "in flight" from the moment its bytes are queued
//! until the terminal answers the tagged ack query we append after it (a
//! kitty graphics query whose image id carries a per-frame sequence number;
//! the terminal echoes the id back). Tagging means an ack that arrives after
//! we gave up waiting is recognized as stale instead of being credited to a
//! later frame. While a frame is in flight, nothing new is rendered; the
//! guest keeps accumulating damage and sends it as one update when the ack
//! arrives. The guest is told when a frame is on screen (`frame_done`), so
//! clients draw no faster than the terminal (and the link) can display.

use std::os::fd::{AsRawFd, OwnedFd};
use std::time::{Duration, Instant};

use smithay::reexports::calloop::RegistrationToken;

use crate::kitty::{self, Rect};
use crate::parser::Parser;
use crate::tty::Tty;
use crate::writer::Writer;

/// Give up waiting for a frame ack this long after the frame was fully written.
const ACK_TIMEOUT: Duration = Duration::from_secs(3);
/// Image ids of frame-ack queries: this base plus a 16-bit sequence number.
pub const ACK_ID_BASE: u32 = 0x7a7a_0000;
/// Max damage rectangles per frame.
const MAX_RECTS: usize = 12;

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

    /// Terminal size in pixels.
    pub size: (u32, u32),
    pub max_fps: u32,
    pub zlib_level: u32,
    pub image_id: u32,

    /// Size of the image on the terminal, once one was sent.
    image_size: Option<(u32, u32)>,
    /// Next frame must transmit the whole image (startup / resize).
    full_pending: bool,

    /// The guest has something new to show.
    pub needs_redraw: bool,
    /// Ack id of the frame in flight, if any.
    in_flight: Option<u32>,
    ack_seq: u16,
    /// When the in-flight frame finished writing.
    written_at: Option<Instant>,
    last_frame: Instant,
    frame_done_due: bool,
    pointer_shape: &'static str,
    /// `pointer_shape` changed and hasn't been sent yet.
    pointer_shape_dirty: bool,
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
            parser: Parser::with_mode(!kitty_kbd),
            last_input: Instant::now(),
            kitty_kbd,
            awaiting_cell_size: false,
            size,
            max_fps: max_fps.max(1),
            zlib_level,
            image_id: 0x5754_0000 | (std::process::id() & 0xffff),
            image_size: None,
            full_pending: true,
            needs_redraw: true,
            in_flight: None,
            ack_seq: 0,
            written_at: None,
            last_frame: Instant::now() - Duration::from_secs(1),
            frame_done_due: false,
            pointer_shape: "default",
            pointer_shape_dirty: false,
            rgb: Vec::new(),
            stats: Stats::default(),
        })
    }

    pub fn refresh_mhz(&self) -> i32 {
        (self.max_fps * 1000) as i32
    }

    pub fn frame_interval(&self) -> Duration {
        Duration::from_secs(1) / self.max_fps
    }

    /// The terminal answered an ack query. Only the reply for the frame in
    /// flight counts; late replies for frames we gave up on are ignored.
    pub fn ack(&mut self, id: u32) {
        if self.in_flight == Some(id) {
            self.in_flight = None;
            self.written_at = None;
            self.frame_done_due = true;
        } else {
            tracing::debug!(id, expected = ?self.in_flight, "ignoring stale frame ack");
        }
    }

    /// Stop waiting for an ack that is long overdue.
    pub fn check_ack_timeout(&mut self, now: Instant) {
        if self.in_flight.is_some()
            && let Some(at) = self.written_at
            && now.duration_since(at) > ACK_TIMEOUT
        {
            tracing::warn!("no frame ack from terminal after {ACK_TIMEOUT:?}; continuing");
            self.in_flight = None;
            self.written_at = None;
            self.frame_done_due = true;
        }
    }

    /// The previous frame is on screen (or was skipped): returns true once.
    pub fn take_frame_done(&mut self) -> bool {
        std::mem::take(&mut self.frame_done_due)
    }

    /// Nothing in flight, nothing queued, and the frame interval has passed.
    pub fn ready(&self, now: Instant) -> bool {
        self.in_flight.is_none() && self.writer.pending() == 0 && now >= self.last_frame + self.frame_interval()
    }

    /// At shutdown: if the last frame's ack query reached the terminal, wait
    /// briefly for its reply, so it isn't left in the input queue to be read
    /// by the shell after we exit.
    pub fn drain_ack(&mut self, timeout: Duration) {
        let Some(id) = self.in_flight else { return };
        let fd = self.tty.input.as_raw_fd();
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 4096];
        let mut events = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                tracing::debug!("no reply to the last frame ack before exit");
                return;
            }
            let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            if unsafe { libc::poll(&mut pfd, 1, left.as_millis().max(1) as i32) } <= 0 {
                continue;
            }
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                continue;
            }
            self.parser.feed(&buf[..n as usize], &mut events);
            if events.drain(..).any(|e| matches!(e, crate::parser::TermEvent::GraphicsReply { id: r, .. } if r == id)) {
                return;
            }
        }
    }

    /// Set the terminal's mouse pointer shape (OSC 22, a CSS cursor name).
    /// Only the latest shape is kept; it is sent when the writer is idle.
    pub fn set_pointer_shape(&mut self, name: &'static str) {
        if name != self.pointer_shape {
            self.pointer_shape = name;
            self.pointer_shape_dirty = true;
        }
    }

    pub fn send_pointer_shape(&mut self) {
        if self.pointer_shape_dirty && self.writer.pending() == 0 {
            self.pointer_shape_dirty = false;
            self.writer.push(format!("\x1b]22;{}\x1b\\", self.pointer_shape).into_bytes());
            self.kick_writer();
        }
    }

    /// Try to flush now; if blocked, make sure the writable source is enabled.
    pub fn kick_writer(&mut self) {
        match self.writer.flush() {
            Ok(crate::writer::Flush::Done) => {
                if self.in_flight.is_some() && self.written_at.is_none() {
                    self.written_at = Some(Instant::now());
                }
            }
            Ok(crate::writer::Flush::Blocked) => {}
            Err(e) => tracing::warn!("terminal write failed: {e}"),
        }
    }

    /// The terminal changed size; the next frame is sent whole.
    pub fn resized(&mut self, size: (u32, u32)) {
        self.size = size;
        self.full_pending = true;
        self.needs_redraw = true;
    }

    /// How long the main loop may sleep before `tick` has work to do.
    pub fn next_timeout(&self) -> Option<Duration> {
        let mut t: Option<Duration> = None;
        let mut min = |d: Duration| t = Some(t.map_or(d, |x: Duration| x.min(d)));
        if let Some(t) = self.parser.pending_timeout() {
            min((self.last_input + t).saturating_duration_since(Instant::now()));
        }
        if self.pointer_shape_dirty && self.writer.pending() == 0 {
            min(Duration::ZERO);
        }
        if self.in_flight.is_some() {
            if let Some(at) = self.written_at {
                min((at + ACK_TIMEOUT).saturating_duration_since(Instant::now()));
            }
        } else if self.frame_done_due {
            min(Duration::ZERO);
        } else if self.needs_redraw && self.writer.pending() == 0 {
            // (While the writer is busy, its writable source wakes us.)
            min((self.last_frame + self.frame_interval()).saturating_duration_since(Instant::now()));
        }
        t
    }

    /// A guest starts rendering a frame.
    pub fn begin_frame(&mut self) {
        self.needs_redraw = false;
        self.last_frame = Instant::now();
    }

    /// Queue a frame: `pixels` is an XRGB8888 image of `size` with a row
    /// stride of `stride_px` pixels, and `damage` the parts that changed since
    /// the previous frame. The whole image is sent instead when the terminal
    /// was resized, the image size changed or nothing was sent yet.
    ///
    /// Returns false if there was nothing to send; the frame then counts as
    /// done right away.
    pub fn submit_frame(&mut self, pixels: &[u32], stride_px: usize, size: (u32, u32), damage: Vec<Rect>) -> bool {
        let (w, h) = size;
        let full = self.full_pending || self.image_size != Some(size);
        if w == 0 || h == 0 || pixels.len() < stride_px * (h as usize - 1) + w as usize {
            tracing::warn!(?size, stride_px, len = pixels.len(), "ignoring malformed frame");
            self.frame_done_due = true;
            return false;
        }
        let damage: Vec<Rect> = damage
            .into_iter()
            .filter_map(|r| {
                let (x1, y1) = ((r.x + r.w).min(w), (r.y + r.h).min(h));
                (x1 > r.x && y1 > r.y).then(|| Rect::new(r.x, r.y, x1 - r.x, y1 - r.y))
            })
            .collect();
        if !full && damage.is_empty() {
            // Nothing visible changed; let the guest continue right away.
            self.frame_done_due = true;
            return false;
        }

        let mut segs: Vec<Vec<u8>> = Vec::new();
        segs.push(b"\x1b[?2026h".to_vec());
        let rects;
        if full {
            if self.image_size.is_some() {
                segs.push(kitty::delete(self.image_id));
            }
            segs.push(b"\x1b[2J\x1b[H".to_vec());
            kitty::xrgb_to_rgb(pixels, stride_px, Rect::new(0, 0, w, h), &mut self.rgb);
            let z = kitty::zlib(&self.rgb, self.zlib_level);
            kitty::transmit_and_place(self.image_id, w, h, &z, &mut segs);
            self.full_pending = false;
            self.image_size = Some(size);
            self.stats.full_frames += 1;
            rects = 1;
        } else {
            let merged = kitty::merge_rects(damage, MAX_RECTS);
            rects = merged.len();
            for r in merged {
                kitty::encode_patches(self.image_id, pixels, stride_px, r, self.zlib_level, &mut self.rgb, &mut segs);
            }
        }
        segs.push(b"\x1b[?2026l".to_vec());
        self.ack_seq = self.ack_seq.wrapping_add(1);
        let ack_id = ACK_ID_BASE | self.ack_seq as u32;
        segs.push(kitty::query(ack_id));

        let bytes: usize = segs.iter().map(|s| s.len()).sum();
        self.stats.frames += 1;
        self.stats.frame_bytes += bytes as u64;
        self.stats.last_frame_bytes = bytes;
        tracing::debug!(frame = self.stats.frames, rects, bytes, "frame queued");
        if tracing::enabled!(tracing::Level::TRACE) {
            for seg in &segs {
                if seg.starts_with(b"\x1b_G") {
                    let end = seg.iter().position(|&c| c == b';').unwrap_or(seg.len());
                    tracing::trace!("graphics command {}", String::from_utf8_lossy(&seg[3..end]));
                }
            }
        }

        self.writer.extend(segs);
        self.in_flight = Some(ack_id);
        self.written_at = None;
        self.kick_writer();
        true
    }
}
