//! The terminal backend: ships frames to the terminal as kitty graphics and
//! paces them against the terminal's acknowledgements. It knows nothing about
//! where frames come from; a [`Guest`](crate::guest::Guest) renders them and
//! hands them over with [`TermBackend::submit_frame`].
//!
//! Damage: the backend keeps a copy of what the terminal shows and diffs the
//! guest's damaged rectangles against it in 32 px tiles, so only tiles that
//! really changed are sent (KWin with OpenGL damages the whole output on
//! every frame, even for one typed character).
//!
//! Frame pacing: a frame is "in flight" from the moment its bytes are queued
//! until the terminal answers the tagged ack query we append after it (a
//! kitty graphics query whose image id carries a per-frame sequence number;
//! the terminal echoes the id back, in order). Tagging means an ack that
//! arrives after we gave up waiting is recognized as stale instead of being
//! credited to a later frame. Up to `max_in_flight` frames may be in flight
//! while they total less than `MAX_UNACKED_BYTES`, so small updates overlap
//! the round trip while big ones wait for the terminal; meanwhile the guest
//! keeps accumulating damage and sends it as one update. The guest is told
//! when it may draw on (`frame_done`): at once while there is room for
//! another frame, else when an ack makes room, so clients draw no faster
//! than the terminal (and the link) can display.

use std::collections::VecDeque;
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::{Duration, Instant};

use smithay::reexports::calloop::RegistrationToken;

use crate::kitty::{self, Rect};
use crate::parser::Parser;
use crate::profile;
use crate::tty::Tty;
use crate::writer::Writer;

/// Give up waiting for a frame ack this long after the frame was fully written.
const ACK_TIMEOUT: Duration = Duration::from_secs(3);
/// Start another frame while earlier ones are unacknowledged only while
/// fewer than this many bytes are in flight: small updates (typing, the
/// pointer) overlap with the round trip, big ones wait for the terminal.
const MAX_UNACKED_BYTES: usize = 256 * 1024;
/// Image ids of frame-ack queries: this base plus a 16-bit sequence number.
pub const ACK_ID_BASE: u32 = 0x7a7a_0000;
/// Max damage rectangles per frame (after tile diffing).
const MAX_RECTS: usize = 48;

#[derive(Default, Debug, Clone, Copy)]
pub struct Stats {
    pub frames: u64,
    pub full_frames: u64,
    pub frame_bytes: u64,
    pub last_frame_bytes: usize,
}

/// A frame on its way to the terminal.
struct Flight {
    /// Its ack query's image id.
    id: u32,
    bytes: usize,
    /// When its last byte was written.
    written_at: Option<Instant>,
    prof: Option<profile::Frame>,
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

    /// Output size in pixels: the terminal's, times `scale`.
    pub size: (u32, u32),
    /// The terminal's text area in pixels.
    pub term_px: (u32, u32),
    /// Output pixels per terminal pixel (at most 1); the terminal scales the
    /// image up to fill its window.
    pub scale: f64,
    pub max_fps: u32,
    pub zlib_level: u32,
    pub image_id: u32,

    /// The terminal's cell size in pixels, from `CSI 16 t`.
    pub cell_px: Option<(u32, u32)>,
    /// Size of the image on the terminal, once one was sent.
    image_size: Option<(u32, u32)>,
    /// The tiles the image is sent as; None while it is one image.
    grid: Option<Grid>,
    /// Next frame must transmit the whole image (startup / resize).
    full_pending: bool,

    /// The guest has something new to show.
    pub needs_redraw: bool,
    /// Frames queued or written but not yet acknowledged, oldest first.
    flights: VecDeque<Flight>,
    /// How many frames may be unacknowledged at once.
    pub max_in_flight: usize,
    /// Clients were already told to draw on after the newest frame.
    released: bool,
    ack_seq: u16,
    last_frame: Instant,
    frame_done_due: bool,
    pointer_shape: &'static str,
    /// `pointer_shape` changed and hasn't been sent yet.
    pointer_shape_dirty: bool,
    rgb: Vec<u8>,
    /// What the terminal shows: the last frame sent, to diff the next one
    /// against. Guests often report more damage than really changed (KWin
    /// with OpenGL damages the whole output every frame).
    shown: Vec<u32>,
    pub stats: Stats,
    /// WAYTTY_PROFILE: the frame being gathered, and the one in flight.
    prof: profile::Frame,
    /// WAYTTY_PROFILE: input events waiting to show up on screen.
    prof_inputs: Vec<profile::Pending>,
}

impl TermBackend {
    pub fn new(tty: Tty, term_px: (u32, u32), scale: f64, max_fps: u32, zlib_level: u32, kitty_kbd: bool) -> anyhow::Result<Self> {
        let size = scaled(term_px, scale);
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
            term_px,
            scale,
            max_fps: max_fps.max(1),
            zlib_level,
            image_id: 0x5754_0000 | (std::process::id() & 0xffff),
            cell_px: None,
            image_size: None,
            grid: None,
            full_pending: true,
            needs_redraw: true,
            flights: VecDeque::new(),
            max_in_flight: 2,
            released: true,
            ack_seq: 0,
            last_frame: Instant::now() - Duration::from_secs(1),
            frame_done_due: false,
            pointer_shape: "default",
            pointer_shape_dirty: false,
            rgb: Vec::new(),
            shown: Vec::new(),
            stats: Stats::default(),
            prof: profile::Frame::default(),
            prof_inputs: Vec::new(),
        })
    }

    pub fn refresh_mhz(&self) -> i32 {
        (self.max_fps * 1000) as i32
    }

    pub fn frame_interval(&self) -> Duration {
        Duration::from_secs(1) / self.max_fps
    }

    /// The terminal answered an ack query. It answers in order, so this
    /// acknowledges every earlier frame too; replies for frames we gave up
    /// on are ignored.
    pub fn ack(&mut self, id: u32) {
        let Some(pos) = self.flights.iter().position(|f| f.id == id) else {
            tracing::debug!(id, "ignoring stale frame ack");
            return;
        };
        let now = Instant::now();
        for f in self.flights.drain(..=pos) {
            if let Some(p) = f.prof {
                profile::mark_once(&profile::FIRST_ACKED, "first_frame_acked");
                p.log(Some(now));
            }
        }
        self.release();
    }

    /// Let the guest's clients draw the next frame, once per frame.
    fn release(&mut self) {
        if !self.released {
            self.released = true;
            self.frame_done_due = true;
        }
    }

    fn unacked_bytes(&self) -> usize {
        self.flights.iter().map(|f| f.bytes).sum()
    }

    /// Room for another frame in flight.
    fn has_room(&self) -> bool {
        self.flights.is_empty() || (self.flights.len() < self.max_in_flight && self.unacked_bytes() < MAX_UNACKED_BYTES)
    }

    /// Stop waiting for acks that are long overdue.
    pub fn check_ack_timeout(&mut self, now: Instant) {
        if let Some(at) = self.flights.front().and_then(|f| f.written_at)
            && now.duration_since(at) > ACK_TIMEOUT
        {
            tracing::warn!("no frame ack from terminal after {ACK_TIMEOUT:?}; continuing");
            for f in self.flights.drain(..) {
                if let Some(p) = f.prof {
                    p.log(None);
                }
            }
            self.release();
        }
    }

    /// The previous frame is on screen (or was skipped): returns true once.
    pub fn take_frame_done(&mut self) -> bool {
        std::mem::take(&mut self.frame_done_due)
    }

    /// Room in flight, nothing queued, and the frame interval has passed.
    pub fn ready(&self, now: Instant) -> bool {
        self.has_room() && self.writer.pending() == 0 && now >= self.last_frame + self.frame_interval()
    }

    /// At shutdown: if the last frame's ack query reached the terminal, wait
    /// briefly for its reply, so it isn't left in the input queue to be read
    /// by the shell after we exit.
    pub fn drain_ack(&mut self, timeout: Duration) {
        let Some(id) = self.flights.back().map(|f| f.id) else { return };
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
        let r = self.writer.flush();
        if let Some(f) = self.flights.back_mut().and_then(|f| f.prof.as_mut()) {
            let (w, a) = self.writer.take_counters();
            f.writes += w;
            f.eagain += a;
        }
        match r {
            Ok(crate::writer::Flush::Done) => {
                let now = Instant::now();
                for f in self.flights.iter_mut().filter(|f| f.written_at.is_none()) {
                    f.written_at = Some(now);
                    if let Some(p) = f.prof.as_mut() {
                        p.flushed = Some(now);
                        profile::mark_once(&profile::FIRST_FLUSHED, "first_frame_flushed");
                    }
                }
            }
            Ok(crate::writer::Flush::Blocked) => {}
            Err(e) => tracing::warn!("terminal write failed: {e}"),
        }
    }

    /// The terminal changed size; the next frame is sent whole.
    pub fn resized(&mut self, term_px: (u32, u32)) {
        self.term_px = term_px;
        self.size = scaled(term_px, self.scale);
        self.full_pending = true;
        self.needs_redraw = true;
    }

    /// The terminal reported its cell size. The tiles line up with the
    /// cells, so a new size (a font size change) means sending everything.
    pub fn set_cell_px(&mut self, cell: (u32, u32)) {
        if cell.0 == 0 || cell.1 == 0 || self.cell_px == Some(cell) {
            return;
        }
        self.cell_px = Some(cell);
        if self.image_size.is_some() {
            self.full_pending = true;
            self.needs_redraw = true;
        }
    }

    /// The tile grid for an image of `size` at the top left of the screen,
    /// or None to send one image (scaled output, unknown cell size).
    fn make_grid(&self, size: (u32, u32)) -> Option<Grid> {
        if self.size != self.term_px {
            return None;
        }
        let ws = self.tty.winsize();
        let cells = (ws.cols as u32, ws.rows as u32);
        if cells.0 == 0 || cells.1 == 0 {
            return None;
        }
        let cell = self.cell_px.unwrap_or((self.term_px.0 / cells.0, self.term_px.1 / cells.1));
        Grid::new(size, cells, cell, kitty::tile_ids(self.image_id).start)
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
        if let Some(at) = self.flights.front().and_then(|f| f.written_at) {
            min((at + ACK_TIMEOUT).saturating_duration_since(Instant::now()));
        }
        if self.frame_done_due {
            min(Duration::ZERO);
        } else if self.needs_redraw && self.writer.pending() == 0 && self.has_room() {
            // (While the writer is busy, its writable source wakes us.)
            min((self.last_frame + self.frame_interval()).saturating_duration_since(Instant::now()));
        }
        t
    }

    /// A guest starts rendering a frame.
    pub fn begin_frame(&mut self) {
        self.needs_redraw = false;
        self.last_frame = Instant::now();
        if profile::on() {
            self.prof.begin = Some(self.last_frame);
            profile::take_encoder();
        }
    }

    /// The guest has new content (a client commit, a stream frame).
    pub fn note_commit(&mut self) {
        self.needs_redraw = true;
        if !profile::on() {
            return;
        }
        profile::mark_once(&profile::FIRST_COMMIT, "first_commit");
        let now = Instant::now();
        self.prof.commits += 1;
        self.prof.dirty_since.get_or_insert(now);
        for p in &mut self.prof_inputs {
            p.commit.get_or_insert(now);
        }
    }

    /// An input event was read (WAYTTY_PROFILE: measure until it's on screen).
    pub fn note_input(&mut self, kind: &'static str) {
        if !profile::on() {
            return;
        }
        let now = Instant::now();
        // Inputs that never caused a commit (a modifier, a motion over
        // nothing) are forgotten after a while.
        self.prof_inputs.retain(|p| p.commit.is_some() || now.duration_since(p.at) < Duration::from_secs(2));
        // Keep the first of a burst of the same kind: that's the one waiting longest.
        if !self.prof_inputs.iter().any(|p| p.kind == kind && p.commit.is_none()) {
            self.prof_inputs.push(profile::Pending { kind, at: now, commit: None });
        }
    }

    /// Time the guest spent rendering (compositing, buffer reads).
    pub fn note_render(&mut self, d: Duration, direct: bool) {
        self.prof.render += d;
        self.prof.direct = direct;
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
            if profile::on() {
                self.prof.commits = 0;
                self.prof.dirty_since = None;
                self.prof.render = Duration::ZERO;
            }
            return false;
        }
        let prof = profile::on();
        let damage_px: u64 = if prof { damage.iter().map(|r| r.area()).sum() } else { 0 };

        let mut segs: Vec<Vec<u8>> = Vec::new();
        segs.push(b"\x1b[?2026h".to_vec());
        let rects;
        if full {
            if self.image_size.is_some() {
                match self.grid.take() {
                    Some(g) => segs.extend((0..g.tiles.len() as u32).map(|i| kitty::delete(g.first_id + i))),
                    None => segs.push(kitty::delete(self.image_id)),
                }
            }
            segs.push(b"\x1b[2J\x1b[H".to_vec());
            self.shown.clear();
            for row in 0..h as usize {
                self.shown.extend_from_slice(&pixels[row * stride_px..row * stride_px + w as usize]);
            }
            self.grid = self.make_grid(size);
            if let Some(g) = &self.grid {
                let jobs: Vec<kitty::Job> = (0..g.tiles.len()).map(|i| g.image_job(i)).collect();
                kitty::encode_jobs(pixels, stride_px, &jobs, self.zlib_level, &mut segs);
                rects = jobs.len();
            } else {
                profile::time(profile::CONVERT, || kitty::xrgb_to_rgb(pixels, stride_px, Rect::new(0, 0, w, h), &mut self.rgb));
                let z = profile::time(profile::ZLIB, || kitty::zlib(&self.rgb, self.zlib_level));
                // Scaled down: stretch the image over the whole text area.
                let cells = (self.size != self.term_px).then(|| {
                    let ws = self.tty.winsize();
                    (ws.cols as u32, ws.rows as u32)
                });
                kitty::transmit_and_place(self.image_id, w, h, cells.filter(|c| c.0 > 0 && c.1 > 0), &z, &mut segs);
                rects = 1;
            }
            self.full_pending = false;
            self.image_size = Some(size);
            self.stats.full_frames += 1;
        } else {
            let t = prof.then(Instant::now);
            let mut changed = Vec::new();
            for r in damage {
                kitty::diff_tiles(&mut self.shown, w as usize, pixels, stride_px, r, &mut changed);
            }
            let merged = coalesce(changed);
            if let Some(t) = t {
                profile::add(profile::DIFF, t.elapsed());
            }
            if merged.is_empty() {
                // Damaged, but nothing actually changed.
                self.frame_done_due = true;
                if prof {
                    self.prof.commits = 0;
                    self.prof.dirty_since = None;
                    self.prof.render = Duration::ZERO;
                }
                return false;
            }
            rects = merged.len();
            if prof {
                self.prof.sent_px = merged.iter().map(|r| r.area()).sum();
            }
            let jobs = match &self.grid {
                Some(g) => g.update_jobs(&merged),
                None => merged.iter().map(|&r| kitty::Job::Patch { id: self.image_id, origin: (0, 0), r }).collect(),
            };
            kitty::encode_jobs(pixels, stride_px, &jobs, self.zlib_level, &mut segs);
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

        let mut prof_frame = None;
        if prof {
            let now = Instant::now();
            let mut f = std::mem::take(&mut self.prof);
            f.seq = self.stats.frames;
            f.full = full;
            f.out_px = w as u64 * h as u64;
            f.damage_px = if full { f.out_px } else { damage_px };
            if full {
                f.sent_px = f.out_px;
            }
            f.enc = profile::take_encoder();
            f.bytes = bytes;
            f.cmds = segs.len();
            f.submitted = Some(now);
            let begin = f.begin.unwrap_or(now);
            let (shown, waiting): (Vec<_>, Vec<_>) =
                self.prof_inputs.drain(..).partition(|p| p.commit.is_some_and(|c| c <= begin));
            f.inputs = shown;
            self.prof_inputs = waiting;
            self.writer.take_counters();
            prof_frame = Some(f);
            profile::mark_once(&profile::FIRST_QUEUED, "first_frame_queued");
        }
        self.writer.extend(segs);
        self.flights.push_back(Flight { id: ack_id, bytes, written_at: None, prof: prof_frame });
        // With room for another frame, clients may draw on right away.
        self.released = false;
        if self.has_room() {
            self.release();
        }
        self.kick_writer();
        true
    }
}

/// Tile size to aim for, in pixels; tiles are a whole number of cells.
const TILE_PX: (u32, u32) = (320, 300);

/// The screen as a grid of images, each a whole number of cells, so kitty's
/// per-edit cost (which grows with the image edited) stays small.
#[derive(Debug, Clone, PartialEq)]
struct Grid {
    /// Each tile's rectangle in the image and the cell (column, row) it is
    /// placed at.
    tiles: Vec<(Rect, (u32, u32))>,
    /// Image id of tile 0; tile n is `first_id + n`.
    first_id: u32,
}

impl Grid {
    /// Tiles for an image of `size` placed at the top left cell of a
    /// terminal with `cells` (columns, rows) of `cell` pixels. Tiles start
    /// inside the text area; the last column and row of tiles reach to the
    /// image's edge (kitty reports its padding as part of the pixel size).
    fn new(size: (u32, u32), cells: (u32, u32), cell: (u32, u32), first_id: u32) -> Option<Grid> {
        let ((w, h), (cols, rows), (cw, ch)) = (size, cells, cell);
        if w == 0 || h == 0 || cw == 0 || ch == 0 || cols == 0 || rows == 0 {
            return None;
        }
        let per = (((TILE_PX.0 + cw / 2) / cw).max(1), ((TILE_PX.1 + ch / 2) / ch).max(1));
        let (tw, th) = (per.0 * cw, per.1 * ch);
        let nx = (cols * cw).min(w).div_ceil(tw);
        let ny = (rows * ch).min(h).div_ceil(th);
        if nx * ny > 0x1000 {
            return None;
        }
        let mut tiles = Vec::with_capacity((nx * ny) as usize);
        for ty in 0..ny {
            for tx in 0..nx {
                let (x, y) = (tx * tw, ty * th);
                let x1 = if tx + 1 == nx { w } else { x + tw };
                let y1 = if ty + 1 == ny { h } else { y + th };
                tiles.push((Rect::new(x, y, x1 - x, y1 - y), (tx * per.0, ty * per.1)));
            }
        }
        Some(Grid { tiles, first_id })
    }

    /// Send tile `i` whole.
    fn image_job(&self, i: usize) -> kitty::Job {
        let (r, cell) = self.tiles[i];
        kitty::Job::Image { id: self.first_id + i as u32, r, cell }
    }

    /// Jobs that send the changed rectangles: frame edits of the tiles they
    /// touch, or a tile whole when most of it changed.
    fn update_jobs(&self, changed: &[Rect]) -> Vec<kitty::Job> {
        let mut jobs = Vec::new();
        let mut parts = Vec::new();
        for (i, (t, _)) in self.tiles.iter().enumerate() {
            parts.clear();
            parts.extend(changed.iter().filter_map(|r| r.intersect(t)));
            if parts.is_empty() {
                continue;
            }
            if parts.iter().map(|r| r.area()).sum::<u64>() * 2 >= t.area() {
                jobs.push(self.image_job(i));
            } else {
                let id = self.first_id + i as u32;
                jobs.extend(parts.iter().map(|&r| kitty::Job::Patch { id, origin: (t.x, t.y), r }));
            }
        }
        jobs
    }
}

/// The output size for a terminal of `px` pixels at `scale`.
pub fn scaled(px: (u32, u32), scale: f64) -> (u32, u32) {
    if scale >= 1.0 {
        return px;
    }
    let f = |v: u32| ((v as f64 * scale).round() as u32).max(1);
    (f(px.0), f(px.1))
}

impl TermBackend {
    /// A terminal pixel position in output pixels.
    pub fn to_output(&self, x: i32, y: i32) -> (i32, i32) {
        if self.size == self.term_px {
            return (x, y);
        }
        let f = |v: i32, out: u32, term: u32| (v as f64 * out as f64 / term.max(1) as f64).floor() as i32;
        (f(x, self.size.0, self.term_px.0), f(y, self.size.1, self.term_px.1))
    }
}

/// Turn the changed tiles of a frame into a modest number of rectangles.
fn coalesce(tiles: Vec<Rect>) -> Vec<Rect> {
    let mut rects = kitty::merge_columns(tiles);
    if rects.len() > 64 {
        // Many scattered changes: send whole rows of tiles instead.
        let mut rows: Vec<Rect> = Vec::new();
        rects.sort_by_key(|r| (r.y, r.x));
        for r in rects {
            match rows.last_mut() {
                Some(l) if l.y == r.y && l.h == r.h => *l = l.union(&r),
                _ => rows.push(r),
            }
        }
        rects = kitty::merge_columns(rows);
    }
    kitty::merge_rects(rects, MAX_RECTS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaling() {
        assert_eq!(scaled((1264, 680), 1.0), (1264, 680));
        assert_eq!(scaled((1264, 680), 0.5), (632, 340));
        assert_eq!(scaled((3, 1), 0.25), (1, 1));
    }

    #[test]
    fn grid_lines_up_with_cells() {
        // 1916x1052 px, 212x52 cells of 9x20: padding goes to the last tiles.
        let g = Grid::new((1916, 1052), (212, 52), (9, 20), 100).unwrap();
        let per = (36, 15); // 324x300 px
        assert_eq!(g.tiles[0], (Rect::new(0, 0, 324, 300), (0, 0)));
        assert_eq!(g.tiles[1], (Rect::new(324, 0, 324, 300), (per.0, 0)));
        // Tiles cover the image exactly, without overlap.
        let area: u64 = g.tiles.iter().map(|(r, _)| r.area()).sum();
        assert_eq!(area, 1916 * 1052);
        for (r, cell) in &g.tiles {
            assert_eq!((r.x, r.y), (cell.0 * 9, cell.1 * 20));
            assert!(cell.0 < 212 && cell.1 < 52);
            assert!(r.x + r.w <= 1916 && r.y + r.h <= 1052);
        }
        assert_eq!(g.tiles.last().unwrap().0, Rect::new(1620, 900, 296, 152));
        // An image smaller than the screen (a stream not resized yet).
        let g = Grid::new((600, 400), (212, 52), (9, 20), 0).unwrap();
        assert_eq!(g.tiles.iter().map(|(r, _)| r.area()).sum::<u64>(), 600 * 400);
        assert!(Grid::new((600, 400), (0, 52), (9, 20), 0).is_none());
    }

    #[test]
    fn grid_updates_patch_or_resend_tiles() {
        let g = Grid::new((640, 600), (80, 30), (8, 20), 10).unwrap();
        assert_eq!(g.tiles.len(), 4);
        // A small change in tile 3 becomes an edit in that tile's coordinates.
        let jobs = g.update_jobs(&[Rect::new(330, 310, 10, 10)]);
        assert_eq!(jobs, vec![kitty::Job::Patch { id: 13, origin: (320, 300), r: Rect::new(330, 310, 10, 10) }]);
        // A change across a tile border is split; most of tile 0 is resent.
        let jobs = g.update_jobs(&[Rect::new(0, 0, 330, 250)]);
        assert_eq!(
            jobs,
            vec![
                kitty::Job::Image { id: 10, r: Rect::new(0, 0, 320, 300), cell: (0, 0) },
                kitty::Job::Patch { id: 11, origin: (320, 0), r: Rect::new(320, 0, 10, 250) },
            ]
        );
    }

    #[test]
    fn coalescing_keeps_changed_tiles_covered() {
        // A column of tiles merges; scattered tiles stay apart.
        let tiles = vec![Rect::new(0, 0, 32, 32), Rect::new(0, 32, 32, 32), Rect::new(640, 320, 32, 32)];
        let r = coalesce(tiles);
        assert_eq!(r.len(), 2);
        assert!(r.contains(&Rect::new(0, 0, 32, 64)));
        // Many scattered tiles: whole rows, at most MAX_RECTS rectangles.
        let many: Vec<Rect> = (0..200).map(|i| Rect::new((i % 20) * 64, (i / 20) * 64, 32, 32)).collect();
        let r = coalesce(many.clone());
        assert!(r.len() <= MAX_RECTS);
        for t in many {
            assert!(r.iter().any(|c| c.x <= t.x && c.y <= t.y && c.x + c.w >= t.x + t.w && c.y + c.h >= t.y + t.h));
        }
    }
}
