//! Opt-in timing instrumentation: `WAYTTY_PROFILE=1`.
//!
//! With it, waytty logs (target `waytty::profile`, at info level):
//!
//! * `startup`: when each startup phase ended, in ms since the process
//!   started (update check, terminal probe, child spawned, first client
//!   commit or stream frame, first frame queued, flushed and acknowledged).
//! * `frame`: one line per frame once the terminal acknowledged it: client
//!   commits coalesced into it, damage area against the output, time spent
//!   waiting for the terminal, render (Pixman, including buffer reads), tile
//!   diff, pixel conversion, zlib and base64 times, bytes, write syscalls and
//!   how often the terminal pushed back, the queue-to-flushed time and the
//!   ack round trip.
//! * `latency`: for a key press or pointer motion, the time from reading it
//!   to the next client commit, to the frame being queued, flushed and acked.
//! * `dmabuf`: once per buffer layout, its format, modifier, stride, and how
//!   fast the CPU reads it.
//!
//! Without the variable none of this is measured (one atomic load per site).

use std::cell::Cell;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static ON: AtomicBool = AtomicBool::new(false);
static T0: OnceLock<Instant> = OnceLock::new();
/// Startup marks recorded before the log is open.
static EARLY: Mutex<Vec<(String, f64)>> = Mutex::new(Vec::new());
static LOG_READY: AtomicBool = AtomicBool::new(false);

/// Call first thing in `main`.
pub fn init() {
    T0.get_or_init(Instant::now);
    let on = std::env::var("WAYTTY_PROFILE").is_ok_and(|v| !v.is_empty() && v != "0");
    ON.store(on, Ordering::Relaxed);
}

#[inline]
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

pub fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1e4).round() / 10.0
}

fn since_start() -> f64 {
    ms(T0.get().map_or(Duration::ZERO, |t| t.elapsed()))
}

/// A startup phase ended now.
pub fn mark(phase: &str) {
    if !on() {
        return;
    }
    let t = since_start();
    if LOG_READY.load(Ordering::Relaxed) {
        tracing::info!(target: "waytty::profile", phase, t_ms = t, "startup");
    } else {
        EARLY.lock().unwrap().push((phase.to_string(), t));
    }
}

/// Like [`mark`], but only the first time for this phase.
pub fn mark_once(flag: &AtomicBool, phase: &str) {
    if on() && !flag.swap(true, Ordering::Relaxed) {
        mark(phase);
    }
}

/// The log is open: write the marks recorded before.
pub fn log_ready() {
    LOG_READY.store(true, Ordering::Relaxed);
    if !on() {
        return;
    }
    tracing::info!(target: "waytty::profile", "profiling enabled (WAYTTY_PROFILE)");
    for (phase, t) in EARLY.lock().unwrap().drain(..) {
        tracing::info!(target: "waytty::profile", phase, t_ms = t, "startup");
    }
}

pub static FIRST_COMMIT: AtomicBool = AtomicBool::new(false);
pub static FIRST_QUEUED: AtomicBool = AtomicBool::new(false);
pub static FIRST_FLUSHED: AtomicBool = AtomicBool::new(false);
pub static FIRST_ACKED: AtomicBool = AtomicBool::new(false);

// Encoder timings for the frame being built, in ns (single-threaded parts
// add here; the parallel encoder adds its workers' sums).
thread_local! {
    static ENC: Cell<[u64; 4]> = const { Cell::new([0; 4]) };
}

pub const CONVERT: usize = 0;
pub const ZLIB: usize = 1;
pub const B64: usize = 2;
pub const DIFF: usize = 3;

pub fn add(slot: usize, d: Duration) {
    ENC.with(|c| {
        let mut v = c.get();
        v[slot] += d.as_nanos() as u64;
        c.set(v);
    });
}

/// Time `f` into `slot` when profiling.
#[inline]
pub fn time<R>(slot: usize, f: impl FnOnce() -> R) -> R {
    if !on() {
        return f();
    }
    let t = Instant::now();
    let r = f();
    add(slot, t.elapsed());
    r
}

pub fn take_encoder() -> [u64; 4] {
    ENC.with(|c| c.replace([0; 4]))
}

/// An input event whose effect we are waiting to see on screen.
#[derive(Clone, Copy, Debug)]
pub struct Pending {
    pub kind: &'static str,
    pub at: Instant,
    pub commit: Option<Instant>,
}

/// Measurements for one frame, logged when the terminal acknowledges it.
#[derive(Default, Debug)]
pub struct Frame {
    pub seq: u64,
    pub commits: u32,
    pub dirty_since: Option<Instant>,
    pub begin: Option<Instant>,
    pub render: Duration,
    pub damage_px: u64,
    pub sent_px: u64,
    pub out_px: u64,
    pub enc: [u64; 4],
    pub bytes: usize,
    pub cmds: usize,
    pub full: bool,
    /// Read straight from a client dmabuf, without Pixman.
    pub direct: bool,
    pub submitted: Option<Instant>,
    pub flushed: Option<Instant>,
    pub writes: u64,
    pub eagain: u64,
    pub inputs: Vec<Pending>,
}

impl Frame {
    pub fn log(&self, acked: Option<Instant>) {
        let d = |a: Option<Instant>, b: Option<Instant>| match (a, b) {
            (Some(a), Some(b)) => ms(b.saturating_duration_since(a)),
            _ => -1.0,
        };
        let ns = |v: u64| (v as f64 / 1e5).round() / 10.0;
        tracing::info!(
            target: "waytty::profile",
            seq = self.seq,
            full = self.full,
            direct = self.direct,
            commits = self.commits,
            out_px = self.out_px,
            damage_px = self.damage_px,
            sent_px = self.sent_px,
            wait_ms = d(self.dirty_since, self.begin),
            render_ms = ms(self.render),
            diff_ms = ns(self.enc[DIFF]),
            convert_ms = ns(self.enc[CONVERT]),
            zlib_ms = ns(self.enc[ZLIB]),
            b64_ms = ns(self.enc[B64]),
            encode_ms = d(self.begin, self.submitted),
            bytes = self.bytes,
            cmds = self.cmds,
            writes = self.writes,
            eagain = self.eagain,
            flush_ms = d(self.submitted, self.flushed),
            ack_ms = d(self.flushed, acked),
            "frame"
        );
        for p in &self.inputs {
            tracing::info!(
                target: "waytty::profile",
                kind = p.kind,
                seq = self.seq,
                to_commit_ms = d(Some(p.at), p.commit),
                to_queued_ms = d(Some(p.at), self.submitted),
                to_flushed_ms = d(Some(p.at), self.flushed),
                to_acked_ms = d(Some(p.at), acked),
                "latency"
            );
        }
    }
}

/// Measure how fast the CPU reads `len` bytes at `ptr` (a buffer mapping):
/// plain loads, and SSE4.1 streaming loads where available. MB/s.
///
/// # Safety
/// `ptr` must be valid for reads of `len` bytes, 16-byte aligned.
pub unsafe fn read_speed(ptr: *const u8, len: usize) -> (f64, Option<f64>) {
    let len = len & !63;
    let t = Instant::now();
    let mut acc = 0u64;
    let p = ptr as *const u64;
    for i in 0..len / 8 {
        acc = acc.wrapping_add(unsafe { std::ptr::read_volatile(p.add(i)) });
    }
    std::hint::black_box(acc);
    let plain = len as f64 / t.elapsed().as_secs_f64() / 1e6;
    let mut dst = vec![0u8; len];
    let t = Instant::now();
    let streamed = unsafe { crate::readback::copy_from_device(ptr, dst.as_mut_ptr(), len) };
    std::hint::black_box(&dst);
    let stream = streamed.then(|| len as f64 / t.elapsed().as_secs_f64() / 1e6);
    (plain, stream)
}

/// Log a new client dmabuf's layout and, once per size, how fast the CPU
/// reads it.
pub fn dmabuf_info(dmabuf: &smithay::backend::allocator::dmabuf::Dmabuf) {
    use smithay::backend::allocator::Buffer as _;
    use smithay::backend::allocator::dmabuf::{DmabufMappingMode, DmabufSyncFlags};
    static SEEN: Mutex<Vec<(i32, i32)>> = Mutex::new(Vec::new());
    let size = dmabuf.size();
    let fmt = dmabuf.format();
    let stride = dmabuf.strides().next().unwrap_or(0);
    let first = {
        let mut seen = SEEN.lock().unwrap();
        let first = !seen.contains(&(size.w, size.h));
        if first {
            seen.push((size.w, size.h));
        }
        first
    };
    let (mut plain, mut stream) = (-1.0, -1.0);
    if first && let Ok(map) = dmabuf.map_plane(0, DmabufMappingMode::READ) {
        let _ = dmabuf.sync_plane(0, DmabufSyncFlags::START | DmabufSyncFlags::READ);
        let len = (stride as usize * size.h as usize).min(map.length());
        let (p, s) = unsafe { read_speed(map.ptr() as *const u8, len) };
        let _ = dmabuf.sync_plane(0, DmabufSyncFlags::END | DmabufSyncFlags::READ);
        plain = (p * 10.0).round() / 10.0;
        stream = s.map_or(-1.0, |s| (s * 10.0).round() / 10.0);
    }
    tracing::info!(
        target: "waytty::profile",
        w = size.w,
        h = size.h,
        format = ?fmt.code,
        modifier = ?fmt.modifier,
        planes = dmabuf.num_planes(),
        stride,
        read_mb_s = plain,
        stream_read_mb_s = stream,
        "dmabuf"
    );
}
