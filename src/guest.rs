//! What runs behind the terminal. A [`Guest`] is a frame source plus an input
//! sink: the Smithay compositor (nested desktops and plain Wayland clients)
//! and the GNOME remote-desktop client both implement it, and share the
//! terminal backend, the input translation and the event loop below.

use std::collections::HashSet;
use std::os::fd::AsRawFd;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::Context;
use smithay::reexports::calloop::{
    EventLoop, EventSource, Interest, LoopSignal, Mode as CMode, Poll, PostAction, Readiness, Token, TokenFactory,
    generic::Generic,
    signals::{Signal, Signals},
};

use crate::backend::TermBackend;
use crate::input;
use crate::parser::MouseAction;
use crate::{session, tty};

/// waytty's `Signals` (calloop's signalfd source; the signals are blocked
/// from startup on), made harmless when dropped. Dropping `Signals`
/// unblocks its signals; a termination signal still pending then (an SSH
/// drop sends SIGHUP twice, a second Ctrl+C during teardown) would kill
/// waytty before it removes its runtime dirs and exits with the code it
/// already decided on. So, first, the termination signals are ignored for
/// the rest of the process's life (pending ones are discarded with that):
/// whichever way the event loop goes (a return, `?`), there is no window.
pub struct QuietSignals(Signals);

impl QuietSignals {
    pub fn new(signals: &[Signal]) -> smithay::reexports::calloop::Result<QuietSignals> {
        Signals::new(signals).map(QuietSignals)
    }
}

impl Drop for QuietSignals {
    fn drop(&mut self) {
        for sig in tty::TERMINATION_SIGNALS {
            unsafe { libc::signal(sig, libc::SIG_IGN) };
        }
    }
}

impl EventSource for QuietSignals {
    type Event = <Signals as EventSource>::Event;
    type Metadata = <Signals as EventSource>::Metadata;
    type Ret = <Signals as EventSource>::Ret;
    type Error = <Signals as EventSource>::Error;

    fn process_events<C>(&mut self, readiness: Readiness, token: Token, callback: C) -> Result<PostAction, Self::Error>
    where
        C: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        self.0.process_events(readiness, token, callback)
    }

    fn register(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> smithay::reexports::calloop::Result<()> {
        self.0.register(poll, factory)
    }

    fn reregister(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> smithay::reexports::calloop::Result<()> {
        self.0.reregister(poll, factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> smithay::reexports::calloop::Result<()> {
        self.0.unregister(poll)
    }
}

/// State every guest has: the terminal and the session's lifecycle.
pub struct Core {
    pub term: TermBackend,
    pub loop_signal: LoopSignal,
    pub child_pid: Option<i32>,
    pub exit_code: Option<i32>,
    pub quit_requested: bool,
    /// The termination signal that made waytty quit, if one did: then it
    /// exits with 128 + it (unless the command's exit status came first).
    pub signal: Option<i32>,
    /// A fatal error to report once the terminal is restored.
    pub fatal: Option<String>,
    /// evdev keycodes currently held down, as the guest sees them.
    pub pressed_keys: HashSet<u32>,
    /// Map keys by physical position (the guest's layout matches the local one).
    pub prefer_base_layout: bool,
}

impl Core {
    pub fn new(term: TermBackend, loop_signal: LoopSignal, prefer_base_layout: bool) -> Self {
        Core {
            term,
            loop_signal,
            child_pid: None,
            exit_code: None,
            quit_requested: false,
            signal: None,
            fatal: None,
            pressed_keys: HashSet::new(),
            prefer_base_layout,
        }
    }

    pub fn quit(&mut self) {
        self.quit_requested = true;
        self.loop_signal.stop();
        self.loop_signal.wakeup();
    }

    pub fn fail(&mut self, msg: String) {
        tracing::error!("{msg}");
        self.fatal.get_or_insert(msg);
        self.quit();
    }
}

/// A frame source and input sink behind the terminal.
pub trait Guest: Sized + 'static {
    fn core(&mut self) -> &mut Core;

    /// The child was started.
    fn started(&mut self) {}

    /// The terminal is ready for a frame and `needs_redraw` is set: render
    /// and hand the result to [`TermBackend::submit_frame`].
    fn render(&mut self);
    /// The previous frame reached the terminal (or was skipped).
    fn frame_done(&mut self) {}
    /// The terminal was resized (the backend already knows).
    fn resized(&mut self, w: u32, h: u32);

    /// Press or release an evdev key.
    fn key(&mut self, evdev: u32, pressed: bool);
    /// A mouse report at terminal pixel position (x, y).
    fn mouse(&mut self, action: MouseAction, x: i32, y: i32);

    /// Housekeeping after every event-loop iteration.
    fn maintain(&mut self) {}
    /// The loop ended: release resources that talk to the child, before the
    /// child's session is stopped.
    fn shutdown(&mut self) {}
}

/// Called once per event-loop iteration.
pub fn tick<G: Guest>(g: &mut G) {
    let now = Instant::now();
    let term = &mut g.core().term;
    if term.parser.pending_timeout().is_some_and(|t| now.duration_since(term.last_input) >= t) {
        let mut evs = Vec::new();
        term.parser.flush_timeout(&mut evs);
        for ev in evs {
            input::handle_term_event(g, ev);
        }
    }
    let term = &mut g.core().term;
    term.check_ack_timeout(now);
    if term.take_frame_done() {
        g.frame_done();
    }
    let term = &mut g.core().term;
    term.send_pointer_shape();
    if term.needs_redraw && term.ready(now) {
        g.render();
    }
    g.maintain();
}

/// The terminal size changed (in pixels).
pub fn apply_resize<G: Guest>(g: &mut G, w: u32, h: u32) {
    if w == 0 || h == 0 || (w, h) == g.core().term.term_px {
        return;
    }
    let term = &mut g.core().term;
    let old = term.size;
    term.resized((w, h));
    let (ow, oh) = term.size;
    if (ow, oh) == old {
        // Same output size (rounding at a scale): only re-place the image.
        return;
    }
    tracing::info!("output resized to {ow}x{oh} (terminal {w}x{h})");
    g.resized(ow, oh);
}

fn on_sigwinch<G: Guest>(g: &mut G) {
    let ws = g.core().term.tty.winsize();
    if ws.xpixel > 0 && ws.ypixel > 0 {
        // The cell size (the tiles line up with cells) may have changed too.
        let term = &mut g.core().term;
        term.writer.push(b"\x1b[16t".to_vec());
        term.kick_writer();
        apply_resize(g, ws.xpixel as u32, ws.ypixel as u32);
    } else {
        // Ask the terminal; the replies are handled in handle_term_event.
        let term = &mut g.core().term;
        term.awaiting_cell_size = true;
        term.writer.push(b"\x1b[14t\x1b[16t".to_vec());
        term.kick_writer();
    }
}

fn reap_children(core: &mut Core) {
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            break;
        }
        if Some(pid) == core.child_pid {
            let code = if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else if libc::WIFSIGNALED(status) {
                128 + libc::WTERMSIG(status)
            } else {
                1
            };
            // The watchdog reports the command's exit and stays (see
            // `session::watchdog`): it exiting first means it was killed.
            tracing::warn!("waytty's watchdog exited with {code}");
            core.exit_code.get_or_insert(code);
            core.loop_signal.stop();
        }
    }
}

/// Drive `g` until the child exits or the user quits: terminal input and
/// output, signals, frame pacing. Starts `child` once the loop is set up and
/// stops its whole session at the end. The terminal is restored before
/// returning.
pub fn run<G: Guest>(
    mut event_loop: EventLoop<'static, G>,
    g: &mut G,
    signals: QuietSignals,
    mut child: Command,
    gate: session::Gate,
) -> anyhow::Result<i32> {
    let handle = event_loop.handle();

    // Terminal input.
    let input_fd = g.core().term.tty.input.try_clone()?;
    handle
        .insert_source(Generic::new(input_fd, Interest::READ, CMode::Level), |_, fd, g: &mut G| {
            let mut buf = [0u8; 16384];
            let mut events = Vec::new();
            loop {
                let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                let core = g.core();
                if n > 0 {
                    core.term.parser.feed(&buf[..n as usize], &mut events);
                    core.term.last_input = Instant::now();
                    if (n as usize) < buf.len() {
                        break;
                    }
                } else if n == 0 {
                    // A hangup (an SSH drop, say). It comes with SIGHUP,
                    // which may not be read before the loop ends: exit as
                    // if it had been (128 + it).
                    tracing::info!("terminal closed");
                    core.signal.get_or_insert(libc::SIGHUP);
                    core.quit();
                    break;
                } else {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    if err.raw_os_error() == Some(libc::EIO) {
                        tracing::info!("terminal hung up");
                        core.signal.get_or_insert(libc::SIGHUP);
                        core.quit();
                    } else if err.kind() != std::io::ErrorKind::WouldBlock {
                        tracing::warn!("terminal read failed: {err}");
                        core.quit();
                    }
                    break;
                }
            }
            for ev in events {
                input::handle_term_event(g, ev);
            }
            Ok(PostAction::Continue)
        })
        .map_err(|e| anyhow::anyhow!("insert tty source: {e}"))?;

    // Terminal output: only polled while there is queued data.
    let output_fd = g.core().term.tty.output.try_clone()?;
    let token = handle
        .insert_source(Generic::new(output_fd, Interest::WRITE, CMode::Level), |_, _, g: &mut G| {
            g.core().term.kick_writer();
            Ok(PostAction::Continue)
        })
        .map_err(|e| anyhow::anyhow!("insert writer source: {e}"))?;
    g.core().term.writer_token = Some(token);

    // Signals.
    handle
        .insert_source(signals, |ev, _, g: &mut G| match ev.signal() {
            Signal::SIGWINCH => on_sigwinch(g),
            Signal::SIGCHLD => reap_children(g.core()),
            sig => {
                tracing::info!("received {sig:?}, shutting down");
                let core = g.core();
                core.signal.get_or_insert(sig as i32);
                core.quit();
            }
        })
        .map_err(|e| anyhow::anyhow!("insert signal source: {e}"))?;

    // Child.
    session::init_teardown();
    let proc = child.spawn().with_context(|| format!("failed to start {}", gate.name))?;
    drop(child);
    let pgid = proc.id() as i32;
    g.core().child_pid = Some(pgid);
    tty::CHILD_PGID.store(pgid, Ordering::Relaxed);
    // The watchdog waits at the gate until it is in its cgroup.
    let cgroup = session::contain(pgid, &gate.name);
    tracing::info!(pid = pgid, "spawned {} (under waytty's watchdog)", gate.name);
    let name = gate.name.clone();
    let link = gate.open(cgroup.as_deref());
    // The watchdog reports the command's exit here.
    let link_token = handle
        .insert_source(Generic::new(link, Interest::READ, CMode::Level), move |_, link, g: &mut G| {
            let core = g.core();
            Ok(match session::link_event(link) {
                session::LinkEvent::Exited(code) => {
                    tracing::info!("{name} exited with {code}");
                    core.exit_code = Some(code);
                    core.loop_signal.stop();
                    PostAction::Remove
                }
                session::LinkEvent::Closed => {
                    tracing::warn!("lost the link to waytty's watchdog");
                    core.quit();
                    PostAction::Remove
                }
                session::LinkEvent::None => PostAction::Continue,
            })
        })
        .map_err(|e| anyhow::anyhow!("insert watchdog link source: {e}"))?;
    crate::profile::mark("child_spawned");
    g.started();

    // Debug builds only: WAYTTY_DEBUG_PANIC_AFTER_MS=N panics N ms after the
    // child started, to test the panic hook's teardown. With
    // WAYTTY_DEBUG_PANIC_THREADS=1, a second thread panics at the same time;
    // with WAYTTY_DEBUG_PANIC_THREADS=other, only another thread panics (the
    // main loop goes on), and its cleanup is slow (see tty::debug_slow_cleanup).
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("WAYTTY_DEBUG_PANIC_AFTER_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
        use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
        handle
            .insert_source(Timer::from_duration(Duration::from_millis(ms)), |_, _, _: &mut G| -> TimeoutAction {
                if std::env::var_os("WAYTTY_DEBUG_PANIC_THREADS").is_some_and(|v| v == "other") {
                    std::thread::spawn(|| panic!("WAYTTY_DEBUG_PANIC_THREADS=other (not the main thread)"));
                    return TimeoutAction::Drop;
                }
                if std::env::var_os("WAYTTY_DEBUG_PANIC_THREADS").is_some_and(|v| v == "1") {
                    let both = std::sync::Arc::new(std::sync::Barrier::new(2));
                    let other = both.clone();
                    std::thread::spawn(move || {
                        other.wait();
                        panic!("WAYTTY_DEBUG_PANIC_THREADS (second thread)")
                    });
                    both.wait();
                }
                panic!("WAYTTY_DEBUG_PANIC_AFTER_MS")
            })
            .map_err(|e| anyhow::anyhow!("insert debug panic timer: {e}"))?;
    }

    g.core().term.kick_writer();

    loop {
        let core = g.core();
        if core.quit_requested || core.exit_code.is_some() {
            break;
        }
        let timeout = core.term.next_timeout();
        let busy = core.term.writer.pending() > 0;
        if busy != core.term.writer_enabled
            && let Some(token) = core.term.writer_token
        {
            let r = if busy { handle.enable(&token) } else { handle.disable(&token) };
            if r.is_ok() {
                g.core().term.writer_enabled = busy;
            }
        }
        if let Err(e) = event_loop.dispatch(timeout, g) {
            // Reported (and the exit status made non-zero) after teardown.
            g.core().fail(format!("event loop failed: {e}"));
            break;
        }
        tick(g);
    }

    let core = g.core();
    let s = core.term.stats;
    tracing::info!(
        frames = s.frames,
        full_frames = s.full_frames,
        bytes = s.frame_bytes,
        avg = s.frame_bytes.checked_div(s.frames).unwrap_or(0),
        total_written = core.term.writer.total_written,
        "exiting"
    );

    // Leave the terminal in a sane state: finish the escape sequence in
    // progress, drop the rest, then restore modes (which also closes any
    // escape or chunked transfer the flush couldn't finish).
    let dropped = core.term.writer.abandon_queue();
    core.term.writer.flush_blocking(Duration::from_secs(2));
    if !dropped && core.term.writer.pending() == 0 {
        core.term.drain_ack(Duration::from_millis(500));
    }
    tty::restore_terminal();

    g.shutdown();
    // Before teardown closes the link.
    handle.remove(link_token);
    // Stop the whole session, also when the child itself already exited:
    // desktops leave dozens of helpers behind.
    // The panic hook does the same if it finds CHILD_PGID still set.
    let killed = session::terminate_session(pgid, session::TEARDOWN_GRACE, true);
    tty::CHILD_PGID.store(0, Ordering::Relaxed);
    session::unmount_unless_confirmed();
    if killed > 0 {
        tracing::warn!(count = killed, "processes ignored SIGTERM; sent SIGKILL");
    }
    let core = g.core();
    if let Some(msg) = core.fatal.take() {
        anyhow::bail!(msg);
    }
    // The command's exit status; else, quit by a signal, the shell's
    // convention: 128 + it.
    Ok(core.exit_code.or(core.signal.map(|s| 128 + s)).unwrap_or(0))
}
