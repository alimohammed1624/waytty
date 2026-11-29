//! Controlling-terminal handling: raw mode, terminal modes, capability
//! probing, size queries and guaranteed restoration.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::kitty;
use crate::parser::{Parser, TermEvent};

/// Kitty keyboard protocol flags we request:
/// 1 disambiguate | 2 report event types | 4 report alternate keys | 8 report all keys as escapes.
pub const KITTY_KBD_FLAGS: u32 = 1 | 2 | 4 | 8;

/// Terminal modes we enable, and their inverse.
fn setup_sequence(kitty_kbd: bool) -> Vec<u8> {
    let mut s = Vec::new();
    s.extend_from_slice(b"\x1b[?1049h"); // alternate screen
    s.extend_from_slice(b"\x1b[?25l"); // hide cursor
    s.extend_from_slice(b"\x1b[?7l"); // no autowrap
    s.extend_from_slice(b"\x1b[2J\x1b[H");
    if kitty_kbd {
        s.extend_from_slice(format!("\x1b[>{KITTY_KBD_FLAGS}u").as_bytes());
    }
    // mouse: any-motion tracking, SGR encoding, SGR-pixel coordinates; focus events
    s.extend_from_slice(b"\x1b[?1003h\x1b[?1006h\x1b[?1016h\x1b[?1004h");
    s
}

fn teardown_sequence(kitty_kbd: bool, image_id: u32) -> Vec<u8> {
    let mut s = Vec::new();
    s.extend_from_slice(b"\x1b[?2026l"); // in case we died mid-frame
    if image_id != 0 {
        s.extend_from_slice(&kitty::delete(image_id));
        s.extend_from_slice(&kitty::delete_range(kitty::tile_ids(image_id)));
    }
    s.extend_from_slice(b"\x1b[?1004l\x1b[?1016l\x1b[?1006l\x1b[?1003l");
    if kitty_kbd {
        s.extend_from_slice(b"\x1b[<u");
    }
    s.extend_from_slice(b"\x1b]22;default\x1b\\"); // pointer shape
    s.extend_from_slice(b"\x1b[?7h\x1b[?25h\x1b[?1049l");
    s
}

struct RestoreInfo {
    /// Our own duplicate of the terminal fd, so restoring works no matter
    /// which other fds have been closed by then.
    fd: OwnedFd,
    termios: libc::termios,
    modes_set: bool,
    kitty_kbd: bool,
    image_id: u32,
}

static RESTORE: Mutex<Option<RestoreInfo>> = Mutex::new(None);

/// The writer stopped partway through an escape sequence.
static MID_ESCAPE: AtomicBool = AtomicBool::new(false);
/// A chunked kitty graphics transmission (`m=1`) is open: the terminal is
/// waiting for more chunks.
static CHUNKED_OPEN: AtomicBool = AtomicBool::new(false);

/// Called by the writer: record whether the terminal is inside an escape
/// sequence or a chunked graphics transmission, so a restore can close them.
pub fn note_output_state(mid_escape: bool, chunked_open: Option<bool>) {
    MID_ESCAPE.store(mid_escape, Ordering::Relaxed);
    if let Some(open) = chunked_open {
        CHUNKED_OPEN.store(open, Ordering::Relaxed);
    }
}

/// Bytes that bring the terminal's parser back to the ground state: end a
/// half-sent escape sequence (ESC cancels CSI; ST ends APC/OSC/DCS), then
/// finish an open chunked image transfer with an empty final chunk.
fn terminate_open_escapes() -> Vec<u8> {
    let mut s = Vec::new();
    if MID_ESCAPE.swap(false, Ordering::Relaxed) {
        s.extend_from_slice(b"\x1b\\");
    }
    if CHUNKED_OPEN.swap(false, Ordering::Relaxed) {
        s.extend_from_slice(b"\x1b_Gm=0;\x1b\\");
    }
    s
}

/// Restore the terminal. Safe to call multiple times, from the panic hook and
/// after the `Tty` has been dropped.
pub fn restore_terminal() {
    let guard = match RESTORE.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(_) => return,
    };
    let mut guard = guard;
    if let Some(info) = guard.take() {
        let fd = info.fd.as_raw_fd();
        let mut out = terminate_open_escapes();
        if info.modes_set {
            out.extend_from_slice(&teardown_sequence(info.kitty_kbd, info.image_id));
        }
        write_all_blocking(fd, &out);
        unsafe {
            libc::tcsetattr(fd, libc::TCSAFLUSH, &info.termios);
        }
    }
}

/// Restores the terminal when dropped: covers every early return and `?`.
pub struct RestoreGuard;

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// waytty's original stderr (the terminal), kept for messages to the user
/// after fd 2 has been pointed at the log.
static SAVED_STDERR: OnceLock<OwnedFd> = OnceLock::new();

/// Point fd 2 at `log` so stray stderr output (library warnings,
/// WAYLAND_DEBUG, panics) can't land in the middle of graphics escapes.
pub fn redirect_stderr(log: &impl AsRawFd) -> io::Result<()> {
    let saved = unsafe { libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3) };
    if saved < 0 {
        return Err(io::Error::last_os_error());
    }
    let _ = SAVED_STDERR.set(unsafe { OwnedFd::from_raw_fd(saved) });
    if unsafe { libc::dup2(log.as_raw_fd(), 2) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Print a message on the user's terminal (the original stderr).
pub fn user_message(msg: &str) {
    let line = format!("{msg}\n");
    match SAVED_STDERR.get() {
        Some(fd) => write_all_blocking(fd.as_raw_fd(), line.as_bytes()),
        None => eprint!("{line}"),
    }
}

/// The thread (its tid) whose panic owns the panic hook's cleanup: the
/// first to panic. 0: none yet.
static PANIC_OWNER: AtomicI32 = AtomicI32::new(0);

/// Other threads that panicked after the owner, parked in the hook (the
/// owner ends the process).
static PANIC_WAITERS: AtomicI32 = AtomicI32::new(0);

/// Process group of the child, for the panic hook.
pub static CHILD_PGID: AtomicI32 = AtomicI32::new(0);

fn write_all_blocking(fd: RawFd, mut buf: &[u8]) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !buf.is_empty() && Instant::now() < deadline {
        let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
        if n > 0 {
            buf = &buf[n as usize..];
        } else {
            let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
            unsafe { libc::poll(&mut pfd, 1, 100) };
        }
    }
}

pub struct Tty {
    /// Read side (non-blocking).
    pub input: OwnedFd,
    /// Write side, separate open file description so it can be polled independently.
    pub output: OwnedFd,
}

fn open_tty() -> io::Result<OwnedFd> {
    let path: &CStr = c"/dev/tty";
    let fd = unsafe {
        libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK)
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[derive(Debug, Clone, Copy, Default)]
pub struct WinSize {
    pub cols: u16,
    pub rows: u16,
    pub xpixel: u16,
    pub ypixel: u16,
}

#[derive(Debug, Default)]
pub struct Probe {
    pub graphics: bool,
    pub kitty_kbd: Option<u32>,
    pub window_px: Option<(u32, u32)>,
    pub cell_px: Option<(u32, u32)>,
    pub got_da1: bool,
}

const PROBE_ID: u32 = 0x7a7931;

impl Tty {
    pub fn open() -> io::Result<Tty> {
        let input = open_tty()?;
        let output = open_tty()?;
        Ok(Tty { input, output })
    }

    /// Put the terminal in raw mode and register it for restoration.
    pub fn enter_raw(&self) -> io::Result<()> {
        let in_fd = self.input.as_raw_fd();
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(in_fd, &mut t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let orig = t;
        unsafe { libc::cfmakeraw(&mut t) };
        let dup = unsafe { libc::fcntl(self.output.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
        if dup < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(dup) };
        *RESTORE.lock().unwrap_or_else(|p| p.into_inner()) = Some(RestoreInfo {
            fd,
            termios: orig,
            modes_set: false,
            kitty_kbd: false,
            image_id: 0,
        });
        // Registered first, so a failure here still restores (harmlessly).
        if unsafe { libc::tcsetattr(in_fd, libc::TCSANOW, &t) } != 0 {
            let err = io::Error::last_os_error();
            restore_terminal();
            return Err(err);
        }
        Ok(())
    }

    /// Bytes enabling our terminal modes; records what must be undone.
    pub fn setup_modes(&self, kitty_kbd: bool, image_id: u32) -> Vec<u8> {
        if let Some(info) = RESTORE.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            info.modes_set = true;
            info.kitty_kbd = kitty_kbd;
            info.image_id = image_id;
        }
        setup_sequence(kitty_kbd)
    }

    pub fn winsize(&self) -> WinSize {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        unsafe { libc::ioctl(self.output.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) };
        WinSize { cols: ws.ws_col, rows: ws.ws_row, xpixel: ws.ws_xpixel, ypixel: ws.ws_ypixel }
    }

    /// Ask the terminal what it supports. Sends a kitty graphics query, a
    /// kitty keyboard query and pixel size queries, followed by DA1. Every
    /// terminal answers DA1, so its reply marks the end of the answers.
    /// A termination signal during it (blocked, so pending) ends it:
    /// `Interrupted`, waytty then exits with 128 + it.
    pub fn probe(&self, timeout: Duration) -> Result<Probe, Interrupted> {
        let mut q = kitty::query(PROBE_ID);
        q.extend_from_slice(b"\x1b[?u\x1b[14t\x1b[16t\x1b[c");
        write_all_blocking(self.output.as_raw_fd(), &q);

        let mut parser = Parser::new();
        let mut res = Probe::default();
        let deadline = Instant::now() + timeout;
        let mut events = Vec::new();
        let mut buf = [0u8; 4096];
        while !res.got_da1 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            if let Some(sig) = take_termination_signal() {
                return Err(Interrupted(sig));
            }
            let mut pfd = libc::pollfd { fd: self.input.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let slice = left.as_millis().clamp(1, 50) as i32;
            let r = unsafe { libc::poll(&mut pfd, 1, slice) };
            if r <= 0 {
                continue;
            }
            let n = unsafe { libc::read(self.input.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                continue;
            }
            parser.feed(&buf[..n as usize], &mut events);
            for ev in events.drain(..) {
                match ev {
                    TermEvent::GraphicsReply { id: PROBE_ID, message } => {
                        res.graphics = message == "OK"
                    }
                    TermEvent::KeyboardFlags(f) => res.kitty_kbd = Some(f),
                    TermEvent::WindowPixels { width, height } => res.window_px = Some((width, height)),
                    TermEvent::CellPixels { width, height } => res.cell_px = Some((width, height)),
                    TermEvent::DeviceAttributes => res.got_da1 = true,
                    _ => {}
                }
            }
        }
        Ok(res)
    }
}

/// A termination signal (the number) stopped the terminal probe.
#[derive(Debug)]
pub struct Interrupted(pub i32);

/// The termination signals waytty handles: one of them makes it quit with
/// 128 + it.
pub const TERMINATION_SIGNALS: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

/// Dequeue a pending (blocked) termination signal, if any.
fn take_termination_signal() -> Option<i32> {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in TERMINATION_SIGNALS {
            libc::sigaddset(&mut set, sig);
        }
        let zero = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        let sig = libc::sigtimedwait(&set, std::ptr::null_mut(), &zero);
        (sig > 0).then_some(sig)
    }
}

/// Install a panic hook that restores the terminal, stops the child's whole
/// session (the same teardown as a normal exit: descendants, tagged
/// processes, SIGTERM, grace period, SIGKILL; allocation-free and bounded),
/// removes waytty's private runtime dirs and reports the panic (in the log,
/// and briefly on the terminal).
///
/// The first thread to panic owns all of that, and then ends the process
/// (status 101, a panic's), whichever thread it is: the session is gone, so
/// the main loop must not go on (after a GNOME or PipeWire thread's panic,
/// say), and nothing unwinds into code that expects a live session. Another
/// thread panicking while the owner's cleanup runs reports its panic and
/// parks until the owner ends the process: it neither skips nor races that
/// cleanup.
pub fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let me = unsafe { libc::gettid() };
        match PANIC_OWNER.compare_exchange(0, me, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => {}
            // The owner's cleanup panicked (Rust aborts on that anyway).
            Err(owner) if owner == me => {
                tracing::error!("panic: {info}");
                prev(info);
                return;
            }
            Err(owner) => {
                tracing::error!("panic: {info} (the panic on thread {owner} cleans up and ends waytty; this thread waits)");
                PANIC_WAITERS.fetch_add(1, Ordering::SeqCst);
                loop {
                    std::thread::park();
                }
            }
        }
        #[cfg(debug_assertions)]
        debug_panic_hold();
        restore_terminal();
        let pgid = CHILD_PGID.swap(0, Ordering::Relaxed);
        if pgid > 0 {
            crate::session::terminate_session(pgid, crate::session::TEARDOWN_GRACE, false);
        }
        // The processes are gone (or were never started). Unmounts whatever
        // is still mounted: the watchdog's answer isn't waited for here.
        crate::session::unmount_unless_confirmed();
        #[cfg(debug_assertions)]
        debug_slow_cleanup();
        crate::session::remove_runtime_dirs();
        tracing::error!("panic: {info}");
        prev(info);
        user_message(&format!("waytty: panicked: {info}"));
        if PANIC_WAITERS.load(Ordering::SeqCst) > 0 {
            tracing::error!("other threads panicked too");
        }
        unsafe { libc::_exit(101) };
    }));
}

/// Before the process exits normally: if another thread's panic owns the
/// cleanup (see `install_panic_hook`), wait for it to end the process (with
/// 101) instead of exiting with another status in the middle of it. A
/// panic on a GNOME or PipeWire thread stops the session, so the main loop
/// ends on its own soon after; it must not decide the exit.
pub fn yield_to_panic() {
    let owner = PANIC_OWNER.load(Ordering::SeqCst);
    if owner != 0 && owner != unsafe { libc::gettid() } {
        tracing::info!("waiting for the panic on thread {owner} to end waytty");
        loop {
            std::thread::park();
        }
    }
}

/// Debug builds: with `WAYTTY_DEBUG_PANIC_THREADS=other`, the panic hook's
/// cleanup takes 3 s longer once the session is stopped, so the main loop,
/// which ends with it, finishes its own teardown first and must wait.
#[cfg(debug_assertions)]
fn debug_slow_cleanup() {
    if std::env::var_os("WAYTTY_DEBUG_PANIC_THREADS").is_some_and(|v| v == "other") {
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// Debug builds: with `WAYTTY_DEBUG_PANIC_THREADS=1`, the panic hook's owner
/// waits until a second thread has entered the hook too (at most 2 s), so
/// both panics overlap for sure.
#[cfg(debug_assertions)]
fn debug_panic_hold() {
    if std::env::var_os("WAYTTY_DEBUG_PANIC_THREADS").is_none_or(|v| v != "1") {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while PANIC_WAITERS.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
}
