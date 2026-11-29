//! waytty: a Wayland compositor whose output is a terminal.

mod backend;
mod compositor;
mod direct;
mod gnome;
mod guest;
mod handlers;
mod input;
mod keymap;
mod kitty;
mod parser;
mod pick;
mod profile;
mod readback;
mod session;
mod state;
mod tty;
mod update;
mod wmdefault;
mod writer;
mod xkb_fallback;

use std::ffi::OsString;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::{Parser as ClapParser, ValueEnum};
use smithay::reexports::{
    calloop::{
        EventLoop,
        signals::Signal,
    },
    wayland_server::Display,
};

use crate::backend::TermBackend;
use crate::session::Desktop;
use crate::state::{Options, State};

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum GraphicsMode {
    /// Probe the terminal and refuse to start if it lacks kitty graphics.
    Auto,
    /// Assume kitty graphics support without probing.
    Kitty,
}

/// A Wayland compositor that renders to the terminal using the kitty graphics
/// protocol. Spawns COMMAND (or the --desktop preset) with WAYLAND_DISPLAY
/// pointing at it and exits when it exits. With neither, runs your own
/// desktop (see --desktop); `--desktop gnome` instead runs
/// GNOME Shell headless and shows it through its remote-desktop API. The
/// session is isolated from your real one unless --no-isolate. Press
/// Ctrl+Alt+Shift+Q to quit.
#[derive(ClapParser, Debug)]
#[command(
    name = "waytty",
    version,
    about,
    long_about = None,
    trailing_var_arg = true,
    after_help = "Isolation (the default): every session, desktop or COMMAND, gets private XDG \
config/data/state/cache dirs in ~/.local/state/waytty/isolate/<name>/ (kept between runs), \
its own D-Bus session bus and runtime dir, and no logind session. Your ~/.config, \
~/.local/share, ~/.local/state and ~/.cache, your autostart apps and your settings are \
not used. Not isolated: other files in your home directory (apps can read and write them), \
the system bus, and the machine itself (Plasma's Shut Down powers it off).\n\n\
Press Ctrl+Alt+Shift+Q to quit. Examples: waytty, waytty --desktop kde, waytty -- labwc"
)]
struct Cli {
    /// Run a desktop preset instead of COMMAND [default: `desktop=NAME` in
    /// ~/.config/waytty/desktop, else the desktop of your own graphical
    /// login, else the first installed of kde, gnome, labwc, sway, weston].
    #[arg(long, value_enum, conflicts_with = "command")]
    desktop: Option<Desktop>,

    /// Isolate the session (the default; accepted for compatibility).
    #[arg(long)]
    isolate: bool,

    /// Share your real XDG config/data/state/cache dirs, session bus and
    /// runtime dir with the nested session. It then runs your autostart apps
    /// and can rewrite your real settings (a nested Plasma can damage your
    /// own Plasma). The logind detachment, and GNOME's lock, idle and suspend
    /// safeguards, still apply.
    #[arg(long, conflicts_with = "isolate")]
    no_isolate: bool,

    /// Don't check for or install a newer release on start (also
    /// WAYTTY_NO_UPDATE=1). Release builds otherwise check GitHub at most
    /// once an hour and update themselves.
    #[arg(long)]
    no_update: bool,

    /// Graphics protocol selection.
    #[arg(long, value_enum, default_value_t = GraphicsMode::Auto)]
    graphics: GraphicsMode,

    /// Upper bound on frames per second sent to the terminal.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=240))]
    max_fps: u32,

    /// Render the desktop at this fraction of the terminal's pixel size
    /// (0.25-1); the terminal scales it up to fill the window. Fewer pixels
    /// to read, compress and send: try 0.5 for a big window on a slow link.
    #[arg(long, default_value_t = 1.0, value_parser = parse_scale)]
    scale: f64,

    /// Frames that may be on their way to the terminal at once (1 waits for
    /// each frame's acknowledgement before starting the next).
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u32).range(1..=8))]
    frames_in_flight: u32,

    /// zlib compression level for pixel data (0-9; 1 is fast and usually best).
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(0..=9))]
    zlib_level: u32,

    /// XKB layout presented to clients.
    #[arg(long, default_value = "us")]
    xkb_layout: String,

    /// XKB variant presented to clients.
    #[arg(long, default_value = "")]
    xkb_variant: String,

    /// XKB options presented to clients.
    #[arg(long)]
    xkb_options: Option<String>,

    /// Log file for waytty and the child's stdout/stderr, created with mode
    /// 0600 [default: $XDG_RUNTIME_DIR/waytty-<pid>.log].
    #[arg(long)]
    log: Option<PathBuf>,

    /// How long to wait for the terminal to answer capability queries, in ms.
    #[arg(long, default_value_t = 3000)]
    probe_timeout: u64,

    /// Don't set WLR_BACKENDS/WLR_RENDERER/WLR_NO_HARDWARE_CURSORS for the child.
    #[arg(long)]
    no_wlr_env: bool,

    /// Command to run inside waytty, e.g. `labwc`.
    #[arg(num_args = 1.., value_name = "COMMAND")]
    command: Vec<OsString>,
}

/// Signals the event loop handles (through a signalfd).
const HANDLED_SIGNALS: [Signal; 6] =
    [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP, Signal::SIGQUIT, Signal::SIGWINCH, Signal::SIGCHLD];

/// Block the handled signals in this thread, so every thread started later
/// inherits the mask. A signalfd only sees a process-directed signal while
/// every thread blocks it: the kernel delivers it to any thread that
/// doesn't, where SIGWINCH and SIGCHLD are ignored and the termination
/// signals kill waytty with the terminal left raw. zbus (the desktop
/// picker's logind query, GNOME's D-Bus calls) starts threads that live
/// until exit, so this must run before any D-Bus connection is made.
/// Children get a clean mask: std's spawn and the session's pre_exec reset it.
fn block_signals() {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in HANDLED_SIGNALS {
            libc::sigaddset(&mut set, sig as libc::c_int);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}

fn main() {
    // The session's watchdog (see `session::watchdog`), started by waytty.
    let mut args = std::env::args_os();
    if args.nth(1).is_some_and(|a| a == session::WATCHDOG_ARG) {
        session::watchdog(args.collect());
    }
    profile::init();
    let cli = Cli::parse();
    // Before the terminal is touched; re-executes on success.
    let update_note = update::maybe_update(cli.no_update);
    profile::mark("update_check");
    // Before any thread exists (see block_signals).
    block_signals();
    let mut cleanup = Cleanup::default();
    let code = match run(cli, update_note, &mut cleanup) {
        Ok(code) => {
            tty::restore_terminal();
            code
        }
        Err(e) => {
            tty::restore_terminal();
            tracing::error!("{e:#}");
            tty::user_message(&format!("waytty: {e:#}"));
            1
        }
    };
    // Another thread's panic decides the exit (101), after its cleanup.
    tty::yield_to_panic();
    // The panic hook does the same after its teardown.
    session::remove_runtime_dirs();
    std::process::exit(code);
}

/// Release binaries don't link libpipewire: a stub loads it on first use and
/// aborts if that fails. Load it up front so a missing library is a clean
/// error. In a normal build it is already linked and this is a no-op.
fn require_libpipewire() -> anyhow::Result<()> {
    let name = c"libpipewire-0.3.so.0";
    let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
    if handle.is_null() {
        bail!(
            "--desktop gnome needs libpipewire-0.3.so.0 \
             (Debian/Ubuntu: libpipewire-0.3-0, Fedora: pipewire-libs, Arch: libpipewire)"
        );
    }
    Ok(())
}

/// KWin 6.8 dropped its QPainter renderer: nested, it composites with OpenGL
/// only, and only if the host offers linux-dmabuf naming a render node it can
/// open. Without that it quits ("The used windowing system requires
/// compositing") and the screen stays black. So for Plasma 6.8+, waytty
/// offers linear dmabufs on the first usable render node and reads them with
/// the CPU. KWin 6.7 and older keep QPainter: offered dmabuf, they switch to
/// OpenGL, which can come out black (seen on virtio-gpu), so they aren't.
fn kde_render_node() -> Option<libc::dev_t> {
    match kwin_version() {
        Some(v) if v < (6, 8) => {
            tracing::info!("KDE: KWin {}.{} renders with QPainter; not offering linux-dmabuf", v.0, v.1);
            return None;
        }
        _ => {}
    }
    match state::find_render_node() {
        Some((path, dev)) => {
            tracing::info!("KDE: using render node {} for KWin", path.display());
            Some(dev)
        }
        None => {
            tracing::warn!(
                "KDE: no usable /dev/dri/renderD* node; KWin 6.8 and newer need one when nested \
                 and will show a black screen"
            );
            None
        }
    }
}

/// KWin's (major, minor) version from `kwin_wayland --version`.
fn kwin_version() -> Option<(u32, u32)> {
    let out = std::process::Command::new("kwin_wayland").arg("--version").output().ok()?;
    parse_kwin_version(&String::from_utf8_lossy(&out.stdout))
}

/// Parse "kwin 6.7.5" (or "kwin_wayland 6.8.0") into (6, 7).
fn parse_kwin_version(s: &str) -> Option<(u32, u32)> {
    let ver = s.split_whitespace().nth(1)?;
    let mut it = ver.split('.').map(|n| n.parse::<u32>().ok());
    Some((it.next()??, it.next()??))
}

fn parse_scale(s: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(v) if (0.25..=1.0).contains(&v) => Ok(v),
        _ => Err("expected a number from 0.25 to 1".into()),
    }
}

/// Runtime dirs made for this run (`session::remove_runtime_dirs` removes
/// them on exit).
#[derive(Default)]
struct Cleanup {
    private_runtime: Option<PathBuf>,
    /// The nested session's own runtime dir (isolated sessions and GNOME).
    child_runtime: Option<PathBuf>,
}

fn run(cli: Cli, update_note: Option<String>, cleanup: &mut Cleanup) -> anyhow::Result<i32> {
    // Every session is isolated unless --no-isolate: a nested desktop on the
    // user's own config rewrites it (a nested Plasma damaged a live Plasma
    // session that way), runs their autostart apps, and shares dconf, GOA,
    // Evolution and Tracker data with their real session.
    let mut notes: Vec<String> = update_note.into_iter().collect();
    let desktop = match cli.desktop {
        None if cli.command.is_empty() => {
            let (d, why) = pick::default_desktop()?;
            notes.push(format!("desktop: {} ({why})", d.name()));
            Some(d)
        }
        d => d,
    };
    let isolate = !cli.no_isolate;
    if !isolate {
        tty::user_message(
            "waytty: warning: --no-isolate: the nested session uses your real config, data, state and cache dirs",
        );
    }
    let (mut launch, launch_notes) = session::launch(desktop, &cli.command, isolate)?;
    notes.extend(launch_notes);
    cleanup.private_runtime = session::ensure_runtime_dir()?;

    let (log_path, exclusive) = match &cli.log {
        Some(p) => (p.clone(), false),
        None => (session::default_log_path(cleanup.private_runtime.is_some())?, true),
    };
    let log_file = session::open_log(&log_path, exclusive)?;
    let child_log = log_file.try_clone()?;
    // From here on, stray stderr output goes to the log, never the terminal.
    tty::redirect_stderr(&log_file).context("redirecting stderr to the log")?;
    let env_filter = tracing_subscriber::EnvFilter::try_from_env("WAYTTY_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(log_file))
        .init();
    profile::log_ready();
    if let Some(d) = &cleanup.private_runtime {
        tracing::info!("XDG_RUNTIME_DIR was not set; using private {}", d.display());
    }
    for note in &notes {
        tracing::info!("{note}");
    }
    if !isolate {
        tracing::warn!("--no-isolate: the nested session uses your real XDG config/data/state/cache dirs");
    }
    // What runs killed before they could clean up left behind. Before this
    // run's session dir exists: one left with our pid is a leftover.
    session::sweep_stale_session_dirs();
    if isolate && desktop != Some(Desktop::Gnome) {
        let rt = session::child_runtime_dir()?;
        launch.env.push(("XDG_RUNTIME_DIR".into(), rt.clone().into_os_string()));
        cleanup.child_runtime = Some(rt);
    }
    session::become_subreaper();

    let gnome_opts = gnome::Options {
        xkb_layout: cli.xkb_layout.clone(),
        xkb_variant: cli.xkb_variant.clone(),
        xkb_options: cli.xkb_options.clone(),
        max_fps: cli.max_fps,
        isolate,
    };
    if desktop == Some(Desktop::Gnome) {
        require_libpipewire()?;
        cleanup.child_runtime = Some(gnome::prepare(&mut launch, &gnome_opts)?);
    }

    // calloop delivers the signals through a signalfd; they have been
    // blocked since startup (block_signals), so a signal during the probe
    // can't kill us with the terminal left raw. They are handled once the
    // event loop runs. Dropped, they are made harmless (see QuietSignals).
    let signals = guest::QuietSignals::new(&HANDLED_SIGNALS)?;
    tty::install_panic_hook();

    let tty = tty::Tty::open().context("a controlling terminal (/dev/tty) is required")?;
    if unsafe { libc::isatty(tty.input.as_raw_fd()) } != 1 {
        bail!("/dev/tty is not a terminal");
    }
    tty.enter_raw().context("failed to put the terminal in raw mode")?;
    // Restores on every return path below, including `?`.
    let _restore = tty::RestoreGuard;

    // Live capability probe. Never trust environment variables alone: over
    // SSH, TERM and friends say little about the terminal on the other end.
    profile::mark("session_prepared");
    let probe = match tty.probe(Duration::from_millis(cli.probe_timeout)) {
        Ok(p) => p,
        // Stopped by a signal: 128 + it, as later on.
        Err(tty::Interrupted(sig)) => {
            tracing::info!("received signal {sig} during the terminal probe, exiting");
            return Ok(128 + sig);
        }
    };
    profile::mark("terminal_probe");
    tracing::info!(?probe, "terminal probe");
    if cli.graphics == GraphicsMode::Auto && !probe.graphics {
        tty::restore_terminal();
        if probe.got_da1 {
            bail!(
                "this terminal does not support the kitty graphics protocol \
                 (use --graphics kitty to force; inside tmux enable allow-passthrough)"
            );
        }
        bail!("no reply from the terminal to capability queries; use --graphics kitty to force");
    }

    let ws = tty.winsize();
    let (mut w, mut h) = (ws.xpixel as u32, ws.ypixel as u32);
    if w == 0 || h == 0 {
        if let Some((pw, ph)) = probe.window_px {
            (w, h) = (pw, ph);
        } else if let Some((cw, ch)) = probe.cell_px {
            (w, h) = (cw * ws.cols as u32, ch * ws.rows as u32);
        }
    }
    if w == 0 || h == 0 {
        bail!("could not determine the terminal size in pixels");
    }
    tracing::info!("terminal is {}x{} cells, {w}x{h} px", ws.cols, ws.rows);

    let kitty_kbd = probe.kitty_kbd.is_some();
    if !kitty_kbd {
        tracing::warn!("terminal lacks the kitty keyboard protocol; using legacy key input");
    }
    let mut term = TermBackend::new(tty, (w, h), cli.scale, cli.max_fps, cli.zlib_level, kitty_kbd)?;
    if term.size != (w, h) {
        tracing::info!("output is {}x{} (--scale {})", term.size.0, term.size.1, cli.scale);
    }
    term.max_in_flight = cli.frames_in_flight as usize;
    if let Some(cell) = probe.cell_px {
        term.set_cell_px(cell);
    }
    let setup = term.tty.setup_modes(kitty_kbd, term.image_id);
    term.writer.push(setup);

    launch.runtime_dir = cleanup.child_runtime.clone().or_else(|| cleanup.private_runtime.clone());
    let (mut child, gate) = launch.command(&child_log)?;
    if desktop == Some(Desktop::Gnome) {
        return gnome::run(term, signals, child, gate, &gnome_opts);
    }

    let event_loop: EventLoop<'static, State> = EventLoop::try_new()?;
    let display: Display<State> = Display::new()?;
    let opts = Options {
        xkb_layout: cli.xkb_layout.clone(),
        xkb_variant: cli.xkb_variant.clone(),
        xkb_options: cli.xkb_options.clone(),
        repeat_delay: 600,
        // Repeat comes from the terminal's own key-repeat events.
        repeat_rate: 0,
        // WAYTTY_DMABUF=1 offers it to any session, 0 to none (for testing).
        dmabuf_device: match std::env::var("WAYTTY_DMABUF").as_deref() {
            Ok("1") => state::find_render_node().map(|(_, dev)| dev),
            Ok("0") => None,
            _ if desktop == Some(Desktop::Kde) => kde_render_node(),
            _ => None,
        },
    };
    let mut state = State::new(display, event_loop.handle(), event_loop.get_signal(), term, &opts)?;
    tracing::info!("listening on WAYLAND_DISPLAY={}", state.socket_name.to_string_lossy());
    if let Some(rt) = &cleanup.private_runtime {
        // Removed with waytty's private runtime dir if still there.
        let mut lock = state.socket_name.clone();
        lock.push(".lock");
        session::register_runtime_file(rt.join(&state.socket_name));
        session::register_runtime_file(rt.join(lock));
    }

    match &cleanup.child_runtime {
        Some(rt) => {
            session::link_socket(rt, &state.socket_name)?;
            child.env("WAYLAND_DISPLAY", session::ISOLATED_SOCKET);
        }
        None => {
            child.env("WAYLAND_DISPLAY", &state.socket_name);
        }
    }
    child.env("XDG_SESSION_TYPE", "wayland");
    if !cli.no_wlr_env {
        for (k, v) in [("WLR_BACKENDS", "wayland"), ("WLR_RENDERER", "pixman"), ("WLR_NO_HARDWARE_CURSORS", "1")] {
            if std::env::var_os(k).is_none() {
                child.env(k, v);
            }
        }
    }
    guest::run(event_loop, &mut state, signals, child, gate)
}

#[cfg(test)]
mod tests {
    use super::parse_kwin_version;

    #[test]
    fn kwin_versions() {
        assert_eq!(parse_kwin_version("kwin 6.7.5\n"), Some((6, 7)));
        assert_eq!(parse_kwin_version("kwin_wayland 6.8.0"), Some((6, 8)));
        assert_eq!(parse_kwin_version("kwin 6.10"), Some((6, 10)));
        assert_eq!(parse_kwin_version("garbage"), None);
        assert_eq!(parse_kwin_version(""), None);
    }

    /// Threads started after block_signals (zbus's, for one) must not take
    /// SIGWINCH and the others away from the event loop's signalfd.
    #[test]
    fn later_threads_block_handled_signals() {
        super::block_signals();
        let blocked = std::thread::spawn(|| unsafe {
            let mut cur: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut cur);
            super::HANDLED_SIGNALS.iter().all(|&s| libc::sigismember(&cur, s as libc::c_int) == 1)
        })
        .join()
        .unwrap();
        assert!(blocked);
    }
}
