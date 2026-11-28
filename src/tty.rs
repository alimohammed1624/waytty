//! Controlling-terminal handling: raw mode, terminal modes, capability
//! probing, size queries and guaranteed restoration.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Mutex;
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
    fd: RawFd,
    termios: libc::termios,
    modes_set: bool,
    kitty_kbd: bool,
    image_id: u32,
}

static RESTORE: Mutex<Option<RestoreInfo>> = Mutex::new(None);

/// Restore the terminal. Safe to call multiple times and from the panic hook.
pub fn restore_terminal() {
    let guard = match RESTORE.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(_) => return,
    };
    let mut guard = guard;
    if let Some(info) = guard.take() {
        if info.modes_set {
            write_all_blocking(info.fd, &teardown_sequence(info.kitty_kbd, info.image_id));
        }
        unsafe {
            libc::tcsetattr(info.fd, libc::TCSAFLUSH, &info.termios);
        }
    }
}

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
        let fd = self.input.as_raw_fd();
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let orig = t;
        unsafe { libc::cfmakeraw(&mut t) };
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        *RESTORE.lock().unwrap() = Some(RestoreInfo {
            fd: self.output.as_raw_fd(),
            termios: orig,
            modes_set: false,
            kitty_kbd: false,
            image_id: 0,
        });
        Ok(())
    }

    /// Bytes enabling our terminal modes; records what must be undone.
    pub fn setup_modes(&self, kitty_kbd: bool, image_id: u32) -> Vec<u8> {
        if let Some(info) = RESTORE.lock().unwrap().as_mut() {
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
    pub fn probe(&self, timeout: Duration) -> io::Result<Probe> {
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
            let mut pfd = libc::pollfd { fd: self.input.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let r = unsafe { libc::poll(&mut pfd, 1, left.as_millis().max(1) as i32) };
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

/// Install a panic hook that restores the terminal before printing the panic.
pub fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        tracing::error!("panic: {info}");
        prev(info);
    }));
}
