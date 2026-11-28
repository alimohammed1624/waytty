//! waytty: a Wayland compositor whose output is a terminal.

mod backend;
mod handlers;
mod input;
mod keymap;
mod kitty;
mod parser;
mod session;
mod state;
mod tty;
mod writer;

use std::ffi::OsString;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::{Parser as ClapParser, ValueEnum};
use smithay::reexports::{
    calloop::{
        EventLoop, Interest, Mode as CMode, PostAction,
        generic::Generic,
        signals::{Signal, Signals},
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
/// pointing at it and exits when it exits. Press Ctrl+Alt+Shift+Q to quit.
#[derive(ClapParser, Debug)]
#[command(
    name = "waytty",
    version,
    about,
    long_about = None,
    trailing_var_arg = true,
    after_help = "Press Ctrl+Alt+Shift+Q to quit. Examples: waytty --desktop kde, waytty -- labwc"
)]
struct Cli {
    /// Run a desktop preset instead of COMMAND.
    #[arg(long, value_enum, conflicts_with = "command")]
    desktop: Option<Desktop>,

    /// Give the nested session private XDG config/data/state/cache dirs under
    /// waytty's state dir (~/.local/state/waytty/isolate/<name>).
    #[arg(long)]
    isolate: bool,

    /// Graphics protocol selection.
    #[arg(long, value_enum, default_value_t = GraphicsMode::Auto)]
    graphics: GraphicsMode,

    /// Upper bound on frames per second sent to the terminal.
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=240))]
    max_fps: u32,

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
    #[arg(required_unless_present = "desktop", num_args = 1.., value_name = "COMMAND")]
    command: Vec<OsString>,
}

fn main() {
    let cli = Cli::parse();
    if cli.desktop == Some(Desktop::Gnome) {
        eprintln!("waytty: --desktop gnome is not yet supported");
        std::process::exit(1);
    }
    let mut private_runtime = None;
    let code = match run(cli, &mut private_runtime) {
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
    if let Some(dir) = private_runtime {
        let _ = std::fs::remove_dir_all(dir);
    }
    std::process::exit(code);
}

fn run(cli: Cli, private_runtime: &mut Option<PathBuf>) -> anyhow::Result<i32> {
    let launch = session::launch(cli.desktop, &cli.command, cli.isolate)?;
    *private_runtime = session::ensure_runtime_dir()?;

    let (log_path, exclusive) = match &cli.log {
        Some(p) => (p.clone(), false),
        None => (session::default_log_path(private_runtime.is_some())?, true),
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
    if let Some(d) = private_runtime {
        tracing::info!("XDG_RUNTIME_DIR was not set; using private {}", d.display());
    }
    session::become_subreaper();

    // Block the termination signals (calloop delivers them through a
    // signalfd) before the terminal goes raw, so a signal during the probe
    // can't kill us with the terminal left raw. They are handled once the
    // event loop runs.
    let signals = Signals::new(&[
        Signal::SIGINT,
        Signal::SIGTERM,
        Signal::SIGHUP,
        Signal::SIGQUIT,
        Signal::SIGWINCH,
        Signal::SIGCHLD,
    ])?;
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
    let probe = tty.probe(Duration::from_millis(cli.probe_timeout))?;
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
    let mut term = TermBackend::new(tty, (w, h), cli.max_fps, cli.zlib_level, kitty_kbd)?;
    let setup = term.tty.setup_modes(kitty_kbd, term.image_id);
    term.writer.push(setup);

    let mut event_loop: EventLoop<'static, State> = EventLoop::try_new()?;
    let display: Display<State> = Display::new()?;
    let opts = Options {
        xkb_layout: cli.xkb_layout.clone(),
        xkb_variant: cli.xkb_variant.clone(),
        xkb_options: cli.xkb_options.clone(),
        repeat_delay: 600,
        // Repeat comes from the terminal's own key-repeat events.
        repeat_rate: 0,
    };
    let mut state = State::new(display, event_loop.handle(), event_loop.get_signal(), term, &opts)?;
    tracing::info!("listening on WAYLAND_DISPLAY={}", state.socket_name.to_string_lossy());

    // Terminal input.
    let input_fd = state.term.tty.input.try_clone()?;
    event_loop
        .handle()
        .insert_source(Generic::new(input_fd, Interest::READ, CMode::Level), |_, fd, state: &mut State| {
            let mut buf = [0u8; 16384];
            let mut events = Vec::new();
            loop {
                let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    state.term.parser.feed(&buf[..n as usize], &mut events);
                    state.term.last_input = std::time::Instant::now();
                    if (n as usize) < buf.len() {
                        break;
                    }
                } else if n == 0 {
                    tracing::info!("terminal closed");
                    state.loop_signal.stop();
                    state.quit_requested = true;
                    break;
                } else {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    if err.kind() != std::io::ErrorKind::WouldBlock {
                        tracing::warn!("terminal read failed: {err}");
                        state.loop_signal.stop();
                        state.quit_requested = true;
                    }
                    break;
                }
            }
            for ev in events {
                state.handle_term_event(ev);
            }
            Ok(PostAction::Continue)
        })
        .map_err(|e| anyhow::anyhow!("insert tty source: {e}"))?;

    // Terminal output: only polled while there is queued data.
    let output_fd = state.term.tty.output.try_clone()?;
    let token = event_loop
        .handle()
        .insert_source(Generic::new(output_fd, Interest::WRITE, CMode::Level), |_, _, state: &mut State| {
            state.term.kick_writer();
            Ok(PostAction::Continue)
        })
        .map_err(|e| anyhow::anyhow!("insert writer source: {e}"))?;
    state.term.writer_token = Some(token);

    // Signals.
    event_loop
        .handle()
        .insert_source(signals, |ev, _, state: &mut State| match ev.signal() {
            Signal::SIGWINCH => state.on_sigwinch(),
            Signal::SIGCHLD => state.reap_children(),
            sig => {
                tracing::info!("received {sig:?}, shutting down");
                state.quit_requested = true;
                state.loop_signal.stop();
            }
        })
        .map_err(|e| anyhow::anyhow!("insert signal source: {e}"))?;

    // Child.
    let mut cmd = Command::new(&launch.argv[0]);
    cmd.args(&launch.argv[1..])
        .envs(launch.env.iter().map(|(k, v)| (k, v)))
        .env("WAYLAND_DISPLAY", &state.socket_name)
        .env("XDG_SESSION_TYPE", "wayland")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::from(child_log.try_clone()?))
        .stderr(Stdio::from(child_log));
    if !cli.no_wlr_env {
        for (k, v) in [("WLR_BACKENDS", "wayland"), ("WLR_RENDERER", "pixman"), ("WLR_NO_HARDWARE_CURSORS", "1")] {
            if std::env::var_os(k).is_none() {
                cmd.env(k, v);
            }
        }
    }
    unsafe {
        cmd.pre_exec(|| {
            // Own session and process group: the child must never touch our
            // terminal, and on exit the whole group is stopped together.
            libc::setsid();
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("failed to start {}", launch.argv[0].to_string_lossy()))?;
    let pgid = child.id() as i32;
    state.child_pid = Some(pgid);
    tty::CHILD_PGID.store(pgid, Ordering::Relaxed);
    tracing::info!(pid = child.id(), "spawned {:?}", launch.argv);

    state.term.kick_writer();

    while !state.quit_requested && state.exit_code.is_none() {
        let timeout = state.term.next_timeout();
        let writer_busy = state.term.writer.pending() > 0;
        state.set_writer_polling(writer_busy);
        if let Err(e) = event_loop.dispatch(timeout, &mut state) {
            tracing::error!("event loop error: {e}");
            break;
        }
        state.tick();
        let _ = state.display_handle.flush_clients();
    }

    let s = state.term.stats;
    tracing::info!(
        frames = s.frames,
        full_frames = s.full_frames,
        bytes = s.frame_bytes,
        avg = s.frame_bytes.checked_div(s.frames).unwrap_or(0),
        total_written = state.term.writer.total_written,
        "exiting"
    );

    // Leave the terminal in a sane state: finish the escape sequence in
    // progress, drop the rest, then restore modes (which also closes any
    // escape or chunked transfer the flush couldn't finish).
    let dropped = state.term.writer.abandon_queue();
    state.term.writer.flush_blocking(Duration::from_secs(2));
    if !dropped && state.term.writer.pending() == 0 {
        state.term.drain_ack(Duration::from_millis(500));
    }
    tty::restore_terminal();

    // Stop the whole session, also when the child itself already exited:
    // desktops leave dozens of helpers behind.
    session::terminate_session(pgid, Duration::from_secs(3));
    tty::CHILD_PGID.store(0, Ordering::Relaxed);
    Ok(state.exit_code.unwrap_or(0))
}

impl State {
    fn set_writer_polling(&mut self, on: bool) {
        if on == self.term.writer_enabled {
            return;
        }
        if let Some(token) = self.term.writer_token {
            let r = if on { self.loop_handle.enable(&token) } else { self.loop_handle.disable(&token) };
            if r.is_ok() {
                self.term.writer_enabled = on;
            }
        }
    }

    fn on_sigwinch(&mut self) {
        let ws = self.term.tty.winsize();
        if ws.xpixel > 0 && ws.ypixel > 0 {
            self.apply_resize(ws.xpixel as u32, ws.ypixel as u32);
        } else {
            // Ask the terminal; the replies are handled in handle_term_event.
            self.term.awaiting_cell_size = true;
            self.term.writer.push(b"\x1b[14t\x1b[16t".to_vec());
            self.term.kick_writer();
        }
    }

    fn reap_children(&mut self) {
        loop {
            let mut status = 0;
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid <= 0 {
                break;
            }
            if Some(pid) == self.child_pid {
                let code = if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else if libc::WIFSIGNALED(status) {
                    128 + libc::WTERMSIG(status)
                } else {
                    1
                };
                tracing::info!("child exited with {code}");
                self.exit_code = Some(code);
                self.loop_signal.stop();
            }
        }
    }
}
