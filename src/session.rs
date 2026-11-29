//! Everything about the session around the compositor: desktop presets,
//! isolation directories, the runtime directory, the log file and stopping
//! the child's whole process tree.

use std::ffi::{OsStr, OsString};
use std::fs::{DirBuilder, File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use clap::ValueEnum;

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum Desktop {
    /// labwc (wlroots, stacking).
    Labwc,
    /// sway (wlroots, tiling).
    Sway,
    /// KDE Plasma 6 (KWin), started with its own D-Bus session.
    Kde,
    /// GNOME Shell, run headless and viewed over its remote-desktop API
    /// (needs pipewire and wireplumber).
    Gnome,
    /// Weston with its desktop shell (the installer's choice where labwc
    /// isn't packaged).
    Weston,
}

impl Desktop {
    pub fn name(self) -> &'static str {
        match self {
            Desktop::Labwc => "labwc",
            Desktop::Sway => "sway",
            Desktop::Kde => "kde",
            Desktop::Gnome => "gnome",
            Desktop::Weston => "weston",
        }
    }

    /// The programs the preset runs.
    fn programs(self) -> &'static [&'static str] {
        match self {
            Desktop::Labwc => &["labwc"],
            Desktop::Sway => &["sway"],
            Desktop::Kde => &["dbus-run-session", "startplasma-wayland"],
            Desktop::Gnome => crate::gnome::REQUIRED_PROGRAMS,
            Desktop::Weston => &["weston"],
        }
    }

    /// The first of the preset's programs that isn't in PATH, if any.
    pub fn missing_program(self) -> Option<&'static str> {
        self.programs().iter().copied().find(|p| find_in_path(OsStr::new(p)).is_none())
    }
}

/// `${XDG_CONFIG_HOME:-~/.config}`.
fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| Path::new(v).is_absolute())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

/// `${XDG_CONFIG_HOME:-~/.config}/waytty`.
pub fn config_dir() -> Option<PathBuf> {
    Some(config_home()?.join("waytty"))
}

/// The private startkderc for `--desktop kde`.
pub const KDE_STARTKDERC: &str = "[General][$i]\nsystemdBoot=false\n";

/// A default (not locked) for `--desktop kde`: Baloo would otherwise index
/// the whole home directory again for the nested session.
pub const KDE_BALOOFILERC: &str = "[Basic Settings]\nIndexing-Enabled=false\n";

/// A default for the isolated Plasma: no KWallet. Its first use opens a
/// dialog asking for a new wallet password; secrets stay with the apps.
pub const KDE_ISOLATED_KWALLETRC: &str = "[Wallet]\nEnabled=false\n";

/// Hides Tracker's file indexer (`/etc/xdg/autostart/localsearch-3.desktop`,
/// shown in KDE too) in the isolated Plasma: it would crawl the real home
/// directory, like Baloo.
pub const KDE_LOCALSEARCH_HIDDEN: &str = "[Desktop Entry]\nType=Application\nName=LocalSearch\nHidden=true\n";

/// Hides Plasma's polkit agent (`/etc/xdg/autostart`) in the nested
/// session. Its password dialog would act on the real machine: polkit asks
/// the agent of the nested session's logind session, which over SSH is the
/// SSH login itself, and every wrong or mistyped password counts towards
/// pam_faillock's lockout of the user's account. Without an agent, actions
/// that need a password are refused right away instead.
pub const KDE_POLKIT_AGENT_HIDDEN: &str =
    "[Desktop Entry]\nType=Application\nName=PolicyKit Authentication Agent\nHidden=true\n";

/// A `kwin_wayland_wrapper` in front of the real one in PATH, adding
/// `--no-lockscreen` (plasma_session starts the wrapper with fixed
/// arguments). The nested KWin's screen locker ignores XDG_SESSION_ID: it
/// asks logind for the "auto" session, which is the SSH login, or the user's
/// real graphical session when waytty runs outside any session. It then
/// locks the nested desktop whenever that session is locked (at once, if it
/// already is), sets that session's LockedHint itself, and its unlock
/// prompt checks the user's password through PAM, where every wrong or
/// mistyped password counts towards pam_faillock's lockout of the account.
/// A desktop inside a terminal needs no lock screen.
fn kde_kwin_wrapper(real: &Path) -> String {
    let quoted = real.to_string_lossy().replace('\'', "'\\''");
    format!("#!/bin/sh\n# Written by waytty: the nested Plasma runs without a lock screen.\nexec '{quoted}' \"$@\" --no-lockscreen\n")
}

/// Logind rejects this session id. With XDG_SESSION_ID unset, a desktop
/// asks logind for "its" session, which for a process outside any session
/// (an SSH command, anything under the systemd user manager) is the user's
/// graphical session: the nested shell would set its LockedHint, take its
/// sleep inhibitors and follow its Lock/Unlock signals. With this id the
/// nested session has no logind session at all.
pub const NO_SESSION_ID: &str = "waytty-no-session";

/// The child's name for waytty's Wayland socket in an isolated session's
/// private runtime dir (a symlink to the real socket). Not `wayland-N`, so a
/// nested compositor picking its own socket name never trips over it.
pub const ISOLATED_SOCKET: &str = "waytty";

/// Variables an isolated session must not inherit: they point at the real
/// session's buses, sockets and session manager.
const ISOLATED_UNSET: &[&str] = &[
    "DBUS_SESSION_BUS_ADDRESS",
    "PIPEWIRE_REMOTE",
    "PULSE_SERVER",
    "SWAYSOCK",
    "I3SOCK",
    "GNOME_SETUP_DISPLAY",
    "GNOME_DESKTOP_SESSION_ID",
    "GNOME_KEYRING_CONTROL",
    "SESSION_MANAGER",
    "XDG_ACTIVATION_TOKEN",
    "DESKTOP_STARTUP_ID",
];

/// What to run, and the extra environment for it.
pub struct Launch {
    pub argv: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    /// Private XDG dirs, session bus and runtime dir.
    pub isolate: bool,
    /// The session's private runtime dir, if it has one (its session dir,
    /// else the private `XDG_RUNTIME_DIR` waytty made, see
    /// `ensure_runtime_dir`): the watchdog unmounts the FUSE filesystems
    /// left there.
    pub runtime_dir: Option<PathBuf>,
}

/// waytty's own state directory, `${XDG_STATE_HOME:-~/.local/state}/waytty`,
/// created private (0700) if needed.
pub fn state_dir() -> anyhow::Result<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME").filter(|v| Path::new(v).is_absolute()) {
        Some(d) => PathBuf::from(d),
        None => {
            let home = std::env::var_os("HOME").context("neither XDG_STATE_HOME nor HOME is set")?;
            PathBuf::from(home).join(".local/state")
        }
    };
    let dir = base.join("waytty");
    private_dir(&dir)?;
    Ok(dir)
}

/// Create `dir` (and parents) with mode 0700 for the new components.
pub fn private_dir(dir: &Path) -> anyhow::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))
}

/// The XDG user dirs and their defaults (`xdg-user-dirs`), and whether an
/// isolated session gets a private one. Desktops write into the desktop,
/// templates and public dirs on their own (Plasma's `Desktop/.directory`);
/// the others hold the user's files, which the session should see.
const USER_DIRS: &[(&str, &str, bool)] = &[
    ("DESKTOP", "Desktop", true),
    ("TEMPLATES", "Templates", true),
    ("PUBLICSHARE", "Public", true),
    ("DOCUMENTS", "Documents", false),
    ("DOWNLOAD", "Downloads", false),
    ("MUSIC", "Music", false),
    ("PICTURES", "Pictures", false),
    ("VIDEOS", "Videos", false),
];

/// `XDG_<name>_DIR` from the contents of a `user-dirs.dirs`, expanded.
fn user_dir_from(contents: &str, name: &str, home: &Path) -> Option<PathBuf> {
    let key = format!("XDG_{name}_DIR=");
    // The last assignment wins, as when the file is sourced.
    let line = contents.lines().map(str::trim).rfind(|l| l.starts_with(&key))?;
    let raw = line[key.len()..].trim().strip_prefix('"')?.strip_suffix('"')?;
    let mut value = String::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        value.push(if c == '\\' { chars.next()? } else { c });
    }
    let path = match value.strip_prefix("$HOME") {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        Some(_) => return None,
        None => PathBuf::from(value),
    };
    path.is_absolute().then_some(path)
}

/// `path` as a quoted `user-dirs.dirs` value (`$HOME`-relative if it can be).
fn user_dir_value(path: &Path, home: &Path) -> String {
    let (prefix, rest) = match path.strip_prefix(home) {
        Ok(rest) if !rest.as_os_str().is_empty() => ("$HOME/", rest),
        _ => ("", path),
    };
    let mut out = format!("\"{prefix}");
    for c in rest.to_string_lossy().chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Give an isolated session (private dirs in `root`) its own XDG user dirs
/// config: private desktop, templates and public dirs, the user's real
/// documents, downloads, music, pictures and videos (from `real`, the
/// user's `user-dirs.dirs`, else the defaults). Writes `user-dirs.dirs` and
/// a `user-dirs.conf` that stops `xdg-user-dirs-update` from rewriting it,
/// and returns the matching `XDG_<name>_DIR` variables for the child. Without
/// a HOME, there is nothing to keep apart from.
fn isolated_user_dirs(root: &Path, home: Option<&Path>, real: Option<&str>) -> anyhow::Result<Vec<(OsString, OsString)>> {
    let Some(home) = home else { return Ok(Vec::new()) };
    let mut file = String::from(
        "# Written by waytty for the isolated session (rewritten on every start).\n\
         # Desktop, templates and public are private; the rest are your real dirs.\n",
    );
    let mut env = Vec::new();
    for &(name, default, private) in USER_DIRS {
        let path = if private {
            let d = root.join("user-dirs").join(default.to_lowercase());
            private_dir(&d)?;
            d
        } else {
            real.and_then(|r| user_dir_from(r, name, home)).unwrap_or_else(|| home.join(default))
        };
        file.push_str(&format!("XDG_{name}_DIR={}\n", user_dir_value(&path, home)));
        env.push((format!("XDG_{name}_DIR").into(), path.into_os_string()));
    }
    let config = root.join("config");
    std::fs::write(config.join("user-dirs.dirs"), file).context("writing user-dirs.dirs")?;
    std::fs::write(config.join("user-dirs.conf"), "# Written by waytty: keep user-dirs.dirs as written.\nenabled=False\n")
        .context("writing user-dirs.conf")?;
    Ok(env)
}

/// The command and environment for `--desktop` / `COMMAND`, plus isolation.
/// Also returns notes for the log (the log isn't open yet).
///
/// Isolated (the default), the session gets private XDG config, data,
/// state and cache dirs, and its own D-Bus session bus (the presets other
/// than GNOME and KDE run under `dbus-run-session`). The private runtime dir
/// is set up later (see `child_runtime_dir`). Both modes get the logind
/// detachment (`NO_SESSION_ID`).
pub fn launch(desktop: Option<Desktop>, command: &[OsString], isolate: bool) -> anyhow::Result<(Launch, Vec<String>)> {
    let mut env: Vec<(OsString, OsString)> = vec![("XDG_SESSION_ID".into(), NO_SESSION_ID.into())];
    let mut notes = Vec::new();
    if let Some(d) = desktop {
        // Friendly error before the terminal is touched.
        if let Some(prog) = d.missing_program() {
            bail!("--desktop {}: `{prog}` is not installed (not found in PATH)", d.name());
        }
    }
    if isolate {
        let name = match desktop {
            Some(d) => d.name().to_string(),
            None => command
                .first()
                .and_then(|c| Path::new(c).file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "default".into()),
        };
        let root = state_dir()?.join("isolate").join(name);
        for (var, sub) in [
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "cache"),
        ] {
            let d = root.join(sub);
            private_dir(&d)?;
            env.push((var.into(), d.into_os_string()));
        }
        let home = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute());
        let real_user_dirs = config_home().and_then(|c| std::fs::read_to_string(c.join("user-dirs.dirs")).ok());
        env.extend(isolated_user_dirs(&root, home.as_deref(), real_user_dirs.as_deref())?);
        // Programs with file capabilities run in secure mode, where Mesa
        // reads XDG_CACHE_HOME with secure_getenv, gets nothing, and puts
        // its shader cache in the real ~/.cache. kwin_wayland is one
        // (cap_sys_nice). Mesa reads these switches with plain getenv.
        for var in ["MESA_SHADER_CACHE_DISABLE", "MESA_GLSL_CACHE_DISABLE"] {
            env.push((var.into(), "true".into()));
        }
        // No gvfsd-fuse: a FUSE mount in the private runtime dir that
        // outlives its daemon would be left behind, disconnected.
        env.push(("GVFS_DISABLE_FUSE".into(), "1".into()));
        notes.push(format!("isolated: private XDG dirs in {}", root.display()));
    }
    // The XDG_CONFIG_HOME the child will see.
    let child_config_home = env
        .iter()
        .find(|(k, _)| k == "XDG_CONFIG_HOME")
        .map(|(_, v)| PathBuf::from(v))
        .or_else(config_home);
    // A WM preset without a config of its own (the isolated one, or the
    // user's real one with --no-isolate) gets waytty's default.
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let home = (!isolate).then_some(home.as_path());
    let mut wm_args = |d: Desktop| -> anyhow::Result<Vec<OsString>> {
        match child_config_home.as_deref().and_then(|c| crate::wmdefault::user_config(d, c, home)) {
            Some(args) => {
                let whose = if isolate { "the isolated" } else { "your own" };
                notes.push(format!("{}: using {whose} config", d.name()));
                Ok(args)
            }
            None => {
                let (args, note) = crate::wmdefault::prepare(d)?;
                notes.push(note);
                Ok(args)
            }
        }
    };
    let argv: Vec<OsString> = match desktop {
        None => command.to_vec(),
        Some(Desktop::Gnome) => crate::gnome::argv(),
        Some(d @ Desktop::Labwc) => [vec!["labwc".into()], wm_args(d)?].concat(),
        Some(d @ Desktop::Sway) => [vec!["sway".into()], wm_args(d)?].concat(),
        // Weston picks its Wayland backend by itself when nested.
        Some(d @ Desktop::Weston) => [vec!["weston".into(), "--use-pixman".into()], wm_args(d)?].concat(),
        Some(Desktop::Kde) => {
            // Plasma's default boot hands the session to the systemd user
            // manager, which is shared with the real machine's session (its
            // plasma-workspace.target is already running when the user is
            // logged in locally) and unreachable from the private bus.
            // `systemdBoot=false` makes startplasma run everything as its own
            // children instead. The setting comes from a private config dir
            // in front of XDG_CONFIG_DIRS, so the user's ~/.config is not
            // touched; `[$i]` makes the group immutable so a systemdBoot in
            // the user's own startkderc can't override it.
            let dir = state_dir()?.join("kde-xdg");
            private_dir(&dir)?;
            std::fs::write(dir.join("startkderc"), KDE_STARTKDERC).context("writing startkderc")?;
            std::fs::write(dir.join("baloofilerc"), KDE_BALOOFILERC).context("writing baloofilerc")?;
            // An entry here shadows the one in /etc/xdg/autostart (the user's
            // own autostart dir, used with --no-isolate, still comes first).
            private_dir(&dir.join("autostart"))?;
            std::fs::write(dir.join("autostart/polkit-kde-authentication-agent-1.desktop"), KDE_POLKIT_AGENT_HIDDEN)
                .context("writing the autostart override")?;
            let mut dirs = OsString::new();
            if isolate {
                // In front of kde-xdg: defaults for the isolated session only.
                let iso = state_dir()?.join("kde-xdg-isolate");
                private_dir(&iso.join("autostart"))?;
                std::fs::write(iso.join("kwalletrc"), KDE_ISOLATED_KWALLETRC).context("writing kwalletrc")?;
                std::fs::write(iso.join("autostart/localsearch-3.desktop"), KDE_LOCALSEARCH_HIDDEN)
                    .context("writing the autostart override")?;
                dirs.push(iso);
                dirs.push(":");
            }
            dirs.push(dir);
            dirs.push(":");
            dirs.push(std::env::var_os("XDG_CONFIG_DIRS").unwrap_or_else(|| "/etc/xdg".into()));
            env.push(("XDG_CONFIG_DIRS".into(), dirs));
            if let Some(real) = find_in_path(OsStr::new("kwin_wayland_wrapper")) {
                use std::os::unix::fs::PermissionsExt;
                let bin = state_dir()?.join("kde-bin");
                private_dir(&bin)?;
                let wrapper = bin.join("kwin_wayland_wrapper");
                std::fs::write(&wrapper, kde_kwin_wrapper(&real)).context("writing the kwin_wayland_wrapper wrapper")?;
                std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))?;
                let mut path = bin.into_os_string();
                path.push(":");
                path.push(std::env::var_os("PATH").unwrap_or_default());
                env.push(("PATH".into(), path));
            }
            vec!["dbus-run-session".into(), "--".into(), "startplasma-wayland".into()]
        }
    };
    if argv.is_empty() {
        bail!("no command given (use --desktop or `waytty -- COMMAND`)");
    }
    // GNOME and KDE start their own private bus; give everything else one
    // too, so D-Bus-activated services (dconf, portals, gvfs, terminals'
    // servers) run in the isolated session, not the real one.
    let argv = match desktop {
        Some(Desktop::Gnome | Desktop::Kde) => argv,
        _ if !isolate => argv,
        _ if find_in_path(OsStr::new("dbus-run-session")).is_some() => {
            [vec!["dbus-run-session".into(), "--".into()], argv].concat()
        }
        _ => {
            // Never fall back to the real bus ($XDG_RUNTIME_DIR/bus is in
            // the private runtime dir, so it doesn't exist there either).
            notes.push("isolated: dbus-run-session not found; the session has no D-Bus session bus".into());
            env.push(("DBUS_SESSION_BUS_ADDRESS".into(), "unix:path=/nonexistent/waytty-no-bus".into()));
            argv
        }
    };
    Ok((Launch { argv, env, isolate, runtime_dir: None }, notes))
}

/// The name of a session's private runtime dir, before `-<pid>`.
const SESSION_DIR_PREFIX: &str = "waytty-session-";

/// The lock file in a session runtime dir. Its `flock` is held as long as
/// the session lives: by waytty, and by the watchdog it hands it to (see
/// `watchdog`). Free means stale (see `sweep_stale_session_dirs`).
const SESSION_LOCK: &std::ffi::CStr = c".waytty.lock";
/// Where the lock file is made and locked before it gets its name, so it is
/// never seen unlocked.
const SESSION_LOCK_NEW: &std::ffi::CStr = c".waytty.lock.new";

/// This run's session lock (see `SESSION_LOCK`), open and locked (-1: none).
/// Close-on-exec: only the watchdog inherits it.
static SESSION_LOCK_FD: AtomicI32 = AtomicI32::new(-1);
/// The same for this run's private `XDG_RUNTIME_DIR` (`ensure_runtime_dir`),
/// which has a `SESSION_LOCK` too.
static RUNTIME_LOCK_FD: AtomicI32 = AtomicI32::new(-1);

/// A private runtime dir for an isolated session (and GNOME),
/// `$XDG_RUNTIME_DIR/waytty-session-<pid>`, mode 0700, locked for the
/// session's lifetime (see `SESSION_LOCK`). Keeps the session off the real
/// session's sockets (its bus, PipeWire and PulseAudio, the systemd user
/// manager, the keyring). `remove_runtime_dirs` removes it on exit; after a
/// SIGKILL, the next waytty does (`sweep_stale_session_dirs`, which must run
/// first: a dir of an earlier waytty with our pid is swept here too).
pub fn child_runtime_dir() -> anyhow::Result<PathBuf> {
    let base = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?);
    let name = format!("{SESSION_DIR_PREFIX}{}", std::process::id());
    let rt = base.join(&name);
    let mut created = DirBuilder::new().mode(0o700).create(&rt);
    if created.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists) {
        // An earlier waytty's with our pid, left behind.
        sweep_in(&base, Some(&name), DirKind::Session, std::process::id(), &mut read_mountinfo);
        created = DirBuilder::new().mode(0o700).create(&rt);
    }
    created.with_context(|| format!("creating {}", rt.display()))?;
    match lock_dir(&rt) {
        Ok(lock) => {
            use std::os::fd::IntoRawFd;
            SESSION_LOCK_FD.store(lock.into_raw_fd(), Ordering::Relaxed);
        }
        Err(e) => {
            // Its lock is free (dropped with the error), so it is stale:
            // removed like any other, through file descriptors, never
            // crossing a mount, and not at all if the mount points are
            // unknown.
            sweep_in(&base, Some(&name), DirKind::Session, std::process::id(), &mut read_mountinfo);
            return Err(e).with_context(|| format!("locking {}", rt.display()));
        }
    }
    register_runtime_dir(&rt);
    Ok(rt)
}

/// Make the lock file in the (new, empty) runtime dir `rt` and lock it (see
/// `SESSION_LOCK`). Returns it, open (close-on-exec) and locked.
fn lock_dir(rt: &Path) -> std::io::Result<OwnedFd> {
    let dir = open_dir_at(libc::AT_FDCWD, &std::ffi::CString::new(rt.as_os_str().as_encoded_bytes())?)?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            SESSION_LOCK_NEW.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let lock = unsafe { OwnedFd::from_raw_fd(fd) };
    // Debug builds: `WAYTTY_DEBUG_LOCK_FAIL=SECONDS` fails here, after that
    // long (to test the rollback, with something put in the dir meanwhile).
    #[cfg(debug_assertions)]
    if let Some(secs) = std::env::var("WAYTTY_DEBUG_LOCK_FAIL").ok().and_then(|v| v.parse::<f64>().ok()) {
        std::thread::sleep(Duration::from_secs_f64(secs));
        return Err(std::io::Error::other("WAYTTY_DEBUG_LOCK_FAIL"));
    }
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0
        || unsafe { libc::renameat(dir.as_raw_fd(), SESSION_LOCK_NEW.as_ptr(), dir.as_raw_fd(), SESSION_LOCK.as_ptr()) } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(lock)
}

/// `name` in the dir open as `at` (`AT_FDCWD`: a path), opened as a
/// directory without following a symlink.
fn open_dir_at(at: libc::c_int, name: &std::ffi::CStr) -> std::io::Result<OwnedFd> {
    let fd = unsafe { libc::openat(at, name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The file open as `fd`'s status.
fn fstat(fd: libc::c_int) -> std::io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

/// The waytty pid in a session dir's name (`waytty-session-<pid>`).
fn session_dir_pid(name: &[u8]) -> Option<u32> {
    let digits = name.strip_prefix(SESSION_DIR_PREFIX.as_bytes())?;
    if digits.is_empty() || digits.len() > 10 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// A session runtime dir that checked out (see `check_session_dir`).
struct SessionDir {
    /// Canonical: its parent's symlinks resolved.
    path: PathBuf,
}

/// Check that `dir` is a session runtime dir (`child_runtime_dir`) of ours,
/// of waytty `pid` if given: named `waytty-session-<pid>`, a real dir (not
/// a symlink), ours, mode 0700, in a runtime dir of ours that nobody else
/// can write to: the user's (`/run/user/<uid>`, or `user_rt`, the
/// `XDG_RUNTIME_DIR` waytty runs with) or one waytty made
/// (`ensure_runtime_dir`). Anything else isn't waytty's to clean up.
fn check_session_dir(dir: &Path, user_rt: Option<&Path>, pid: Option<u32>) -> Result<SessionDir, String> {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::getuid() };
    let name = dir.file_name().and_then(OsStr::to_str).ok_or("no name")?;
    let named = session_dir_pid(name.as_bytes()).ok_or("not a session dir name")?;
    if pid.is_some_and(|p| p != named) {
        return Err(format!("not waytty {}'s", pid.unwrap_or_default()));
    }
    let parent = dir.parent().ok_or("no parent")?;
    let parent = std::fs::canonicalize(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let canon = |p: &Path| std::fs::canonicalize(p).ok();
    let fallback = format!("waytty-runtime-{uid}-");
    let is_root = canon(Path::new(&format!("/run/user/{uid}"))).as_deref() == Some(parent.as_path())
        || user_rt.and_then(canon).as_deref() == Some(parent.as_path())
        || parent
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(|n| n.strip_prefix(&fallback))
            .is_some_and(|rest| rest.len() == 6);
    if !is_root {
        return Err(format!("{} is not a runtime dir of ours", parent.display()));
    }
    let pm = std::fs::metadata(&parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    if pm.uid() != uid || pm.mode() & 0o022 != 0 {
        return Err(format!("{} is not ours alone", parent.display()));
    }
    let path = parent.join(name);
    let m = std::fs::symlink_metadata(&path).map_err(|e| format!("{e}"))?;
    if !m.file_type().is_dir() {
        return Err("not a directory".into());
    }
    if m.uid() != uid || m.mode() & 0o7777 != 0o700 {
        return Err(format!("owner {} mode {:o}, not ours with 0700", m.uid(), m.mode() & 0o7777));
    }
    Ok(SessionDir { path })
}

/// Check that `dir` is a private `XDG_RUNTIME_DIR` waytty made
/// (`ensure_runtime_dir`): named `waytty-runtime-<uid>-XXXXXX`, a real dir
/// (not a symlink), ours, mode 0700.
fn check_private_runtime_dir(dir: &Path) -> Result<SessionDir, String> {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::getuid() };
    let name = dir.file_name().and_then(OsStr::to_str).ok_or("no name")?;
    if !name.strip_prefix(&format!("waytty-runtime-{uid}-")).is_some_and(|rest| rest.len() == 6) {
        return Err("not a private runtime dir name".into());
    }
    let parent = dir.parent().ok_or("no parent")?;
    let path = std::fs::canonicalize(parent).map_err(|e| format!("{}: {e}", parent.display()))?.join(name);
    let m = std::fs::symlink_metadata(&path).map_err(|e| format!("{e}"))?;
    if !m.file_type().is_dir() || m.uid() != uid || m.mode() & 0o7777 != 0o700 {
        return Err("not a directory of ours with 0700".into());
    }
    Ok(SessionDir { path })
}

/// Remove the runtime dirs that earlier runs, killed before they could
/// (SIGKILL, say), left behind: session dirs in `XDG_RUNTIME_DIR`, and the
/// private `XDG_RUNTIME_DIR`s waytty makes when there is none
/// (`ensure_runtime_dir`) in the temp dir. Run after `ensure_runtime_dir`
/// (this run's own is locked, so live) and before this run makes its session
/// dir (`child_runtime_dir`).
///
/// Also removes the empty cgroups earlier runs made in a delegated subtree
/// (see `sweep_stale_cgroups`).
pub fn sweep_stale_session_dirs() {
    sweep_stale_cgroups();
    let rt = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    sweep_dirs(rt.as_deref(), &std::env::temp_dir(), std::process::id(), &mut read_mountinfo);
}

/// Sweep session dirs in `rt`, then private runtime dirs in `tmp` (see
/// `sweep_in`), unless the first sweep stopped: the mount points unknown
/// stop the whole sweep.
fn sweep_dirs(rt: Option<&Path>, tmp: &Path, me: u32, read: &mut dyn FnMut() -> Option<Vec<Mount>>) {
    if let Some(rt) = rt
        && sweep_in(rt, None, DirKind::Session, me, read) == Sweep::Stopped
    {
        return;
    }
    sweep_in(tmp, None, DirKind::Runtime, me, read);
}

/// How `sweep_in` ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sweep {
    /// Done (or nothing to do there): other dirs may be swept.
    Done,
    /// The mount points are unknown (unreadable, at first or after
    /// unmounting): nothing more is swept, anywhere.
    Stopped,
}

/// What `sweep_in` sweeps.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DirKind {
    /// Session dirs (`child_runtime_dir`), in a runtime dir of ours alone.
    Session,
    /// Private `XDG_RUNTIME_DIR`s (`ensure_runtime_dir`), in the temp dir,
    /// which may be everyone's (sticky: nobody else can rename or remove
    /// what is ours in it).
    Runtime,
}

impl DirKind {
    /// Whether `name` is the name of one of these dirs: with the waytty pid
    /// it names, if any (only session dirs name one).
    fn matches(self, name: &[u8]) -> Option<Option<u32>> {
        match self {
            DirKind::Session => session_dir_pid(name).map(Some),
            DirKind::Runtime => runtime_dir_name(name).then_some(None),
        }
    }
}

/// Whether `name` is a private runtime dir's (`waytty-runtime-<uid>-XXXXXX`,
/// as `mkdtemp` makes it).
fn runtime_dir_name(name: &[u8]) -> bool {
    let prefix = format!("waytty-runtime-{}-", unsafe { libc::getuid() });
    name.strip_prefix(prefix.as_bytes())
        .is_some_and(|rest| rest.len() == 6 && rest.iter().all(u8::is_ascii_alphanumeric))
}

/// Sweep the stale dirs of `kind` in `rt` (only `only`, if given). `me`: our
/// pid (its session dir, not made yet, can only be a leftover); `read`:
/// reads the mount points (`read_mountinfo`), before and after unmounting.
///
/// A dir is live while its lock is held (see `SESSION_LOCK`), and stale once
/// the lock can be taken: then, holding the lock, it is emptied and removed.
/// A session dir without a lock file (an older waytty's) is stale once the
/// waytty its name names is gone; a private runtime dir without one is left
/// alone (nothing tells whether it is live). So is a private runtime dir
/// holding a session dir whose lock is held (a waytty run inside that
/// session, outliving it). Everything goes through file descriptors opened
/// without following symlinks: the parent dir (ours alone, or, for private
/// runtime dirs, a sticky one), the dir (owned by us, 0700, on the parent's
/// mount), the lock file.
///
/// FUSE filesystems (ours, if mountinfo says) still mounted in a stale dir
/// (its teardown, the watchdog's and waytty's, both failed) are unmounted
/// first, bounded as in teardown (see `unmount_stale`): found by the path
/// the dir's file descriptor resolves to, each opened from it and checked
/// to be the mount mountinfo listed, and unmounted through that file
/// descriptor, so nothing put in its place since (a symlink, say) can send
/// the helper elsewhere. Then the mount points are read again; if anything
/// at all is still mounted in it, the dir stays whole, logged (the next
/// start tries again). If the mount points are unknown, nothing is swept at
/// all; if they can't be read again, the sweep stops there. Either way it
/// returns `Sweep::Stopped`: the caller sweeps nothing else either.
fn sweep_in(rt: &Path, only: Option<&str>, kind: DirKind, me: u32, read: &mut dyn FnMut() -> Option<Vec<Mount>>) -> Sweep {
    use std::os::unix::ffi::OsStrExt;
    let Some(mut mounts) = read() else {
        tracing::warn!("not sweeping {}: mount points unknown (/proc/self/mountinfo unreadable)", rt.display());
        return Sweep::Stopped;
    };
    let uid = unsafe { libc::getuid() };
    let Ok(c_rt) = std::ffi::CString::new(rt.as_os_str().as_bytes()) else { return Sweep::Done };
    // The runtime dir itself may be a symlink (it is the user's to set).
    let fd = unsafe { libc::open(c_rt.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Sweep::Done;
    }
    let rt_fd = unsafe { OwnedFd::from_raw_fd(fd) };
    match fstat(rt_fd.as_raw_fd()) {
        Ok(st) if st.st_uid == uid && st.st_mode & 0o022 == 0 => {}
        // /tmp: everyone may make entries there, but only their owner (or
        // root) may rename or remove one, so ours stay ours.
        Ok(st) if kind == DirKind::Runtime && st.st_mode & libc::S_ISVTX != 0 && (st.st_uid == 0 || st.st_uid == uid) => {}
        _ => {
            tracing::warn!("not sweeping {}: not ours alone", rt.display());
            return Sweep::Done;
        }
    }
    let Some(rt_mount) = mount_of(rt_fd.as_raw_fd()) else { return Sweep::Done };
    // Mount points are canonical paths.
    let Ok(canon_rt) = std::fs::read_link(format!("/proc/self/fd/{}", rt_fd.as_raw_fd())) else { return Sweep::Done };
    let names = match only {
        Some(n) => std::ffi::CString::new(n).into_iter().collect(),
        None => match list_dir(rt_fd.as_raw_fd()) {
            Ok(n) => n,
            Err(_) => return Sweep::Done,
        },
    };
    for name in names {
        let Some(pid) = kind.matches(name.to_bytes()) else { continue };
        let path = canon_rt.join(OsStr::from_bytes(name.to_bytes()));
        if mounts.iter().any(|m| m.point == path) {
            tracing::warn!("leaving {} alone: a filesystem is mounted on it", path.display());
            continue;
        }
        let dir = match open_dir_at(rt_fd.as_raw_fd(), &name) {
            Ok(d) => d,
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => continue,
            Err(e) => {
                tracing::warn!("leaving {} alone: {e}", path.display());
                continue;
            }
        };
        match fstat(dir.as_raw_fd()) {
            Ok(st) if st.st_uid == uid && st.st_mode & 0o7777 == 0o700 => {}
            Ok(st) => {
                tracing::warn!("leaving {} alone: owner {} mode {:o}, not ours with 0700", path.display(), st.st_uid, st.st_mode & 0o7777);
                continue;
            }
            Err(e) => {
                tracing::warn!("leaving {} alone: {e}", path.display());
                continue;
            }
        }
        if mount_of(dir.as_raw_fd()) != Some(rt_mount) {
            tracing::warn!("leaving {} alone: it is on another mount", path.display());
            continue;
        }
        // Held (if there is a lock file) until the dir is gone.
        let _lock = match session_lock_state(dir.as_raw_fd()) {
            LockState::Held => continue,
            LockState::Taken(fd) => Some(fd),
            LockState::NoFile => {
                let gone = pid.is_some_and(|pid| pid == me || pid_gone(pid));
                if !gone {
                    continue;
                }
                None
            }
            LockState::Unknown(why) => {
                tracing::warn!("leaving {} alone: its lock file: {why}", path.display());
                continue;
            }
        };
        let by = match pid {
            Some(pid) => format!("waytty {pid}"),
            None => "a waytty".into(),
        };
        if kind == DirKind::Runtime
            && let Some(live) = live_session_dir_in(dir.as_raw_fd())
        {
            tracing::warn!("leaving {} alone: {} in it is live", path.display(), live.to_string_lossy());
            continue;
        }
        // Where the dir open now is: mount points are canonical paths.
        let canon = match std::fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())) {
            Ok(c) if c == path => c,
            Ok(c) => {
                tracing::warn!("leaving {} alone: it is at {} now", path.display(), c.display());
                continue;
            }
            Err(e) => {
                tracing::warn!("leaving {} alone: {e}", path.display());
                continue;
            }
        };
        let uid_ok = |m: &Mount| m.owner.is_none_or(|o| o == uid);
        let fuse: Vec<Mount> = mounts.iter().filter(|m| m.point.starts_with(&canon) && is_fuse(&m.fstype) && uid_ok(m)).cloned().collect();
        if !fuse.is_empty() {
            let all: Vec<PathBuf> = mounts.iter().filter(|m| m.point.starts_with(&canon)).map(|m| m.point.clone()).collect();
            tracing::warn!("{} FUSE filesystem(s) still mounted in {}, left behind by {by}; unmounting them", fuse.len(), path.display());
            unmount_stale(dir.as_raw_fd(), &canon, &fuse, &all);
            match read() {
                Some(m) => mounts = m,
                // The old ones may be wrong by now, for every dir: stop.
                None => {
                    tracing::warn!(
                        "stopping the sweep of {} at {}: mount points unknown (/proc/self/mountinfo unreadable)",
                        rt.display(),
                        path.display()
                    );
                    return Sweep::Stopped;
                }
            }
        }
        let inner: Vec<PathBuf> = mounts.iter().filter(|m| m.point.starts_with(&canon)).map(|m| m.point.clone()).collect();
        if let Some(m) = inner.first() {
            tracing::warn!("not removing {}, left behind by {by}: {} is still mounted ({} in all)", path.display(), m.display(), inner.len());
            continue;
        }
        // The lock file goes last, so a dir left (half) full stays stale.
        // Never crosses a mount (one mounted since, say).
        if let Err(e) = clear_dir(dir.as_raw_fd(), &canon, &inner, Some(SESSION_LOCK)) {
            tracing::warn!("not removing {}, left behind by {by}: {e} (anything mounted in it stays)", path.display());
            continue;
        }
        unsafe { libc::unlinkat(dir.as_raw_fd(), SESSION_LOCK.as_ptr(), 0) };
        drop(dir);
        if unsafe { libc::unlinkat(rt_fd.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } == 0 {
            tracing::info!("removed {}, left behind by {by}", path.display());
        } else {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ENOENT) {
                tracing::warn!("not removing {}: {e}", path.display());
            }
        }
    }
    Sweep::Done
}

/// Whether no process `pid` exists.
fn pid_gone(pid: u32) -> bool {
    i32::try_from(pid).is_ok_and(|p| {
        (unsafe { libc::kill(p, 0) }) != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    })
}

/// The name of a session dir in the dir open as `dir` whose lock is held (or
/// can't be checked), if there is one.
fn live_session_dir_in(dir: libc::c_int) -> Option<std::ffi::CString> {
    let Ok(names) = list_dir(dir) else { return Some(c"(unreadable)".to_owned()) };
    names.into_iter().filter(|n| session_dir_pid(n.to_bytes()).is_some()).find(|n| match open_dir_at(dir, n) {
        Ok(d) => matches!(session_lock_state(d.as_raw_fd()), LockState::Held | LockState::Unknown(_)),
        Err(e) => !matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)),
    })
}

/// A session dir's lock (see `SESSION_LOCK`).
enum LockState {
    /// Held: the session lives.
    Held,
    /// Free, and now ours: the session is gone.
    Taken(OwnedFd),
    /// No lock file: an older waytty's dir.
    NoFile,
    /// Not a lock file of ours (a symlink, say), or unreadable.
    Unknown(String),
}

/// The lock of the session dir open as `dir`, taken if free.
fn session_lock_state(dir: libc::c_int) -> LockState {
    // O_NONBLOCK: a FIFO in its place must not hang the open. O_RDWR: NFS
    // emulates flock with a write lock, which needs write access.
    let fd = unsafe {
        libc::openat(dir, SESSION_LOCK.as_ptr(), libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return if e.raw_os_error() == Some(libc::ENOENT) { LockState::NoFile } else { LockState::Unknown(e.to_string()) };
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    match fstat(fd.as_raw_fd()) {
        Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_uid == unsafe { libc::getuid() } => {}
        Ok(_) => return LockState::Unknown("not a regular file of ours".into()),
        Err(e) => return LockState::Unknown(e.to_string()),
    }
    if unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return LockState::Taken(fd);
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) { LockState::Held } else { LockState::Unknown(e.to_string()) }
}

/// A runtime dir waytty created: its path, device and inode.
#[derive(Clone)]
struct RuntimeDir {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

/// Runtime dirs waytty created, in creation order, and the files waytty
/// itself put in them (its Wayland socket and lock): `remove_runtime_dirs`
/// removes them on exit, also from the panic hook.
static RUNTIME_DIRS: Mutex<(Vec<RuntimeDir>, Vec<PathBuf>)> = Mutex::new((Vec::new(), Vec::new()));

fn register_runtime_dir(dir: &Path) {
    use std::os::unix::fs::MetadataExt;
    if let Ok(m) = std::fs::symlink_metadata(dir) {
        let d = RuntimeDir { path: dir.to_path_buf(), dev: m.dev(), ino: m.ino() };
        RUNTIME_DIRS.lock().unwrap_or_else(|p| p.into_inner()).0.push(d);
    }
}

/// Note a file waytty created in one of its runtime dirs, so removing that
/// dir may delete it.
pub fn register_runtime_file(file: PathBuf) {
    RUNTIME_DIRS.lock().unwrap_or_else(|p| p.into_inner()).1.push(file);
}

/// Remove the runtime dirs waytty created. Call only once the session's
/// processes are gone (and the watchdog has unmounted what it could).
/// Allocates: in the panic hook it runs after teardown, like the panic
/// message itself.
pub fn remove_runtime_dirs() {
    let (dirs, files) = match RUNTIME_DIRS.try_lock() {
        Ok(mut d) => std::mem::take(&mut *d),
        Err(std::sync::TryLockError::Poisoned(p)) => std::mem::take(&mut *p.into_inner()),
        // Another thread is registering or removing: leave it to that one.
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    remove_dirs(&dirs, &files);
}

/// Remove `dirs`, newest first, so a session dir goes before a private
/// `XDG_RUNTIME_DIR` holding it. A dir is only touched while it is still the
/// one created (same device and inode, opened without following symlinks).
///
/// A session's own runtime dir (one that holds no other registered dir) is
/// removed with everything in it: waytty made it, and only the session
/// wrote there. A dir holding another one (the private `XDG_RUNTIME_DIR`
/// with the session dir inside) loses only the entries waytty created,
/// `files` and the session dirs, and is then removed only if that left it
/// empty. If a dir inside it wasn't removed (it was replaced, say), it is
/// left alone entirely: nothing waytty can't vouch for is ever deleted.
fn remove_dirs(dirs: &[RuntimeDir], files: &[PathBuf]) {
    let mut left: Vec<&Path> = Vec::new();
    for d in dirs.iter().rev() {
        let inner: Vec<&RuntimeDir> = dirs.iter().filter(|c| c.path.parent() == Some(d.path.as_path())).collect();
        if let Some(c) = left.iter().find(|c| c.starts_with(&d.path)) {
            tracing::warn!("not removing {}: {} in it was not removed", d.path.display(), c.display());
            left.push(&d.path);
            continue;
        }
        let fd = match open_verified(d) {
            Ok(Some(fd)) => fd,
            // Already gone.
            Ok(None) => continue,
            Err(()) => {
                left.push(&d.path);
                continue;
            }
        };
        let ok = if inner.is_empty() {
            // Never unmounts: the watchdog and `unmount_unless_confirmed`
            // did; a FUSE filesystem still mounted stays, and so does the
            // dir (the next start unmounts it: see `sweep_in`).
            empty_session_dir(&fd, &d.path)
        } else {
            // Only what waytty put there.
            for f in files.iter().filter(|f| f.parent() == Some(d.path.as_path())) {
                if let Some(name) = f.file_name().and_then(|n| std::ffi::CString::new(n.as_encoded_bytes()).ok()) {
                    unsafe { libc::unlinkat(fd.as_raw_fd(), name.as_ptr(), 0) };
                }
            }
            true
        };
        drop(fd);
        if !ok {
            left.push(&d.path);
            continue;
        }
        // Non-recursive: fails if anything else is (still) there.
        if let Err(e) = std::fs::remove_dir(&d.path) {
            tracing::warn!("not removing {}: {e}", d.path.display());
            left.push(&d.path);
        }
    }
}

/// `d` opened as a directory if it is still the one waytty created,
/// `Ok(None)` if it no longer exists, `Err` if it can't be vouched for.
fn open_verified(d: &RuntimeDir) -> Result<Option<OwnedFd>, ()> {
    use std::os::unix::fs::MetadataExt;
    let path = std::ffi::CString::new(d.path.as_os_str().as_encoded_bytes()).map_err(|_| ())?;
    let fd = unsafe {
        libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENOENT) {
            return Ok(None);
        }
        // ENOTDIR or ELOOP: replaced by a file or a symlink.
        tracing::warn!("not removing {}: {e}", d.path.display());
        return Err(());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let m = fd.try_clone().map(File::from).and_then(|f| f.metadata()).map_err(|_| ())?;
    if m.dev() != d.dev || m.ino() != d.ino {
        tracing::warn!("not removing {}: it was replaced", d.path.display());
        return Err(());
    }
    Ok(Some(fd))
}

/// Empty the session runtime dir `path`, open as `fd`, except for what is
/// on another filesystem (see `clear_dir`). Returns whether that emptied it.
/// If the mount points are unknown, nothing is deleted.
fn empty_session_dir(fd: &OwnedFd, path: &Path) -> bool {
    // Mount points in mountinfo are canonical paths.
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Some(mounts) = read_mountinfo() else {
        tracing::warn!("not removing {}: mount points unknown (/proc/self/mountinfo unreadable)", path.display());
        return false;
    };
    let mounts: Vec<PathBuf> = mounts.into_iter().map(|m| m.point).filter(|p| p.starts_with(&canon)).collect();
    if mounts.iter().any(|m| m.as_path() == canon) {
        tracing::warn!("not removing {}: a filesystem is mounted on it", path.display());
        return false;
    }
    match clear_dir(fd.as_raw_fd(), &canon, &mounts, None) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("emptying {}: {e}", path.display());
            false
        }
    }
}

/// The mount (id, if the kernel says, and device) of the file open as `fd`.
fn mount_of(fd: libc::c_int) -> Option<(Option<u64>, u64)> {
    mount_at(fd, c"", libc::AT_EMPTY_PATH).map(|(m, _)| m)
}

/// The mount (as `mount_of`) of `name` in the dir open as `dir`, not
/// following a symlink, and whether it is the root of a mount. Cached
/// attributes only (`AT_STATX_DONT_SYNC`): a FUSE mount point is not asked.
fn mount_at(dir: libc::c_int, name: &std::ffi::CStr, flags: libc::c_int) -> Option<((Option<u64>, u64), bool)> {
    let mut stx: libc::statx = unsafe { std::mem::zeroed() };
    let flags = flags | libc::AT_SYMLINK_NOFOLLOW | libc::AT_STATX_DONT_SYNC;
    let r = unsafe { libc::statx(dir, name.as_ptr(), flags, libc::STATX_TYPE | libc::STATX_MNT_ID, &mut stx) };
    if r != 0 {
        return None;
    }
    let id = (stx.stx_mask & libc::STATX_MNT_ID != 0).then_some(stx.stx_mnt_id);
    let root = stx.stx_attributes_mask & libc::STATX_ATTR_MOUNT_ROOT as u64 != 0
        && stx.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 != 0;
    Some(((id, libc::makedev(stx.stx_dev_major, stx.stx_dev_minor)), root))
}

/// The names in the directory open as `dir`, but `.` and `..`.
fn list_dir(dir: libc::c_int) -> std::io::Result<Vec<std::ffi::CString>> {
    let dup = unsafe { libc::fcntl(dir, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let dirp = unsafe { libc::fdopendir(dup) };
    if dirp.is_null() {
        let e = std::io::Error::last_os_error();
        unsafe { libc::close(dup) };
        return Err(e);
    }
    unsafe { libc::rewinddir(dirp) };
    let mut names = Vec::new();
    loop {
        let ent = unsafe { libc::readdir(dirp) };
        if ent.is_null() {
            break;
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
        if name != c"." && name != c".." {
            names.push(name.to_owned());
        }
    }
    unsafe { libc::closedir(dirp) };
    Ok(names)
}

/// Delete everything in the directory open as `dir` (at `path`, canonical),
/// never following symlinks (every name is resolved relative to its
/// verified parent) and never crossing into another filesystem: a mount
/// point in `mounts` is never even looked at (a FUSE one could hang), and
/// an entry on another mount than `dir` (by its mount id and device, or
/// being a mount's root; mounted since, or missing from `mounts`) is left
/// alone. Either is logged and makes the result an error, so the dirs above
/// stay too. `keep`: a name in `dir` (not below) to leave.
fn clear_dir(dir: libc::c_int, path: &Path, mounts: &[PathBuf], keep: Option<&std::ffi::CStr>) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let here = mount_of(dir).ok_or_else(std::io::Error::last_os_error)?;
    let mut result = Ok(());
    for name in list_dir(dir)? {
        if keep == Some(name.as_c_str()) {
            continue;
        }
        let sub_path = path.join(OsStr::from_bytes(name.to_bytes()));
        if mounts.contains(&sub_path) {
            tracing::warn!("not removing {}: a filesystem is mounted there", sub_path.display());
            result = Err(std::io::Error::from_raw_os_error(libc::EBUSY));
            continue;
        }
        let Some((mount, root)) = mount_at(dir, &name, 0) else {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ENOENT) {
                result = Err(e);
            }
            continue;
        };
        if root || mount != here {
            tracing::warn!("not removing {}: it is on another filesystem", sub_path.display());
            result = Err(std::io::Error::from_raw_os_error(libc::EXDEV));
            continue;
        }
        if unsafe { libc::unlinkat(dir, name.as_ptr(), 0) } == 0 {
            continue;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ENOENT) => continue,
            Some(libc::EISDIR) => {}
            _ => {
                result = Err(std::io::Error::last_os_error());
                continue;
            }
        }
        match open_dir_at(dir, &name) {
            Ok(sub) => {
                let r = if mount_of(sub.as_raw_fd()) == Some(here) {
                    clear_dir(sub.as_raw_fd(), &sub_path, mounts, None)
                } else {
                    tracing::warn!("not removing {}: it is on another filesystem", sub_path.display());
                    Err(std::io::Error::from_raw_os_error(libc::EXDEV))
                };
                if r.is_err() {
                    result = r;
                    continue;
                }
            }
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => continue,
            Err(e) => {
                result = Err(e);
                continue;
            }
        }
        if unsafe { libc::unlinkat(dir, name.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
            result = Err(std::io::Error::last_os_error());
        }
    }
    result
}

/// Make waytty's socket `socket_name` (in the real runtime dir) reachable
/// as `ISOLATED_SOCKET` in the private runtime dir `rt`.
pub fn link_socket(rt: &Path, socket_name: &OsStr) -> anyhow::Result<()> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    let link = rt.join(ISOLATED_SOCKET);
    std::os::unix::fs::symlink(Path::new(&base).join(socket_name), &link)
        .with_context(|| format!("creating {}", link.display()))
}

/// A mount point from /proc/self/mountinfo.
#[derive(Clone, Debug, PartialEq)]
struct Mount {
    /// The mount id (as `statx`'s `STATX_MNT_ID`).
    id: u64,
    fstype: String,
    /// Canonical.
    point: PathBuf,
    /// The uid it belongs to, if its options say (FUSE's `user_id=`).
    owner: Option<u32>,
}

/// The mount points in `mountinfo` (/proc/self/mountinfo's contents);
/// `None` if any line doesn't parse (then none is known).
fn parse_mountinfo(mountinfo: &str) -> Option<Vec<Mount>> {
    let mounts = mountinfo
        .lines()
        .filter(|l| !l.is_empty())
        .map(|line| {
            let (pre, post) = line.split_once(" - ")?;
            let mut pre = pre.split(' ');
            let id = pre.next()?.parse().ok()?;
            let mp = pre.nth(3).filter(|mp| mp.starts_with('/'))?;
            let mut post = post.split(' ');
            let fstype = post.next().filter(|t| !t.is_empty())?;
            // Then the source, then the superblock options.
            let owner = post.nth(1).and_then(|opts| opts.split(',').find_map(|o| o.strip_prefix("user_id=")?.parse().ok()));
            Some(Mount { id, fstype: fstype.to_string(), point: PathBuf::from(OsString::from_vec(unescape_mountinfo(mp))), owner })
        })
        .collect::<Option<Vec<_>>>()?;
    // There is always one: the root.
    (!mounts.is_empty()).then_some(mounts)
}

/// Debug builds: `WAYTTY_DEBUG_MOUNTINFO=FILE` reads FILE instead of
/// /proc/self/mountinfo (a missing one: unreadable); `WAYTTY_DEBUG_UNMOUNT_HELPER=PROG`
/// tries PROG first, before the real helpers (a stalled helper). Read on first use, never in
/// the panic hook (the sweep comes first).
#[cfg(debug_assertions)]
fn debug_path(var: &'static str) -> Option<&'static Path> {
    static PATHS: OnceLock<[Option<PathBuf>; 2]> = OnceLock::new();
    let paths = PATHS.get_or_init(|| {
        ["WAYTTY_DEBUG_MOUNTINFO", "WAYTTY_DEBUG_UNMOUNT_HELPER"].map(|v| std::env::var_os(v).filter(|p| !p.is_empty()).map(PathBuf::from))
    });
    match var {
        "WAYTTY_DEBUG_MOUNTINFO" => paths[0].as_deref(),
        _ => paths[1].as_deref(),
    }
}

/// The mount points (`parse_mountinfo`), `None` if unknown: mountinfo
/// can't be read or parsed.
fn read_mountinfo() -> Option<Vec<Mount>> {
    #[cfg(debug_assertions)]
    let file = debug_path("WAYTTY_DEBUG_MOUNTINFO").unwrap_or(Path::new("/proc/self/mountinfo"));
    #[cfg(not(debug_assertions))]
    let file = Path::new("/proc/self/mountinfo");
    match std::fs::read_to_string(file) {
        Ok(info) => parse_mountinfo(&info).or_else(|| {
            eprintln!("waytty: can't parse {}", file.display());
            None
        }),
        Err(e) => {
            eprintln!("waytty: reading {}: {e}", file.display());
            None
        }
    }
}

/// Whether `fstype` (as in mountinfo) is FUSE's.
fn is_fuse(fstype: &str) -> bool {
    fstype == "fuse" || fstype.starts_with("fuse.")
}

/// The FUSE mount points under `dir` (canonical), outermost first; `None`
/// if unknown.
fn fuse_mounts_under(dir: &Path) -> Option<Vec<PathBuf>> {
    let mut mps: Vec<PathBuf> = read_mountinfo()?
        .into_iter()
        .filter(|m| is_fuse(&m.fstype) && m.point.starts_with(dir))
        .map(|m| m.point)
        .collect();
    mps.sort_by_key(|p| p.components().count());
    Some(mps)
}

/// How long one unmount helper may run, and all of them together.
const UNMOUNT_HELPER_LIMIT: Duration = Duration::from_secs(2);
const UNMOUNT_LIMIT: Duration = Duration::from_secs(5);

/// Run `prog` with `args` for at most `limit`; past it, SIGKILL it and
/// move on (one stuck in the kernel is left behind unreaped). `keep`: a
/// file descriptor it inherits, at the same number. Returns whether it
/// succeeded, `None` if it ran out of time.
fn run_bounded(prog: &OsStr, args: &[&OsStr], keep: Option<libc::c_int>, limit: Duration) -> Option<bool> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let mut cmd = std::process::Command::new(prog);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(fd) = keep {
        // In the child, before exec: async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return Some(false),
    };
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return Some(s.success()),
            Ok(None) => {}
            // Reaped by someone else.
            Err(_) => return Some(false),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            for _ in 0..10 {
                if !matches!(child.try_wait(), Ok(None)) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// What unmounting found (see `LINK_UNMOUNT`): no FUSE filesystem is left
/// in the session dir, some are, or which ones are can't be known.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Unmounted {
    All,
    Remain,
    Unknown,
}

impl Unmounted {
    fn byte(self) -> u8 {
        match self {
            Unmounted::All => b'a',
            Unmounted::Remain => b's',
            Unmounted::Unknown => b'?',
        }
    }

    fn from_byte(b: u8) -> Unmounted {
        match b {
            b'a' => Unmounted::All,
            b's' => Unmounted::Remain,
            _ => Unmounted::Unknown,
        }
    }
}

/// Lazily unmount the FUSE filesystems under `dir` (a canonical session
/// dir) that portal and gvfs daemons may have left there (their daemons may
/// still be running, or be gone and the mounts disconnected), then look
/// again: what is left is the result. Other mounts are left alone (only
/// FUSE ones are the user's to unmount); `clear_dir` never crosses them.
/// The watchdog's job (see `watchdog`): the helpers it starts are in the
/// session's cgroup and process group, so nothing outlives the session.
/// waytty runs it too unless the watchdog said it unmounted everything (see
/// `unmount_unless_confirmed`). Call only once the rest of the session is
/// killed. Bounded: each helper gets `UNMOUNT_HELPER_LIMIT`, all of them
/// `UNMOUNT_LIMIT`.
fn unmount_fuse_under(dir: &Path) -> Unmounted {
    let me = log_name();
    let Some(mounts) = fuse_mounts_under(dir) else {
        eprintln!("{me}: not unmounting anything in {}: mount points unknown", dir.display());
        return Unmounted::Unknown;
    };
    if mounts.is_empty() {
        return Unmounted::All;
    }
    let targets: Vec<Target> = mounts.iter().map(|mp| Target { arg: mp.clone(), fd: None, shown: mp }).collect();
    unmount_fuse(&targets, HELPERS);
    match fuse_mounts_under(dir) {
        Some(left) if left.is_empty() => Unmounted::All,
        Some(left) => {
            eprintln!("{me}: {} FUSE filesystem(s) still mounted in {}", left.len(), dir.display());
            Unmounted::Remain
        }
        None => Unmounted::Unknown,
    }
}

/// A FUSE mount point to unmount: the path handed to the helpers, the file
/// descriptor that path is (`/proc/self/fd/N`, inherited by them; see
/// `pin_mount`), and the mount point, for messages.
struct Target<'a> {
    arg: PathBuf,
    fd: Option<libc::c_int>,
    shown: &'a Path,
}

/// The unmount helpers, with their arguments (the mount point follows), in
/// the order they are tried.
type Helpers = &'static [(&'static str, &'static [&'static str])];
const HELPERS: Helpers = &[("fusermount3", &["-u", "-z"]), ("fusermount", &["-u", "-z"]), ("umount", &["-l"])];

/// The helpers that take a mount point as `/proc/self/fd/N` (N: its root,
/// open): only umount. It resolves that to the path the file descriptor is
/// at, then unmounts the last name in its parent without following a
/// symlink (`UMOUNT_NOFOLLOW`). fusermount3 looks the path itself up in the
/// mount table, and finds nothing.
const FD_HELPERS: Helpers = &[("umount", &["-l"])];

/// Unmount `mounts` (FUSE mount points) with `helpers`, bounded (see
/// `unmount_fuse_under`).
fn unmount_fuse(mounts: &[Target], helpers: Helpers) {
    #[allow(unused_mut)]
    let mut tries: Vec<(&OsStr, &[&str])> = helpers.iter().map(|(p, a)| (p.as_ref(), *a)).collect();
    // Debug builds: `WAYTTY_DEBUG_UNMOUNT_HELPER_TIMES=N` tries the debug
    // helper N times (default 1) before the real ones: past the budget.
    #[cfg(debug_assertions)]
    if let Some(p) = debug_path("WAYTTY_DEBUG_UNMOUNT_HELPER") {
        let times = std::env::var("WAYTTY_DEBUG_UNMOUNT_HELPER_TIMES").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
        for _ in 0..times {
            tries.insert(0, (p.as_os_str(), &["-u", "-z"]));
        }
    }
    let me = log_name();
    let deadline = Instant::now() + UNMOUNT_LIMIT;
    'mounts: for mp in mounts {
        for (prog, args) in tries.iter() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                eprintln!("{me}: out of time unmounting; leaving {} and the rest mounted", mp.shown.display());
                return;
            }
            let mut argv: Vec<&OsStr> = args.iter().map(|a| a.as_ref()).collect();
            argv.push(mp.arg.as_os_str());
            match run_bounded(prog, &argv, mp.fd, left.min(UNMOUNT_HELPER_LIMIT)) {
                Some(true) => continue 'mounts,
                Some(false) => {}
                // The next one may still manage, time permitting.
                None => eprintln!("{me}: {} {} timed out; killed it", prog.to_string_lossy(), mp.shown.display()),
            }
        }
        eprintln!("{me}: couldn't unmount {}", mp.shown.display());
    }
}

/// The FUSE mount `m` in the dir open as `dir` (at `canon`, where that file
/// descriptor resolves to), pinned: its root, opened (`O_PATH`) from `dir`
/// one name at a time without following a symlink, never leaving `dir`'s
/// mount nor passing a mount point (`mounts`: those in `dir`) on the way,
/// and verified to be that very mount: the root of the mount whose id
/// mountinfo gave. A name replaced since mountinfo was read (by a symlink,
/// a dir, another mount) fails that. Cached attributes only: the FUSE
/// filesystem is not asked. `Err`: why not.
fn pin_mount(dir: libc::c_int, canon: &Path, m: &Mount, mounts: &[PathBuf]) -> Result<OwnedFd, String> {
    use std::os::unix::ffi::OsStrExt;
    let outside = || "not reachable from its runtime dir without leaving it".to_string();
    let mut names = Vec::new();
    for c in m.point.strip_prefix(canon).map_err(|_| outside())?.components() {
        match c {
            std::path::Component::Normal(n) => names.push(std::ffi::CString::new(n.as_bytes()).map_err(|_| outside())?),
            _ => return Err(outside()),
        }
    }
    let last = names.pop().ok_or_else(outside)?;
    let here = mount_of(dir).ok_or_else(outside)?;
    let mut at = unsafe { std::os::fd::BorrowedFd::borrow_raw(dir) }.try_clone_to_owned().map_err(|e| e.to_string())?;
    let mut path = canon.to_path_buf();
    for n in names {
        path.push(OsStr::from_bytes(n.to_bytes()));
        // A mount inside another one goes with it (lazily unmounted).
        if mounts.contains(&path) {
            return Err(outside());
        }
        let next = open_dir_at(at.as_raw_fd(), &n).map_err(|_| outside())?;
        if mount_of(next.as_raw_fd()) != Some(here) {
            return Err(outside());
        }
        at = next;
    }
    let fd = unsafe {
        libc::openat(at.as_raw_fd(), last.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return Err(match e.raw_os_error() {
            // O_PATH opens a symlink itself, and then it is no dir.
            Some(libc::ELOOP | libc::ENOTDIR) => "it is a symlink (or no dir) now".into(),
            _ => e.to_string(),
        });
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    match mount_at(fd.as_raw_fd(), c"", libc::AT_EMPTY_PATH) {
        Some(((Some(id), _), true)) if id == m.id => Ok(fd),
        Some(((Some(id), _), root)) => Err(format!(
            "it is not that mount now (mount id {id}{}, not {})",
            if root { "" } else { ", not a mount's root" },
            m.id
        )),
        Some(((None, _), _)) => Err("its mount id is unknown (kernel too old)".into()),
        None => Err(std::io::Error::last_os_error().to_string()),
    }
}

/// Unmount the FUSE filesystems `fuse` (outermost first) in the stale dir
/// open as `dir` (at `canon`; `mounts`: every mount point in it), bounded as
/// in teardown (see `unmount_fuse_under`). Each goes to the helpers that
/// take one that way (`FD_HELPERS`) as `/proc/self/fd/N`, N its root,
/// pinned and verified (see `pin_mount`), which they inherit: they unmount
/// that very mount, not whatever its path leads to by then. One that fails
/// verification is left alone, logged.
fn unmount_stale(dir: libc::c_int, canon: &Path, fuse: &[Mount], mounts: &[PathBuf]) {
    let mut pinned = Vec::new();
    for m in fuse {
        if fuse.iter().any(|o| o.point != m.point && m.point.starts_with(&o.point)) {
            continue;
        }
        match pin_mount(dir, canon, m, mounts) {
            Ok(fd) => pinned.push((fd, &m.point)),
            Err(why) => tracing::warn!("not unmounting {}: {why}", m.point.display()),
        }
    }
    let targets: Vec<Target> = pinned
        .iter()
        .map(|(fd, mp)| Target { arg: format!("/proc/self/fd/{}", fd.as_raw_fd()).into(), fd: Some(fd.as_raw_fd()), shown: mp })
        .collect();
    unmount_fuse(&targets, FD_HELPERS);
}

/// Set in the watchdog (see `watchdog`), for messages.
static IS_WATCHDOG: AtomicBool = AtomicBool::new(false);

/// Who is talking, in messages on stderr (both go to the log).
fn log_name() -> &'static str {
    if IS_WATCHDOG.load(Ordering::Relaxed) { "waytty-watchdog" } else { "waytty" }
}

/// The session dir (or private `XDG_RUNTIME_DIR`) the watchdog unmounts in,
/// canonical (see `Launch::command`).
static UNMOUNT_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Set by teardown when the watchdog answered that nothing is mounted in
/// the session dir any more (see `LINK_UNMOUNT`); nothing else counts.
static UNMOUNT_CONFIRMED: AtomicBool = AtomicBool::new(false);

/// After `terminate_session`, the session gone: unless the watchdog answered
/// that it unmounted everything, look, and unmount the session's FUSE
/// filesystems still there here, whatever became of the watchdog (killed,
/// stopped, or gone during its last unmount: a panic never waits for its
/// answer). Bounded the same way (see `unmount_fuse_under`), each helper
/// killed at its deadline. Those helpers are waytty's, outside the session:
/// one would outlive it only if waytty died meanwhile too (and then the
/// next waytty unmounts, see `sweep_in`). Allocates (the panic hook calls it
/// after its teardown).
pub fn unmount_unless_confirmed() {
    if UNMOUNT_CONFIRMED.swap(false, Ordering::Relaxed) {
        return;
    }
    let Some(dir) = UNMOUNT_DIR.get() else { return };
    if fuse_mounts_under(dir).is_some_and(|m| m.is_empty()) {
        return;
    }
    tracing::warn!("with the session stopped, FUSE filesystems may still be mounted in {}; unmounting them here", dir.display());
    match unmount_fuse_under(dir) {
        Unmounted::All => tracing::info!("unmounted the session's FUSE filesystems"),
        r => tracing::warn!("unmounting the session's FUSE filesystems: {r:?}"),
    }
}

/// A mountinfo path field with its octal escapes (`\040` for a space...)
/// decoded.
fn unescape_mountinfo(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && let Some(o) = b.get(i + 1..i + 4).filter(|o| o.iter().all(|c| (b'0'..=b'7').contains(c)))
        {
            out.push(o.iter().fold(0u8, |v, c| v.wrapping_mul(8).wrapping_add(c - b'0')));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// The hidden first argument that makes waytty the session's watchdog (see
/// `watchdog`).
pub const WATCHDOG_ARG: &str = "--waytty-watchdog";

/// Gate messages: the session is in a cgroup of its own (followed by that
/// cgroup's path, as in /proc/PID/cgroup), or it isn't.
const GATE_CGROUP: u8 = b'c';
const GATE_NO_CGROUP: u8 = b'p';
/// The watchdog's message when the command exited, followed by one byte:
/// its exit status (128 + the signal if it was killed).
const LINK_EXITED: u8 = b'x';
/// waytty's one message on the link, during a normal teardown once
/// everything but the watchdog is stopped: kill whatever else is left and
/// unmount the session's FUSE filesystems now. The watchdog does (helpers
/// in the session, bounded: see `unmount_fuse_under`) and answers with
/// `LINK_UNMOUNT_RESULT`, then one byte: what is left (`Unmounted`, as it
/// looked again). The watchdog alone starts helpers, and it alone says
/// whether the mounts are gone; unless that unmount left nothing, it tries
/// again at the link's end of file. If it is gone or stuck (no answer),
/// waytty kills the session, the watchdog included. Unless the answer was
/// that nothing is left, waytty looks again once the session is gone, and
/// unmounts what is left itself (`unmount_unless_confirmed`).
const LINK_UNMOUNT: u8 = b'm';
const LINK_UNMOUNT_RESULT: u8 = b'r';

/// How long waytty waits for `LINK_UNMOUNT_RESULT`: the watchdog first
/// kills what is left (a second at most), then unmounts (`UNMOUNT_LIMIT`,
/// plus killing the last helper).
const UNMOUNT_REPLY_LIMIT: Duration = Duration::from_secs(2).saturating_add(UNMOUNT_LIMIT);

/// waytty's end of the link to the watchdog once the gate is open (-1:
/// none). It stays open until teardown is over (`terminate_session` closes
/// it): its end of file tells the watchdog to stop whatever is left,
/// unmounting first unless it already did (see `LINK_UNMOUNT`).
static LINK: AtomicI32 = AtomicI32::new(-1);

/// Holds the spawned child, the watchdog, before it runs anything, so it
/// can be put in its own cgroup first (see `contain`): no process of the
/// session ever starts outside it. Then the link between waytty and the
/// watchdog (a socket pair): see `watchdog`.
pub struct Gate {
    fd: OwnedFd,
    /// The real command's name, for messages.
    pub name: String,
}

/// waytty's end of the link to the watchdog: readable when the watchdog
/// reports the command's exit (see `link_event`).
pub struct Link(i32);

impl std::os::fd::AsFd for Link {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        // Open until `terminate_session`, after the event loop is done.
        unsafe { std::os::fd::BorrowedFd::borrow_raw(self.0) }
    }
}

/// What the watchdog said.
pub enum LinkEvent {
    /// The command exited with this status.
    Exited(i32),
    /// The watchdog is gone.
    Closed,
    /// Nothing (yet).
    None,
}

/// Read the watchdog's next message from `link`.
pub fn link_event(link: &Link) -> LinkEvent {
    let mut buf = [0u8; 16];
    let n = unsafe { libc::recv(link.0, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) };
    match n {
        0 => LinkEvent::Closed,
        n if n < 0 => match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EAGAIN | libc::EINTR) => LinkEvent::None,
            _ => LinkEvent::Closed,
        },
        n if n >= 2 && buf[0] == LINK_EXITED => LinkEvent::Exited(buf[1] as i32),
        _ => LinkEvent::None,
    }
}

impl Gate {
    /// Let the watchdog start the real command. `cgroup`: the cgroup of its
    /// own the session is in, if any (`contain`); the watchdog checks it is
    /// in exactly that one before it ever writes its `cgroup.kill`. Returns
    /// the link, kept open until `terminate_session` (it is close-on-exec,
    /// so nothing else waytty starts holds it).
    pub fn open(self, cgroup: Option<&str>) -> Link {
        use std::os::fd::IntoRawFd;
        let mut msg = vec![if cgroup.is_some() { GATE_CGROUP } else { GATE_NO_CGROUP }];
        msg.extend_from_slice(cgroup.unwrap_or_default().as_bytes());
        let n = unsafe { libc::send(self.fd.as_raw_fd(), msg.as_ptr().cast(), msg.len(), libc::MSG_NOSIGNAL) };
        if n != msg.len() as isize {
            tracing::warn!("starting {}: {}", self.name, std::io::Error::last_os_error());
        }
        let fd = self.fd.into_raw_fd();
        LINK.store(fd, Ordering::Relaxed);
        Link(fd)
    }
}

impl Launch {
    /// The child command: the watchdog (waytty itself, see `watchdog`) in
    /// its own session and process group (so it never touches our terminal
    /// and is stopped as a whole), output to `log`, and no blocked signals.
    /// It waits at the returned `Gate` before starting the real command.
    pub fn command(&self, log: &File) -> anyhow::Result<(std::process::Command, Gate)> {
        use std::os::unix::process::CommandExt;
        // The watchdog would only report this in the log.
        if find_in_path(&self.argv[0]).is_none() {
            bail!("`{}` not found (not in PATH, or not executable)", self.argv[0].to_string_lossy());
        }
        // Datagrams with an end: the gate message, the exit status, and
        // either side's end of file.
        let mut fds = [0; 2];
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error()).context("creating a socket pair");
        }
        let (theirs, ours) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        // This very binary, even if it was replaced or deleted since.
        let mut cmd = std::process::Command::new("/proc/self/exe");
        cmd.arg0("waytty-watchdog");
        if self.isolate {
            for var in ISOLATED_UNSET {
                cmd.env_remove(var);
            }
        }
        // The runtime dir locks go to the watchdog alone (see `SESSION_LOCK`):
        // the session dir's and the private `XDG_RUNTIME_DIR`'s, if any.
        let locks: Vec<i32> =
            [&SESSION_LOCK_FD, &RUNTIME_LOCK_FD].iter().map(|l| l.load(Ordering::Relaxed)).filter(|&fd| fd >= 0).collect();
        let lock_arg = locks.iter().map(i32::to_string).collect::<Vec<_>>().join(",");
        // What waytty unmounts itself unless the watchdog says it did (see
        // `unmount_unless_confirmed`).
        if let Some(dir) = self.runtime_dir.as_deref().and_then(|d| std::fs::canonicalize(d).ok()) {
            let _ = UNMOUNT_DIR.set(dir);
        }
        cmd.arg(WATCHDOG_ARG)
            .arg(lock_arg)
            .arg(self.runtime_dir.as_deref().map(Path::as_os_str).unwrap_or_default())
            .args(&self.argv)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .env(SESSION_TAG_VAR, session_tag())
            .env_remove("WAYLAND_SOCKET")
            .env_remove("DISPLAY")
            .stdin(theirs)
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?);
        unsafe {
            cmd.pre_exec(move || {
                for &fd in &locks {
                    libc::fcntl(fd, libc::F_SETFD, 0);
                }
                libc::setsid();
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
                Ok(())
            });
        }
        let name = Path::new(&self.argv[0]).file_name().unwrap_or(self.argv[0].as_os_str()).to_string_lossy().into_owned();
        Ok((cmd, Gate { fd: ours, name }))
    }
}

/// The desktop the watchdog started (0: none, or reaped).
static WATCHED: AtomicI32 = AtomicI32::new(0);

/// A handler that does nothing: SIGCHLD only has to interrupt `ppoll`.
extern "C" fn ignore_signal(_: libc::c_int) {}

extern "C" fn forward_signal(sig: libc::c_int) {
    let pid = WATCHED.load(Ordering::Relaxed);
    if pid > 0 {
        unsafe { libc::kill(pid, sig) };
    }
}

/// `waytty --waytty-watchdog LOCK_FDS RUNTIME_DIR COMMAND...`: the session's first
/// process, in its cgroup and process group, with its link to waytty (a
/// socket pair, see `Gate`) on stdin. A child subreaper: every process of
/// the session that loses its parent becomes its child, so it is found by
/// its parent chain alone (no need to read its environment).
///
/// It waits at the gate, then starts COMMAND (stdin from /dev/null),
/// forwards termination signals sent to it alone to it, and reports its
/// exit status to waytty (128 + the signal if it was killed). It never
/// exits because the command did: it waits for the link's end of file,
/// which comes when waytty is done with its own teardown or dies (SIGKILL,
/// say). Then it always stops whatever is left: it kills the whole session,
/// itself included, through its cgroup's `cgroup.kill`; without a cgroup,
/// every process of its process group, every descendant (orphans included,
/// see above) and every process carrying the session tag (see
/// `SESSION_TAG_VAR`). After a normal teardown, nothing is left.
///
/// It alone unmounts the FUSE filesystems in RUNTIME_DIR (if not empty):
/// when waytty asks (`LINK_UNMOUNT`, normal teardown), answering what is
/// left, and at the end of file unless an unmount already left nothing
/// (waytty killed, its panic hook, or that unmount failed). Always once
/// everything else is killed, and bounded (see `unmount_fuse_under`): a
/// stalled helper never keeps the session alive. The helpers are its
/// children: in the session's cgroup (`cgroup.kill` takes them) or process
/// group (killed with it), whatever happens to waytty. Whether waytty is
/// still there is never guessed (from `getppid`, say: a killed parent's
/// socket closes before its children are reparented).
///
/// LOCK_FDS (comma-separated, may be empty): the runtime dirs' locks (see
/// `SESSION_LOCK`), inherited, kept (close-on-exec) until it exits, so the
/// dirs count as live while it does.
///
/// Nothing it is given is taken on trust: the link's other end must be its
/// parent (waytty), RUNTIME_DIR must be that waytty's session runtime dir
/// (see `check_session_dir`), the cgroup must be exactly the one waytty made
/// for it, and the tag must be that waytty's. Whatever doesn't check out is
/// left alone.
///
/// waytty itself rather than a shell: no quoting, a real cgroup check, and
/// the same /proc scan as teardown.
pub fn watchdog(args: Vec<OsString>) -> ! {
    unsafe { libc::prctl(libc::PR_SET_NAME, c"waytty-watchdog".as_ptr()) };
    IS_WATCHDOG.store(true, Ordering::Relaxed);
    let [locks, runtime_dir, program, rest @ ..] = &args[..] else {
        eprintln!("waytty: {WATCHDOG_ARG} needs lock fds, a runtime dir and a command");
        std::process::exit(2);
    };
    // Kept, but never passed on.
    for fd in locks.to_str().unwrap_or_default().split(',').filter_map(|l| l.parse::<i32>().ok()).filter(|&fd| fd > 2) {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let refuse = || -> ! {
        eprintln!("waytty: {WATCHDOG_ARG} is for waytty's own use");
        std::process::exit(2);
    };
    // waytty starts it in a session of its own: its process group is the
    // session's, never someone else's.
    if unsafe { libc::getsid(0) } != std::process::id() as i32 {
        refuse();
    }
    // The other end of the link is waytty, our parent (for a socket pair,
    // the peer is the process that made it).
    let waytty = unsafe { libc::getppid() };
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let peer = unsafe { libc::getsockopt(0, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    if peer != 0 || cred.pid != waytty || cred.uid != unsafe { libc::getuid() } {
        refuse();
    }
    let runtime_dir_arg_empty = runtime_dir.is_empty();
    let runtime_dir = (!runtime_dir.is_empty()).then(|| Path::new(runtime_dir)).and_then(|d| {
        let user_rt = initial_env(waytty, "XDG_RUNTIME_DIR");
        check_session_dir(d, user_rt.as_deref(), Some(waytty as u32))
            .or_else(|e| check_private_runtime_dir(d).map_err(|e2| format!("{e}; {e2}")))
            .inspect_err(|e| eprintln!("waytty-watchdog: won't unmount anything in {}: {e}", d.display()))
            .ok()
    });
    let tag = std::env::var(SESSION_TAG_VAR).ok().filter(|t| {
        let ok = tag_of(t, waytty);
        if !ok {
            eprintln!("waytty-watchdog: ignoring {SESSION_TAG_VAR}={t}: not waytty {waytty}'s");
        }
        ok
    });
    // As a subreaper from the start, nothing the session starts can escape
    // to init by double-forking.
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };

    // waytty gone before it opened the gate: nothing was started.
    let mut gate = [0u8; 4096];
    let n = loop {
        let n = unsafe { libc::recv(0, gate.as_mut_ptr().cast(), gate.len(), 0) };
        if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        break n;
    };
    if n <= 0 {
        std::process::exit(1);
    }
    let gate = &gate[..n as usize];
    let cg = match gate.split_first() {
        Some((&GATE_CGROUP, cg)) => own_cgroup(cg, waytty),
        _ => None,
    };
    // The link moves to a close-on-exec fd; the command gets /dev/null.
    let link = unsafe { libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3) };
    let null = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if link < 0 || null < 0 || unsafe { libc::dup2(null, 0) } < 0 {
        eprintln!("waytty-watchdog: {}", std::io::Error::last_os_error());
        std::process::exit(1);
    }
    unsafe { libc::close(null) };
    let report = |code: i32| {
        let msg = [LINK_EXITED, code.clamp(0, 255) as u8];
        unsafe { libc::send(link, msg.as_ptr().cast(), msg.len(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
    };

    let pid = match std::process::Command::new(program).args(rest).spawn() {
        Ok(c) => c.id() as i32,
        Err(e) => {
            eprintln!("waytty: starting {}: {e}", program.to_string_lossy());
            report(if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 });
            0
        }
    };
    // What only the command was to inherit (GNOME's address pipe): a pipe
    // held open here too would never report its end.
    for fd in 3..4096 {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
            unsafe { libc::close(fd) };
        }
    }
    WATCHED.store(pid, Ordering::Relaxed);
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
        unsafe { libc::signal(sig, forward_signal as *const () as libc::sighandler_t) };
    }
    // SIGCHLD stays blocked except while waiting in ppoll, so a child's
    // exit always interrupts the wait.
    unsafe {
        libc::signal(libc::SIGCHLD, ignore_signal as *const () as libc::sighandler_t);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGCHLD);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
    let pgid = unsafe { libc::getpgrp() };
    let since = read_stat(std::process::id() as i32).map_or(0, |s| s.3);
    // Everyone but us, killed: with cgroup.procs (cgroup.kill would take us
    // too); without a cgroup (or `use_cg` false), as teardown's scan finds
    // them. Our own unmount helpers included (none runs meanwhile).
    let kill_rest = |use_cg: bool| {
        if let Some((_, procs)) = cg.as_ref().filter(|_| use_cg) {
            for _ in 0..50 {
                reap_all();
                if cg_signal(procs.as_raw_fd(), libc::SIGKILL, 0).is_some_and(|(n, _)| n == 0) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            return;
        }
        let mut procs = SCAN.lock().unwrap_or_else(|p| p.into_inner());
        for _ in 0..50 {
            reap_all();
            let mut found = 0;
            let scanned = scan_session(pgid, tag.as_deref(), since, &mut procs[..], |p| {
                unsafe { libc::kill(p, libc::SIGKILL) };
                found += 1;
            });
            let complete = match scanned {
                Some((n, complete)) => {
                    for p in procs[..n].iter().filter(|p| p.member) {
                        unsafe { libc::kill(p.pid, libc::SIGKILL) };
                        found += 1;
                    }
                    complete
                }
                None => false,
            };
            if complete && found == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    // What is left of the FUSE filesystems; nothing to do without a session
    // dir, unknown with one that didn't check out.
    let unmount = || match &runtime_dir {
        Some(d) => unmount_fuse_under(&d.path),
        None if runtime_dir_arg_empty => Unmounted::All,
        None => Unmounted::Unknown,
    };
    // Past the gate, waytty only ever sends `LINK_UNMOUNT`: wait for the
    // link's end, reaping the command (reported) and orphans (not), and
    // unmounting when asked, meanwhile. ECONNRESET (waytty closed its end
    // with our exit report unread) comes once, before what waytty sent:
    // read on.
    let mut unmounted = false;
    loop {
        loop {
            let mut status = 0;
            let p = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if p <= 0 {
                break;
            }
            if p == pid {
                WATCHED.store(0, Ordering::Relaxed);
                report(if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else if libc::WIFSIGNALED(status) {
                    128 + libc::WTERMSIG(status)
                } else {
                    1
                });
            }
        }
        let mut asked = false;
        let closed = loop {
            let mut b = 0u8;
            let n = unsafe { libc::recv(link, (&raw mut b).cast(), 1, libc::MSG_DONTWAIT) };
            match n {
                0 => break true,
                1 => asked |= b == LINK_UNMOUNT,
                _ => match std::io::Error::last_os_error().raw_os_error() {
                    Some(libc::EAGAIN | libc::EINTR) => break false,
                    Some(libc::ECONNRESET) => {}
                    _ => break true,
                },
            }
        };
        // Also if waytty is gone since it asked: then the end of file below
        // needs no second try if this one left nothing.
        if asked {
            eprintln!("waytty-watchdog: waytty asked to unmount; stopping the rest of the session first");
            kill_rest(true);
            let result = unmount();
            eprintln!("waytty-watchdog: unmount result: {result:?}");
            unmounted |= result == Unmounted::All;
            let msg = [LINK_UNMOUNT_RESULT, result.byte()];
            unsafe { libc::send(link, msg.as_ptr().cast(), msg.len(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
        }
        if closed {
            break;
        }
        let mut pfd = libc::pollfd { fd: link, events: libc::POLLIN, revents: 0 };
        let mut unblocked: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut unblocked);
            libc::ppoll(&mut pfd, 1, std::ptr::null(), &unblocked);
        }
    }
    eprintln!(
        "waytty-watchdog: waytty is done or gone; stopping whatever is left of the session{}",
        if unmounted { "" } else { " (unmounting first)" }
    );
    // Unless an unmount already left nothing: again, once the rest is killed.
    if !unmounted {
        kill_rest(true);
        let result = unmount();
        eprintln!("waytty-watchdog: unmount result: {result:?}");
    }
    if let Some((kill, _)) = &cg
        && unsafe { libc::write(kill.as_raw_fd(), b"1".as_ptr().cast(), 1) } == 1
    {
        // Killed with the rest of the cgroup.
        loop {
            unsafe { libc::pause() };
        }
    }
    // No cgroup (or cgroup.kill failed): the scan, then the process group.
    kill_rest(false);
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
    std::process::exit(137);
}

/// Variable `name` from the environment process `pid` started with.
fn initial_env(pid: i32, name: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    env.split(|&b| b == 0)
        .find_map(|kv| kv.strip_prefix(name.as_bytes())?.strip_prefix(b"="))
        .map(|v| PathBuf::from(OsStr::from_bytes(v)))
}

/// Whether `tag` is a session tag of waytty `pid` (see `session_tag`).
fn tag_of(tag: &str, pid: i32) -> bool {
    tag.split_once('-')
        .is_some_and(|(p, t)| p == pid.to_string() && !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `name` is the name of a cgroup waytty `pid` made for its session:
/// a user scope `waytty-<pid>-<hex>.scope` or a delegated cgroup
/// `waytty-session-<pid>` (see `contain`).
fn session_cgroup_name(name: &str, pid: i32) -> bool {
    if name == format!("waytty-session-{pid}") {
        return true;
    }
    name.strip_prefix(&format!("waytty-{pid}-"))
        .and_then(|s| s.strip_suffix(".scope"))
        .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The watchdog's own cgroup's `cgroup.kill` and `cgroup.procs`, opened,
/// if that cgroup is exactly `expected`, the one waytty `waytty` made for
/// the session (`contain`): never a cgroup it merely runs in.
fn own_cgroup(expected: &[u8], waytty: i32) -> Option<(OwnedFd, OwnedFd)> {
    let cg = cgroup_of("self")?;
    let name = cg.rsplit('/').next()?;
    if cg.as_bytes() != expected || !session_cgroup_name(name, waytty) {
        eprintln!(
            "waytty-watchdog: not in the session's cgroup (in {cg}, expected {}); won't kill a cgroup",
            String::from_utf8_lossy(expected)
        );
        return None;
    }
    let dir = cgroup2_mount()?.join(cg.trim_start_matches('/'));
    let open = |name: &str, write: bool| match OpenOptions::new()
        .read(!write)
        .write(write)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(dir.join(name))
    {
        Ok(f) => Some(OwnedFd::from(f)),
        Err(e) => {
            eprintln!("waytty-watchdog: {}: {e}", dir.join(name).display());
            None
        }
    };
    Some((open("cgroup.kill", true)?, open("cgroup.procs", false)?))
}

pub fn find_in_path(prog: &OsStr) -> Option<PathBuf> {
    if prog.as_encoded_bytes().contains(&b'/') {
        return Path::new(prog).is_file().then(|| PathBuf::from(prog));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(prog)).find(|p| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0)
    })
}

/// Make sure `XDG_RUNTIME_DIR` is usable. If it is unset (e.g. sshd without
/// PAM), create a private 0700 directory (`waytty-runtime-<uid>-XXXXXX` in
/// the temp dir) and use it. Returns that directory, which
/// `remove_runtime_dirs` removes on exit (the next waytty's sweep after a
/// SIGKILL).
pub fn ensure_runtime_dir() -> anyhow::Result<Option<PathBuf>> {
    use std::os::unix::ffi::OsStrExt;
    if std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|d| Path::new(&d).is_dir()) {
        return Ok(None);
    }
    let uid = unsafe { libc::getuid() };
    let tmp = std::env::temp_dir();
    let mut template = tmp.join(format!("waytty-runtime-{uid}-XXXXXX")).into_os_string().into_encoded_bytes();
    template.push(0);
    // mkdtemp creates the directory with mode 0700.
    let p = unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) };
    if p.is_null() {
        return Err(std::io::Error::last_os_error()).context("creating a private XDG_RUNTIME_DIR");
    }
    template.pop();
    let dir = PathBuf::from(unsafe { OsString::from_encoded_bytes_unchecked(template) });
    // Locked for the session's lifetime, like a session dir (see
    // `SESSION_LOCK`): the next waytty's sweep removes it after a SIGKILL
    // (`sweep_stale_session_dirs`), never while it lives.
    match lock_dir(&dir) {
        Ok(lock) => {
            use std::os::fd::IntoRawFd;
            RUNTIME_LOCK_FD.store(lock.into_raw_fd(), Ordering::Relaxed);
        }
        Err(e) => {
            // Just made, by us alone: holds at most the lock file.
            for f in [SESSION_LOCK, SESSION_LOCK_NEW] {
                let _ = std::fs::remove_file(dir.join(OsStr::from_bytes(f.to_bytes())));
            }
            let _ = std::fs::remove_dir(&dir);
            return Err(e).with_context(|| format!("locking {}", dir.display()));
        }
    }
    // Single-threaded at this point.
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", &dir) };
    register_runtime_dir(&dir);
    // Removed with the dir on exit, also when a session dir in it means
    // only what waytty put there goes (see `remove_dirs`).
    register_runtime_file(dir.join(OsStr::from_bytes(SESSION_LOCK.to_bytes())));
    Ok(Some(dir))
}

/// Open the log file: mode 0600, never through a symlink. The default path is
/// created exclusively (it contains our pid, so it must not exist yet).
pub fn open_log(path: &Path, exclusive: bool) -> anyhow::Result<File> {
    let mut o = OpenOptions::new();
    o.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    if exclusive {
        o.write(true).create_new(true);
    } else {
        o.append(true).create(true);
    }
    o.open(path).with_context(|| format!("opening log file {}", path.display()))
}

/// Default log path: in the runtime dir when the system provides one,
/// otherwise in waytty's state dir (a private runtime dir is removed on exit).
pub fn default_log_path(private_runtime: bool) -> anyhow::Result<PathBuf> {
    let name = format!("waytty-{}.log", std::process::id());
    if !private_runtime
        && let Some(d) = std::env::var_os("XDG_RUNTIME_DIR") {
            return Ok(PathBuf::from(d).join(name));
        }
    Ok(state_dir()?.join(name))
}

/// Let orphaned descendants (daemons that double-fork or setsid) reparent to
/// waytty instead of init, so they can be found and stopped on exit.
pub fn become_subreaper() {
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
}

/// Set in the child's environment, and so inherited by everything the
/// session starts: teardown also stops processes that left both the child's
/// process group and waytty's process tree but still carry it.
pub const SESSION_TAG_VAR: &str = "WAYTTY_SESSION";

/// This run's value of `SESSION_TAG_VAR` (see `session_tag`).
static SESSION_TAG: OnceLock<String> = OnceLock::new();

/// This run's session tag: waytty's pid and start time, so a stale tag from
/// an earlier run with the same pid doesn't match.
pub fn session_tag() -> &'static str {
    SESSION_TAG.get_or_init(|| {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        format!("{}-{}", std::process::id(), t.as_nanos())
    })
}

/// The session's cgroup files, opened once it is contained (-1: none).
/// Teardown writes `cgroup.kill` and reads `cgroup.procs` and
/// `cgroup.events` through these, so it needs no new file descriptors and
/// no allocation, and finds every process of the session whatever /proc
/// says.
static CG_KILL: AtomicI32 = AtomicI32::new(-1);
static CG_PROCS: AtomicI32 = AtomicI32::new(-1);
static CG_EVENTS: AtomicI32 = AtomicI32::new(-1);
/// A cgroup waytty made itself (in a delegated subtree), removed once empty.
static CG_OWN_DIR: OnceLock<std::ffi::CString> = OnceLock::new();
/// When the session started (its first process's start time, in clock
/// ticks since boot): only processes started since can carry its tag.
static SESSION_START: AtomicU64 = AtomicU64::new(0);

/// Put the child (`pid`, still waiting at its `Gate`) in a cgroup of its
/// own, so teardown can stop every process of the session with
/// `cgroup.kill`, including daemons that left its process group and process
/// tree. In order of preference:
///
/// 1. A transient scope of the systemd user manager (`waytty-<pid>-<n>.scope`,
///    what `systemd-run --user --scope` makes). waytty talks to the manager
///    on its own session bus (the one in its own environment); the child
///    never gets that bus. The scope is removed by systemd once empty.
/// 2. A new cgroup in a delegated subtree waytty runs in (a cgroup with
///    systemd's `user.delegate` mark), removed again after teardown.
/// 3. Neither: teardown falls back to the process group and /proc.
///
/// Returns the child's cgroup (as in /proc/PID/cgroup) if it is one of its
/// own. Also notes when the session started (see `SESSION_START`).
pub fn contain(pid: i32, name: &str) -> Option<String> {
    // Not yet reaped (waytty reaps in its event loop, which runs later), so
    // this is the watchdog even if it died already.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if let Ok(fd) = i32::try_from(pidfd)
        && fd >= 0
    {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        WATCHDOG_PIDFD.store(fd, Ordering::Relaxed);
    }
    if let Ok((_, _, _, start)) = read_stat(pid) {
        SESSION_START.store(start, Ordering::Relaxed);
    }
    #[cfg(debug_assertions)]
    if DEBUG_NO_CGROUP.load(Ordering::Relaxed) {
        tracing::warn!("WAYTTY_DEBUG_NO_CGROUP=1: no cgroup for the session");
        return None;
    }
    let Some(mount) = cgroup2_mount() else {
        tracing::warn!("no cgroup v2 mount; stopping the session through its process group and /proc");
        return None;
    };
    let scope = systemd_scope(pid, name);
    let (how, cg) = match scope {
        Ok(cg) => ("systemd user scope", cg),
        Err(scope_err) => match delegated_cgroup(pid, &mount) {
            Ok(cg) => ("delegated cgroup", cg),
            Err(e) => {
                tracing::warn!(
                    "no cgroup for the session (user scope: {scope_err:#}; delegated cgroup: {e:#}); \
                     stopping it through its process group and /proc"
                );
                return None;
            }
        },
    };
    let dir = mount.join(cg.trim_start_matches('/'));
    match open_cgroup(&dir) {
        Ok(()) => tracing::info!("session in {how} {}", dir.display()),
        Err(e) => tracing::warn!("session in {how} {}, but {e:#}; stopping it through its process group and /proc", dir.display()),
    }
    Some(cg)
}

/// Where cgroup v2 is mounted (normally /sys/fs/cgroup).
fn cgroup2_mount() -> Option<PathBuf> {
    let info = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    info.lines().find_map(|l| {
        let (pre, post) = l.split_once(" - ")?;
        let mp = pre.split(' ').nth(4)?;
        (post.split(' ').next()? == "cgroup2").then(|| PathBuf::from(mp.replace("\\040", " ")))
    })
}

/// `pid`'s cgroup v2 path (`/user.slice/...`).
fn cgroup_of(pid: &str) -> Option<String> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    s.lines().find_map(|l| l.strip_prefix("0::")).map(str::to_string)
}

/// `s` escaped as a D-Bus address value.
fn dbus_escape(s: &[u8]) -> String {
    let mut out = String::new();
    for &b in s {
        if b.is_ascii_alphanumeric() || b"-_/.\\".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02x}"));
        }
    }
    out
}

/// Ask the systemd user manager for a transient scope holding `pid`; returns
/// the scope's cgroup once `pid` is in it.
fn systemd_scope(pid: i32, name: &str) -> anyhow::Result<String> {
    use zbus::zvariant::Value;
    let addr = match std::env::var_os("DBUS_SESSION_BUS_ADDRESS").filter(|a| !a.is_empty()) {
        Some(a) => a.into_string().map_err(|_| anyhow::anyhow!("DBUS_SESSION_BUS_ADDRESS is not UTF-8"))?,
        None => {
            let rt = std::env::var_os("XDG_RUNTIME_DIR").context("no session bus (DBUS_SESSION_BUS_ADDRESS and XDG_RUNTIME_DIR unset)")?;
            let bus = Path::new(&rt).join("bus");
            if !std::fs::symlink_metadata(&bus).is_ok_and(|m| std::os::unix::fs::FileTypeExt::is_socket(&m.file_type())) {
                bail!("no session bus (DBUS_SESSION_BUS_ADDRESS unset, no {})", bus.display());
            }
            format!("unix:path={}", dbus_escape(bus.as_os_str().as_encoded_bytes()))
        }
    };
    let conn = zbus::blocking::connection::Builder::address(addr.as_str())?
        .method_timeout(Duration::from_secs(5))
        .build()
        .context("connecting to the session bus")?;
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let unit = format!("waytty-{}-{:x}.scope", std::process::id(), t.subsec_nanos() ^ (pid as u32));
    let props: Vec<(&str, Value)> = vec![
        ("Description", Value::from(format!("waytty session ({name})"))),
        ("PIDs", Value::from(vec![pid as u32])),
        ("CollectMode", Value::from("inactive-or-failed")),
    ];
    let aux: Vec<(&str, Vec<(&str, Value)>)> = Vec::new();
    conn.call_method(
        Some("org.freedesktop.systemd1"),
        "/org/freedesktop/systemd1",
        Some("org.freedesktop.systemd1.Manager"),
        "StartTransientUnit",
        &(unit.as_str(), "fail", props, aux),
    )
    .context("StartTransientUnit")?;
    // The job runs asynchronously: wait until the child is in the scope.
    let pid_s = pid.to_string();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(cg) = cgroup_of(&pid_s)
            && cg.rsplit('/').next() == Some(unit.as_str())
        {
            return Ok(cg);
        }
        if Instant::now() > deadline {
            bail!("{unit} was created, but the session didn't move into it");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Make a cgroup for the session under waytty's own, if that one is
/// delegated (systemd's `Delegate=yes`), and move `pid` into it. Returns its
/// cgroup.
fn delegated_cgroup(pid: i32, mount: &Path) -> anyhow::Result<String> {
    let own = cgroup_of("self").context("reading /proc/self/cgroup")?;
    let dir = mount.join(own.trim_start_matches('/'));
    if !delegated(&dir) {
        bail!("{} is not delegated", dir.display());
    }
    let sub = dir.join(format!("{SESSION_DIR_PREFIX}{}", std::process::id()));
    DirBuilder::new().mode(0o755).create(&sub).with_context(|| format!("creating {}", sub.display()))?;
    if let Err(e) = std::fs::write(sub.join("cgroup.procs"), pid.to_string()) {
        let _ = std::fs::remove_dir(&sub);
        return Err(e).with_context(|| format!("moving the session into {}", sub.display()));
    }
    let _ = CG_OWN_DIR.set(std::ffi::CString::new(sub.as_os_str().as_encoded_bytes())?);
    Ok(format!("{}/{SESSION_DIR_PREFIX}{}", own.trim_end_matches('/'), std::process::id()))
}

/// Whether the cgroup `dir` is delegated to us (systemd's `user.delegate`
/// or `trusted.delegate` mark).
fn delegated(dir: &Path) -> bool {
    let Ok(c_dir) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else { return false };
    [c"user.delegate", c"trusted.delegate"].iter().any(|attr| {
        let mut v = [0u8; 8];
        let n = unsafe { libc::getxattr(c_dir.as_ptr(), attr.as_ptr(), v.as_mut_ptr().cast(), v.len()) };
        n == 1 && v[0] == b'1'
    })
}

/// Remove the cgroups that earlier runs made in the delegated subtree waytty
/// runs in (see `delegated_cgroup`) and left behind, killed (SIGKILL) before
/// their teardown removed them: the watchdog stops the session but can't
/// remove the cgroup it is in. Only those named as ours
/// (`waytty-session-<pid>`), with that waytty gone (or our own pid, whose
/// cgroup isn't made yet: a leftover) and no process left in them
/// (`cgroup.events` says `populated 0`), and only with `rmdir` (which fails
/// on one with processes or cgroups in it).
fn sweep_stale_cgroups() {
    use std::os::unix::ffi::OsStrExt;
    let (Some(mount), Some(own)) = (cgroup2_mount(), cgroup_of("self")) else { return };
    let dir = mount.join(own.trim_start_matches('/'));
    if !delegated(&dir) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    let me = std::process::id();
    for entry in entries.flatten() {
        let Some(pid) = session_dir_pid(entry.file_name().as_bytes()) else { continue };
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let path = entry.path();
        let events = std::fs::read_to_string(path.join("cgroup.events")).ok();
        if !stale_cgroup(pid, events.as_deref(), me, pid_gone) {
            continue;
        }
        match std::fs::remove_dir(&path) {
            Ok(()) => tracing::info!("removed cgroup {}, left behind by waytty {pid}", path.display()),
            Err(e) => tracing::warn!("not removing cgroup {}, left behind by waytty {pid}: {e}", path.display()),
        }
    }
}

/// Whether a cgroup waytty `pid` made (`delegated_cgroup`) is a leftover to
/// remove: `events` (its `cgroup.events`) says it is empty, and that waytty
/// is `gone` (or is us, `me`: ours isn't made yet).
fn stale_cgroup(pid: u32, events: Option<&str>, me: u32, gone: impl Fn(u32) -> bool) -> bool {
    let empty = events.is_some_and(|e| e.lines().any(|l| l == "populated 0"));
    empty && (pid == me || gone(pid))
}

/// Open the cgroup files teardown uses (see `CG_KILL`).
fn open_cgroup(dir: &Path) -> anyhow::Result<()> {
    use std::os::fd::IntoRawFd;
    let open = |name: &str, write: bool| {
        OpenOptions::new()
            .read(!write)
            .write(write)
            .custom_flags(libc::O_CLOEXEC)
            .open(dir.join(name))
            .with_context(|| format!("can't open its {name}"))
    };
    let (kill, procs, events) = (open("cgroup.kill", true)?, open("cgroup.procs", false)?, open("cgroup.events", false)?);
    if cg_populated(events.as_raw_fd()).is_none() {
        bail!("can't read its cgroup.events");
    }
    CG_PROCS.store(procs.into_raw_fd(), Ordering::Relaxed);
    CG_EVENTS.store(events.into_raw_fd(), Ordering::Relaxed);
    CG_KILL.store(kill.into_raw_fd(), Ordering::Relaxed);
    Ok(())
}

fn cg_fd(fd: &AtomicI32) -> Option<i32> {
    Some(fd.load(Ordering::Relaxed)).filter(|&fd| fd >= 0)
}

/// Whether the cgroup open as `events` (its `cgroup.events`) still has
/// processes, in it or below. Allocation-free.
fn cg_populated(events: i32) -> Option<bool> {
    let mut buf = [0u8; 256];
    let n = unsafe { libc::pread(events, buf.as_mut_ptr().cast(), buf.len(), 0) };
    let buf = &buf[..usize::try_from(n).ok()?];
    let key = b"populated ";
    let at = buf.windows(key.len()).position(|w| w == key)? + key.len();
    match buf.get(at)? {
        b'0' => Some(false),
        b'1' => Some(true),
        _ => None,
    }
}

/// Send `sig` (0: none) to every process listed in the `cgroup.procs` open
/// as `procs` but `spare` (0: none); returns how many there were, and
/// whether `spare` was listed. Allocation-free.
fn cg_signal(procs: i32, sig: i32, spare: i32) -> Option<(usize, bool)> {
    if unsafe { libc::lseek(procs, 0, libc::SEEK_SET) } < 0 {
        return None;
    }
    let me = std::process::id() as i64;
    let mut count = 0;
    let mut spared = false;
    let mut num: Option<i64> = None;
    let mut handle = |pid: i64| {
        if spare > 0 && pid == spare as i64 {
            spared = true;
        } else if pid > 0 && pid != me && pid <= i32::MAX as i64 {
            if sig != 0 {
                unsafe { libc::kill(pid as i32, sig) };
            }
            count += 1;
        }
    };
    let mut buf = [0u8; 4096];
    loop {
        let n = unsafe { libc::read(procs, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            return None;
        }
        if n == 0 {
            break;
        }
        for &b in &buf[..n as usize] {
            if b.is_ascii_digit() {
                num = Some(num.unwrap_or(0).saturating_mul(10).saturating_add((b - b'0') as i64));
            } else if let Some(pid) = num.take() {
                handle(pid);
            }
        }
    }
    if let Some(pid) = num {
        handle(pid);
    }
    Some((count, spared))
}

/// A process seen in /proc.
#[derive(Clone, Copy)]
struct Proc {
    pid: i32,
    ppid: i32,
    /// Part of the session.
    member: bool,
}

/// Room for this many processes in the table the scan resolves descendants
/// in (more than a desktop machine runs). A fixed buffer: teardown also runs
/// from the panic hook, where it must not allocate. Every process is still
/// looked at; past this the scan reports itself incomplete.
const MAX_PROCS: usize = 32768;

static SCAN: Mutex<[Proc; MAX_PROCS]> = Mutex::new([Proc { pid: 0, ppid: 0, member: false }; MAX_PROCS]);

/// `buf` as a NUL-terminated `/proc/<pid>/<file>` path.
fn proc_path<'a>(buf: &'a mut [u8; 64], pid: i32, file: &[u8]) -> &'a std::ffi::CStr {
    let mut digits = [0u8; 12];
    let mut n = 0;
    let mut v = pid.unsigned_abs();
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let mut len = 0;
    for &b in b"/proc/".iter().chain(digits[..n].iter().rev()).chain(b"/").chain(file.iter().take(32)) {
        buf[len] = b;
        len += 1;
    }
    buf[len] = 0;
    std::ffi::CStr::from_bytes_with_nul(&buf[..=len]).unwrap_or(c"/proc/0/stat")
}

/// Why a /proc read failed: the process is gone, or not ours to read (a
/// non-dumpable one, say: that tells nothing about it), or the read itself
/// failed (no file descriptors left, say), so the scan can't be trusted.
enum ReadError {
    Gone,
    Denied,
    Failed,
}

impl ReadError {
    fn from_errno() -> ReadError {
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ENOENT | libc::ESRCH) => ReadError::Gone,
            Some(libc::EACCES | libc::EPERM) => ReadError::Denied,
            _ => ReadError::Failed,
        }
    }
}

/// Open `/proc/<pid>/<file>` read-only.
fn open_proc(pid: i32, file: &[u8]) -> Result<i32, ReadError> {
    let mut path = [0u8; 64];
    let path = proc_path(&mut path, pid, file);
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd >= 0 { Ok(fd) } else { Err(ReadError::from_errno()) }
}

/// `/proc/<pid>/stat`: (state, ppid, pgrp, start time in clock ticks since
/// boot).
fn read_stat(pid: i32) -> Result<(u8, i32, i32, u64), ReadError> {
    // Never denied: a process that isn't readable is not one we can stop.
    let fd = open_proc(pid, b"stat").map_err(|e| match e {
        ReadError::Denied => ReadError::Gone,
        e => e,
    })?;
    // pid (comm) state ppid pgrp ... starttime (field 22): comm is at most
    // 16 bytes, but may contain spaces and parens.
    let mut buf = [0u8; 512];
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    unsafe { libc::close(fd) };
    // A process that exits while we read it gives an empty read or ESRCH.
    let buf = &buf[..usize::try_from(n).map_err(|_| ReadError::Gone)?];
    let parse = || {
        let rest = &buf[buf.iter().rposition(|&b| b == b')')? + 1..];
        let mut fields = rest.split(|&b| b == b' ').filter(|f| !f.is_empty());
        let state = *fields.next()?.first()?;
        let num = |f: Option<&[u8]>| -> Option<i64> { std::str::from_utf8(f?).ok()?.parse().ok() };
        let ppid = i32::try_from(num(fields.next())?).ok()?;
        let pgrp = i32::try_from(num(fields.next())?).ok()?;
        // Fields 6 to 21, then the start time.
        let start = u64::try_from(num(fields.nth(16))?).ok()?;
        Some((state, ppid, pgrp, start))
    };
    parse().ok_or(ReadError::Gone)
}

/// Whether `/proc/<pid>/environ` contains `needle` (`\0VAR=value\0`).
fn environ_contains(pid: i32, needle: &[u8]) -> Result<bool, ReadError> {
    let fd = open_proc(pid, b"environ")?;
    // The first entry has no NUL in front: start with one.
    let mut buf = [0u8; 4096];
    let mut have = 1;
    let mut found = false;
    loop {
        let n = unsafe { libc::read(fd, buf[have..].as_mut_ptr().cast(), buf.len() - have) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            // Not knowing is not "not found".
            let e = match ReadError::from_errno() {
                ReadError::Gone => ReadError::Failed,
                e => e,
            };
            unsafe { libc::close(fd) };
            return Err(e);
        }
        if n == 0 {
            break;
        }
        have += n as usize;
        if buf[..have].windows(needle.len()).any(|w| w == needle) {
            found = true;
            break;
        }
        // Keep a needle's length minus one: a match may span two reads.
        let keep = (needle.len() - 1).min(have);
        buf.copy_within(have - keep..have, 0);
        have = keep;
    }
    unsafe { libc::close(fd) };
    Ok(found)
}

/// Whether process `pid` runs as us (any of its real, effective, saved or
/// filesystem uids is ours): if its environment can't be read, it may still
/// be part of the session. Allocation-free.
fn runs_as_us(pid: i32) -> bool {
    let Ok(fd) = open_proc(pid, b"status") else { return false };
    let mut buf = [0u8; 2048];
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    unsafe { libc::close(fd) };
    let Ok(n) = usize::try_from(n) else { return false };
    let key = b"\nUid:";
    let Some(at) = buf[..n].windows(key.len()).position(|w| w == key) else { return false };
    let line = &buf[at + key.len()..n];
    let line = &line[..line.iter().position(|&b| b == b'\n').unwrap_or(line.len())];
    let uid = unsafe { libc::getuid() };
    line.split(|b| b.is_ascii_whitespace())
        .filter(|f| !f.is_empty())
        .any(|f| std::str::from_utf8(f).ok().and_then(|f| f.parse::<u32>().ok()) == Some(uid))
}

/// A /proc directory entry's name as a pid.
fn parse_pid(name: &[u8]) -> Option<i32> {
    if name.is_empty() || name.len() > 10 {
        return None;
    }
    let mut v: i64 = 0;
    for &b in name {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (b - b'0') as i64;
    }
    i32::try_from(v).ok().filter(|&p| p > 0)
}

/// Debug builds: `WAYTTY_DEBUG_SCAN_FAIL=1` makes every /proc scan fail, to
/// test that teardown still stops the session; `WAYTTY_DEBUG_NO_CGROUP=1`
/// leaves the session out of any cgroup, to test the fallback.
#[cfg(debug_assertions)]
static DEBUG_SCAN_FAIL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(debug_assertions)]
static DEBUG_NO_CGROUP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// /proc, opened once (-1: not open): the scan reuses it, so running out of
/// file descriptors can't stop it from listing processes.
static PROC_DIR: AtomicI32 = AtomicI32::new(-1);

/// Prepare teardown: open /proc and read the debug settings (debug builds
/// only). Call before the child starts: the panic hook can't read the
/// environment.
pub fn init_teardown() {
    if PROC_DIR.load(Ordering::Relaxed) < 0 {
        let fd = unsafe { libc::open(c"/proc".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        PROC_DIR.store(fd, Ordering::Relaxed);
    }
    #[cfg(debug_assertions)]
    {
        if std::env::var_os("WAYTTY_DEBUG_SCAN_FAIL").is_some_and(|v| v == "1") {
            DEBUG_SCAN_FAIL.store(true, Ordering::Relaxed);
            tracing::warn!("WAYTTY_DEBUG_SCAN_FAIL=1: every /proc scan fails");
        }
        if std::env::var_os("WAYTTY_DEBUG_NO_CGROUP").is_some_and(|v| v == "1") {
            DEBUG_NO_CGROUP.store(true, Ordering::Relaxed);
        }
    }
}

/// Mark the session's live processes in `procs`. Returns how many entries
/// were filled in and whether the scan is complete, or `None` if /proc
/// couldn't be read (then nothing is known about the session, not even that
/// it is empty). Members are the child's process group, processes carrying
/// this run's session tag, and every descendant of those and of the caller
/// (orphans reparent to the watchdog, a subreaper, or to waytty, another
/// one, if the watchdog is gone).
///
/// Only processes started at `since` (clock ticks since boot) or later can
/// carry the tag. One of those running as us whose environment can't be
/// read (a non-dumpable one) may be a member: the scan is then incomplete.
///
/// Every /proc entry is looked at. When `procs` is full, direct members
/// (group, tag, waytty's children) found after that go to `overflow`
/// instead, and the scan is incomplete: descendants of the processes left
/// out can't be resolved. An incomplete scan is no proof the session is
/// gone.
///
/// Allocation-free: /proc is read with `getdents64` into a stack buffer,
/// and each process's `stat` and `environ` into stack buffers.
fn scan_session(pgid: i32, tag: Option<&str>, since: u64, procs: &mut [Proc], mut overflow: impl FnMut(i32)) -> Option<(usize, bool)> {
    #[cfg(debug_assertions)]
    if DEBUG_SCAN_FAIL.load(Ordering::Relaxed) {
        return None;
    }
    let me = std::process::id() as i32;
    let mut needle = [0u8; 128];
    let needle_len = match tag {
        Some(t) if SESSION_TAG_VAR.len() + t.len() + 3 <= needle.len() => {
            let mut len = 0;
            for &b in [0u8].iter().chain(SESSION_TAG_VAR.as_bytes()).chain(b"=").chain(t.as_bytes()).chain(&[0u8]) {
                needle[len] = b;
                len += 1;
            }
            len
        }
        _ => 0,
    };
    let needle = &needle[..needle_len];

    // The /proc opened at startup, rewound; else a fresh one.
    let pre = PROC_DIR.load(Ordering::Relaxed);
    let dir = if pre >= 0 && unsafe { libc::lseek(pre, 0, libc::SEEK_SET) } == 0 {
        pre
    } else {
        unsafe { libc::open(c"/proc".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) }
    };
    if dir < 0 {
        return None;
    }
    // struct linux_dirent64: u64 ino, i64 off, u16 reclen, u8 type, name.
    const NAME: usize = 19;
    let mut buf = [0u8; 8192];
    let mut n = 0;
    let mut complete = true;
    let ok = 'read: loop {
        let got = unsafe { libc::syscall(libc::SYS_getdents64, dir, buf.as_mut_ptr(), buf.len()) };
        if got <= 0 {
            break got == 0;
        }
        let got = (got as usize).min(buf.len());
        let mut off = 0;
        while off + NAME < got {
            let reclen = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
            if reclen <= NAME || off + reclen > got {
                break 'read false;
            }
            let name = &buf[off + NAME..off + reclen];
            let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())];
            off += reclen;
            let Some(pid) = parse_pid(name) else { continue };
            if pid == me {
                continue;
            }
            let (state, ppid, pgrp, start) = match read_stat(pid) {
                Ok(s) => s,
                Err(ReadError::Gone | ReadError::Denied) => continue,
                Err(ReadError::Failed) => {
                    break 'read false;
                }
            };
            if state == b'Z' {
                continue;
            }
            let member = if pgrp == pgid || ppid == me {
                true
            } else if needle.is_empty() || start < since {
                false
            } else {
                match environ_contains(pid, needle) {
                    Ok(found) => found,
                    Err(ReadError::Gone) => false,
                    Err(ReadError::Denied) => {
                        // Unknown, not "not a member".
                        if runs_as_us(pid) {
                            complete = false;
                        }
                        false
                    }
                    Err(ReadError::Failed) => {
                        break 'read false;
                    }
                }
            };
            if n < procs.len() {
                procs[n] = Proc { pid, ppid, member };
                n += 1;
            } else {
                // No room: this process's descendants can't be resolved.
                complete = false;
                if member {
                    overflow(pid);
                }
            }
        }
    };
    if dir != pre {
        unsafe { libc::close(dir) };
    }
    if !ok {
        return None;
    }

    // Descendants of members (a bounded number of passes: trees are shallow).
    let procs = &mut procs[..n];
    procs.sort_unstable_by_key(|p| p.pid);
    for _ in 0..64 {
        let mut changed = false;
        for i in 0..procs.len() {
            if !procs[i].member
                && let Ok(j) = procs.binary_search_by_key(&procs[i].ppid, |p| p.pid)
                && procs[j].member
            {
                procs[i].member = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    Some((n, complete))
}

fn reap_all() {
    loop {
        let mut status = 0;
        if unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) } <= 0 {
            break;
        }
    }
}

/// How long the session gets to exit after SIGTERM.
pub const TEARDOWN_GRACE: Duration = Duration::from_secs(3);

/// What one round of signalling found.
struct Left {
    /// Processes found (and signalled).
    found: usize,
    /// Whether `found` covers the whole session: from its cgroup, or a
    /// complete /proc scan. Unknown is never taken for empty.
    known: bool,
}

/// Send `sig` (0: only look) to the session: every process in its cgroup
/// (SIGKILL through `cgroup.kill`), the members a /proc scan finds (if
/// `procs` is given) and the child's process group. `spare` (0: none), the
/// watchdog, is neither counted nor signalled on its own (only through the
/// process group or `cgroup.kill`, and never with SIGKILL: then neither is
/// used), and while it is there an empty list counts as empty even if a
/// cgroup below has processes: those go with the watchdog's `cgroup.kill`
/// (see `stop_session`).
fn signal_session(pgid: i32, sig: i32, procs: Option<&mut [Proc]>, spare: i32) -> Left {
    reap_all();
    let mut left = Left { found: 0, known: false };
    // SIGKILL for all: through `cgroup.kill`; sparing the watchdog: one by one.
    let kill_all = sig == libc::SIGKILL && spare == 0;
    if let (Some(list), Some(events)) = (cg_fd(&CG_PROCS), cg_fd(&CG_EVENTS)) {
        let listed = cg_signal(list, if kill_all { 0 } else { sig }, spare);
        if kill_all
            && let Some(kill) = cg_fd(&CG_KILL)
        {
            unsafe { libc::write(kill, b"1".as_ptr().cast(), 1) };
        }
        if let (Some((n, spared)), Some(populated)) = (listed, cg_populated(events)) {
            // Processes in a cgroup below it aren't listed, but count.
            left.found += if spared { n } else { n.max(populated as usize) };
            left.known = true;
        }
    }
    if let Some(procs) = procs {
        let tag = SESSION_TAG.get().map(String::as_str);
        let since = SESSION_START.load(Ordering::Relaxed);
        let mut extra = 0;
        let scanned = scan_session(pgid, tag, since, procs, |pid| {
            if pid != spare {
                if sig != 0 {
                    unsafe { libc::kill(pid, sig) };
                }
                extra += 1;
            }
        });
        if let Some((n, complete)) = scanned {
            for p in procs[..n].iter().filter(|p| p.member && p.pid != spare) {
                if sig != 0 {
                    unsafe { libc::kill(p.pid, sig) };
                }
                left.found += 1;
            }
            left.found += extra;
            left.known |= complete;
        }
    }
    // The watchdog is in its process group (the scan found the rest).
    let group_sig = if sig == libc::SIGKILL && spare != 0 { 0 } else { sig };
    if unsafe { libc::kill(-pgid, group_sig) } == 0 && !left.known {
        left.found = left.found.max(1);
    }
    left
}

/// Close waytty's end of the link to the watchdog (see `LINK`): the
/// watchdog then stops whatever is left of the session, itself included,
/// unmounting its FUSE filesystems first unless its last unmount left
/// nothing. Returns whether it was open. Allocation-free.
fn close_link() -> bool {
    let fd = LINK.swap(-1, Ordering::Relaxed);
    if fd < 0 {
        return false;
    }
    unsafe { libc::close(fd) };
    true
}

/// Ask the watchdog to unmount the session's FUSE filesystems (see
/// `LINK_UNMOUNT`) and wait for its answer, at most `UNMOUNT_REPLY_LIMIT`.
/// `None`: no answer (the watchdog is gone, or out of time). Call once
/// everything but the watchdog is stopped. Allocation-free.
fn request_unmount() -> Option<Unmounted> {
    let fd = LINK.load(Ordering::Relaxed);
    if fd < 0 {
        return None;
    }
    let msg = [LINK_UNMOUNT];
    if unsafe { libc::send(fd, msg.as_ptr().cast(), msg.len(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) } != 1 {
        return None;
    }
    let deadline = Instant::now() + UNMOUNT_REPLY_LIMIT;
    loop {
        let mut buf = [0u8; 16];
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) };
        if n >= 2 && buf[0] == LINK_UNMOUNT_RESULT {
            return Some(Unmounted::from_byte(buf[1]));
        }
        if n > 0 {
            // The command's exit report, read too late: not ours.
            continue;
        }
        if n == 0 || !matches!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EAGAIN | libc::EINTR)) {
            return None;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        unsafe { libc::poll(&mut pfd, 1, left.as_millis().clamp(1, i32::MAX as u128) as i32) };
    }
}

/// Stop the child's whole session: SIGTERM, then whatever is left after
/// `grace` is killed, then wait up to two more seconds. Returns how many
/// processes were still there after `grace`.
///
/// The child, `pgid`, is the watchdog (see `watchdog`). It stays until the
/// end: waytty closes its link to it only once the rest of the session has
/// exited or `grace` is over (and, with `unmount`, waytty has unmounted),
/// and the watchdog then kills whatever is left (and itself). So if waytty
/// dies at any point of its teardown, the watchdog still stops the session
/// (and unmounts). Should the watchdog be gone too, or
/// not manage, waytty sends SIGKILL itself.
///
/// With a cgroup (see `contain`), the cgroup is the session: every process
/// in it gets the signals, SIGKILL through `cgroup.kill`, and it being empty
/// ends the wait, all through files opened at startup. The process group
/// and a /proc scan (see `scan_session`) are always signalled too; without
/// a cgroup they are all there is. A scan that fails (no file descriptors
/// left, say) or is incomplete means the session is unknown, not empty.
/// The child itself is always in its process group: it is a session leader
/// (`setsid`), which can't change its process group.
///
/// The watchdog unmounts, with helpers inside the session (see `watchdog`).
/// With `unmount` (a normal exit), once everything but the watchdog is gone
/// (past `grace`, killed, but the watchdog), waytty asks it to and waits
/// (bounded) for its answer (see `LINK_UNMOUNT`); killed meanwhile, the
/// watchdog goes on all the same. Without (the panic hook), it only closes
/// the link: the watchdog unmounts at its end of file, and gets the time for
/// it. So does it whenever its answer wasn't that nothing is left.
///
/// If the watchdog is gone (killed), gives no answer in time (stopped,
/// say), or is still there once its time is up, nobody else will stop the
/// session: waytty kills the whole session, the watchdog included, at once.
/// An answer that nothing is left is noted for `unmount_unless_confirmed`,
/// which the caller runs next: without one (whether the watchdog failed,
/// died during its last unmount, or was never asked), waytty unmounts what
/// is left itself.
///
/// Also runs from the panic hook (without `unmount`): no allocation, no
/// logging, bounded time. If another teardown holds the scan buffer (a
/// panic during teardown), only the cgroup and the process group are
/// signalled.
pub fn terminate_session(pgid: i32, grace: Duration, unmount: bool) -> usize {
    if pgid <= 0 {
        close_link();
        return 0;
    }
    let killed = match SCAN.try_lock() {
        Ok(mut g) => stop_session(pgid, grace, Some(&mut g[..]), unmount),
        Err(std::sync::TryLockError::Poisoned(p)) => stop_session(pgid, grace, Some(&mut p.into_inner()[..]), unmount),
        Err(std::sync::TryLockError::WouldBlock) => stop_session(pgid, grace.min(Duration::from_millis(500)), None, unmount),
    };
    // A cgroup waytty made itself goes once empty (rmdir fails otherwise).
    if let Some(dir) = CG_OWN_DIR.get() {
        unsafe { libc::rmdir(dir.as_ptr()) };
    }
    killed
}

fn stop_session(pgid: i32, grace: Duration, mut procs: Option<&mut [Proc]>, unmount: bool) -> usize {
    fn done(l: &Left) -> bool {
        l.known && l.found == 0
    }
    /// Look until `done` or `time` is over; returns the last look.
    fn wait(round: &mut impl FnMut(i32, i32) -> Left, spare: i32, time: Duration, step: Duration) -> Left {
        let deadline = Instant::now() + time;
        loop {
            let l = round(0, spare);
            if done(&l) || Instant::now() >= deadline {
                break l;
            }
            std::thread::sleep(step);
        }
    }
    let mut round = |sig: i32, spare: i32| signal_session(pgid, sig, procs.as_deref_mut(), spare);
    // Everything but the watchdog.
    let mut killed = 0;
    if !done(&round(libc::SIGTERM, pgid)) {
        std::thread::sleep(Duration::from_millis(50));
        let left = wait(&mut round, pgid, grace, Duration::from_millis(50));
        if !done(&left) {
            killed = left.found.max(1);
            if unmount {
                // Killed before the unmount, the watchdog spared.
                round(libc::SIGKILL, pgid);
                wait(&mut round, pgid, Duration::from_secs(1), Duration::from_millis(20));
            }
        }
    }
    // Gone already (killed): it will neither unmount nor kill the rest.
    let mut failed = !watchdog_alive(pgid);
    // Only an answer that nothing is left counts: a failed unmount or
    // unknown mounts get the watchdog's second try below; no answer means
    // it is gone or stuck.
    let mut unmounted = false;
    if unmount && !failed {
        match request_unmount() {
            Some(Unmounted::All) => {
                unmounted = true;
                UNMOUNT_CONFIRMED.store(true, Ordering::Relaxed);
            }
            Some(r) => {
                let why = if r == Unmounted::Remain { "some FUSE filesystems are still mounted" } else { "the mount points are unknown" };
                tracing::warn!("unmounting the session's FUSE filesystems: {why}; the watchdog tries again before its final kill");
            }
            None => failed = true,
        }
    }
    let open = close_link();
    if failed {
        if unmount {
            tracing::warn!("waytty's watchdog is gone or not answering; killing the whole session, the watchdog included");
        }
        // Stopped or not, the watchdog goes too: SIGKILL, also through
        // `cgroup.kill`.
        round(libc::SIGKILL, 0);
        wait(&mut round, 0, Duration::from_secs(2), Duration::from_millis(20));
        return killed;
    }
    // The watchdog kills whatever is left, then itself; it unmounts first
    // (bounded) unless its unmount left nothing.
    let time = if open && !unmounted { Duration::from_secs(3) + UNMOUNT_LIMIT } else { Duration::from_secs(2) };
    if done(&wait(&mut round, 0, time, Duration::from_millis(20))) {
        return killed;
    }
    // Still there past its time: stuck, its unmount perhaps unfinished.
    if unmount && !unmounted && watchdog_alive(pgid) {
        tracing::warn!("waytty's watchdog didn't finish in time; killing the whole session, the watchdog included");
    }
    round(libc::SIGKILL, 0);
    wait(&mut round, 0, Duration::from_secs(2), Duration::from_millis(20));
    killed
}

/// A pidfd for the watchdog (see `contain`), -1: none.
static WATCHDOG_PIDFD: AtomicI32 = AtomicI32::new(-1);

/// Whether the watchdog, `pid`, is still there (a stopped one is).
/// Allocation-free.
fn watchdog_alive(pid: i32) -> bool {
    let fd = WATCHDOG_PIDFD.load(Ordering::Relaxed);
    if fd >= 0 {
        // Readable once it has exited, reaped or not.
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut pfd, 1, 0) } >= 0 {
            return pfd.revents & libc::POLLIN == 0;
        }
    }
    // Our child: once reaped, gone.
    reap_all();
    (unsafe { libc::kill(pid, 0) }) == 0
}

#[cfg(test)]
mod user_dirs_tests {
    use super::*;

    #[test]
    fn reads_and_writes_user_dirs() {
        let home = Path::new("/home/u");
        let real = "# comment\nXDG_DOCUMENTS_DIR=\"$HOME/Docs\"\nXDG_MUSIC_DIR=\"/srv/mu\\\"sic\"\nXDG_VIDEOS_DIR=\"$HOMEX/v\"\n";
        assert_eq!(user_dir_from(real, "DOCUMENTS", home), Some(PathBuf::from("/home/u/Docs")));
        assert_eq!(user_dir_from(real, "MUSIC", home), Some(PathBuf::from("/srv/mu\"sic")));
        assert_eq!(user_dir_from(real, "VIDEOS", home), None);
        assert_eq!(user_dir_from(real, "DOWNLOAD", home), None);
        assert_eq!(user_dir_value(Path::new("/home/u/Docs"), home), "\"$HOME/Docs\"");
        assert_eq!(user_dir_value(Path::new("/srv/mu\"sic"), home), "\"/srv/mu\\\"sic\"");
    }

    #[test]
    fn isolated_user_dirs_are_private_except_the_files() {
        let tmp = std::env::temp_dir().join(format!("waytty-user-dirs-test-{}", std::process::id()));
        let root = tmp.join("isolate");
        std::fs::create_dir_all(root.join("config")).unwrap();
        let home = tmp.join("home");
        let env = isolated_user_dirs(&root, Some(&home), Some("XDG_DOWNLOAD_DIR=\"$HOME/dl\"\n")).unwrap();
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| PathBuf::from(v)).unwrap();
        assert_eq!(get("XDG_DESKTOP_DIR"), root.join("user-dirs/desktop"));
        assert!(root.join("user-dirs/templates").is_dir());
        assert_eq!(get("XDG_DOWNLOAD_DIR"), home.join("dl"));
        assert_eq!(get("XDG_PICTURES_DIR"), home.join("Pictures"));
        let file = std::fs::read_to_string(root.join("config/user-dirs.dirs")).unwrap();
        assert!(file.contains("XDG_DOWNLOAD_DIR=\"$HOME/dl\"\n"), "{file}");
        assert_eq!(user_dir_from(&file, "DESKTOP", &home), Some(root.join("user-dirs/desktop")));
        assert!(std::fs::read_to_string(root.join("config/user-dirs.conf")).unwrap().contains("enabled=False"));
        std::fs::remove_dir_all(tmp).unwrap();
    }
}

#[cfg(test)]
mod kde_wrapper_tests {
    use super::kde_kwin_wrapper;

    #[test]
    fn wrapper_quotes_the_path_and_adds_no_lockscreen() {
        let s = kde_kwin_wrapper(std::path::Path::new("/opt/it's/kwin_wayland_wrapper"));
        assert!(s.starts_with("#!/bin/sh\n"));
        assert!(s.contains("exec '/opt/it'\\''s/kwin_wayland_wrapper' \"$@\" --no-lockscreen\n"));
    }
}

#[cfg(test)]
mod scan_tests {
    use super::*;

    #[test]
    fn parses_pids() {
        assert_eq!(parse_pid(b"1234"), Some(1234));
        assert_eq!(parse_pid(b"self"), None);
        assert_eq!(parse_pid(b""), None);
        assert_eq!(parse_pid(b"0"), None);
        assert_eq!(parse_pid(b"99999999999"), None);
    }

    #[test]
    fn finds_the_group_and_its_descendants() {
        use std::os::unix::process::CommandExt;
        // sh in its own session (pgid = its pid); its child leaves the group.
        let mut child = std::process::Command::new("sh");
        child.args(["-c", "setsid sleep 30 & echo $!; wait"]).stdout(std::process::Stdio::piped());
        unsafe {
            child.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = child.spawn().unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(child.stdout.as_mut().unwrap()), &mut line).unwrap();
        let grandchild: i32 = line.trim().parse().unwrap();
        let pgid = child.id() as i32;
        let mut procs = vec![Proc { pid: 0, ppid: 0, member: false }; MAX_PROCS];
        let (n, complete) = scan_session(pgid, None, 0, &mut procs, |_| {}).expect("scan");
        assert!(complete);
        let member = |pid: i32| procs[..n].iter().any(|p| p.pid == pid && p.member);
        let (sh_found, sleep_found) = (member(pgid), member(grandchild));
        unsafe { libc::kill(grandchild, libc::SIGKILL) };
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        let _ = child.wait();
        assert!(sh_found, "the process group leader");
        assert!(sleep_found, "a descendant in another session");
        assert!(!member(std::process::id() as i32), "not waytty itself");
    }
}

#[cfg(test)]
mod teardown_tests {
    use super::*;

    #[test]
    fn incomplete_scan_still_reports_direct_members() {
        // sleep in its own session: a direct member (its process group).
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sleep");
        child.arg("30");
        unsafe {
            child.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = child.spawn().unwrap();
        let pgid = child.id() as i32;
        // No room at all: everything overflows.
        let mut overflowed = Vec::new();
        let r = scan_session(pgid, None, 0, &mut [], |pid| overflowed.push(pid));
        unsafe { libc::kill(pgid, libc::SIGKILL) };
        let _ = child.wait();
        assert_eq!(r, Some((0, false)), "incomplete, not empty");
        assert!(overflowed.contains(&pgid), "the member is still found");
    }

    #[test]
    fn reads_cgroup_files() {
        let tmp = std::env::temp_dir().join(format!("waytty-cg-test-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("procs"), "4000000\n4000001\n").unwrap();
        std::fs::write(tmp.join("events"), "populated 1\nfrozen 0\n").unwrap();
        let procs = File::open(tmp.join("procs")).unwrap();
        let events = File::open(tmp.join("events")).unwrap();
        // Twice: the fd is rewound.
        assert_eq!(cg_signal(procs.as_raw_fd(), 0, 0), Some((2, false)));
        assert_eq!(cg_signal(procs.as_raw_fd(), 0, 0), Some((2, false)));
        // The watchdog isn't counted.
        assert_eq!(cg_signal(procs.as_raw_fd(), 0, 4000001), Some((1, true)));
        assert_eq!(cg_populated(events.as_raw_fd()), Some(true));
        std::fs::write(tmp.join("events"), "populated 0\nfrozen 0\n").unwrap();
        assert_eq!(cg_populated(events.as_raw_fd()), Some(false));
        std::fs::remove_dir_all(tmp).unwrap();
    }
}

#[cfg(test)]
mod runtime_dir_tests {
    use super::*;

    #[test]
    fn checks_session_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("waytty-check-test-{}", std::process::id()));
        let rt = tmp.join("rt");
        std::fs::create_dir_all(&rt).unwrap();
        std::fs::set_permissions(&rt, std::fs::Permissions::from_mode(0o700)).unwrap();
        let ok = rt.join("waytty-session-42");
        DirBuilder::new().mode(0o700).create(&ok).unwrap();
        let d = check_session_dir(&ok, Some(&rt), Some(42)).expect("a good one");
        assert_eq!(d.path, std::fs::canonicalize(&ok).unwrap());
        // Through a symlinked runtime dir: canonical.
        std::os::unix::fs::symlink(&rt, tmp.join("link")).unwrap();
        let d = check_session_dir(&tmp.join("link/waytty-session-42"), Some(&tmp.join("link")), None).unwrap();
        assert_eq!(d.path, std::fs::canonicalize(&ok).unwrap());
        assert!(check_session_dir(&ok, Some(&rt), Some(43)).is_err(), "another waytty's");
        assert!(check_session_dir(&ok, Some(&tmp), None).is_err(), "not in the runtime dir");
        assert!(check_session_dir(&ok, None, None).is_err(), "no runtime dir");
        std::fs::set_permissions(&ok, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(check_session_dir(&ok, Some(&rt), None).is_err(), "mode 0755");
        let bad = rt.join("waytty-session-4x");
        DirBuilder::new().mode(0o700).create(&bad).unwrap();
        assert!(check_session_dir(&bad, Some(&rt), None).is_err(), "bad name");
        std::os::unix::fs::symlink(&ok, rt.join("waytty-session-44")).unwrap();
        assert!(check_session_dir(&rt.join("waytty-session-44"), Some(&rt), None).is_err(), "a symlink");
        std::fs::set_permissions(&rt, std::fs::Permissions::from_mode(0o777)).unwrap();
        std::fs::set_permissions(&ok, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(check_session_dir(&ok, Some(&rt), None).is_err(), "anyone can write to the runtime dir");
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn checks_watchdog_names() {
        assert!(session_cgroup_name("waytty-12-1c1c9dd9.scope", 12));
        assert!(session_cgroup_name("waytty-session-12", 12));
        assert!(!session_cgroup_name("waytty-13-1c1c9dd9.scope", 12));
        assert!(!session_cgroup_name("waytty-12-.scope", 12));
        assert!(!session_cgroup_name("waytty-12-xyz.scope", 12));
        assert!(!session_cgroup_name("waytty-other.scope", 12));
        assert!(tag_of("12-1764344000123456789", 12));
        assert!(!tag_of("13-1764344000123456789", 12));
        assert!(!tag_of("12-", 12));
    }

    fn reg(path: &Path) -> RuntimeDir {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path).unwrap();
        RuntimeDir { path: path.to_path_buf(), dev: m.dev(), ino: m.ino() }
    }

    #[test]
    fn replaced_session_dir_keeps_its_parent() {
        let tmp = std::env::temp_dir().join(format!("waytty-rt-test-a-{}", std::process::id()));
        let parent = tmp.join("waytty-runtime");
        let child = parent.join("waytty-session-1");
        std::fs::create_dir_all(&child).unwrap();
        let dirs = [reg(&parent), reg(&child)];
        let sock = parent.join("wayland-1");
        std::fs::write(&sock, "").unwrap();
        // Someone else's dir takes the session dir's place.
        std::fs::rename(&child, parent.join("moved")).unwrap();
        std::fs::create_dir(&child).unwrap();
        std::fs::write(child.join("marker"), "x").unwrap();
        remove_dirs(&dirs, std::slice::from_ref(&sock));
        assert!(child.join("marker").exists(), "the replacement is untouched");
        assert!(parent.join("moved").exists(), "the parent is left alone");
        assert!(sock.exists(), "the parent is left alone entirely");
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn parent_loses_only_known_entries() {
        let tmp = std::env::temp_dir().join(format!("waytty-rt-test-b-{}", std::process::id()));
        let parent = tmp.join("waytty-runtime");
        let child = parent.join("waytty-session-1");
        std::fs::create_dir_all(child.join("dconf")).unwrap();
        std::fs::write(child.join("dconf/user"), "x").unwrap();
        let outside = tmp.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, child.join("link")).unwrap();
        let sock = parent.join("wayland-1");
        std::fs::write(&sock, "").unwrap();
        let dirs = [reg(&parent), reg(&child)];
        remove_dirs(&dirs, std::slice::from_ref(&sock));
        assert!(!parent.exists(), "removed: only waytty's entries were in it");
        assert!(outside.join("keep").exists(), "symlinks aren't followed");

        // Something else in the parent: it stays, with that entry.
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(parent.join("other"), "x").unwrap();
        let dirs = [reg(&parent), reg(&child)];
        remove_dirs(&dirs, &[]);
        assert!(!child.exists());
        assert!(parent.join("other").exists(), "not removed recursively");
        std::fs::remove_dir_all(tmp).unwrap();
    }
}

#[cfg(test)]
mod sweep_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A private runtime dir for a test. In /tmp, short: the sockets in the
    /// dirs nested in it must fit `sockaddr_un` (a long `TMPDIR` wouldn't).
    fn runtime(tag: &str) -> PathBuf {
        let rt = Path::new("/tmp").join(format!("wts-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&rt);
        DirBuilder::new().mode(0o700).create(&rt).unwrap();
        rt
    }

    /// Fake waytty pid `n` for a dir's name: above any `pid_max` (at most
    /// 2^22), so no process has it (`pid_gone`), and distinct for each `n`,
    /// so no two dirs collide, whatever pids the test's neighbours get.
    fn fake_pid(n: u32) -> u32 {
        1_000_000_000 + n
    }

    /// A session dir with some content, a lock file if `lock`.
    fn session_dir(rt: &Path, pid: u32, lock: bool) -> PathBuf {
        let d = rt.join(format!("waytty-session-{pid}"));
        DirBuilder::new().mode(0o700).create(&d).unwrap();
        std::fs::create_dir_all(d.join("pipewire/deep")).unwrap();
        std::fs::write(d.join("pipewire/deep/file"), "x").unwrap();
        std::os::unix::net::UnixListener::bind(d.join("bus")).unwrap();
        if lock {
            std::fs::write(d.join(".waytty.lock"), "").unwrap();
        }
        d
    }

    /// Hold `d`'s lock, as a live waytty does (another open file).
    fn hold(d: &Path) -> File {
        let f = File::open(d.join(".waytty.lock")).unwrap();
        assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        f
    }

    /// Sweep until all of `dirs` are gone (true), for at most 5 s. Once a
    /// lock is dropped (by the test, or by an earlier sweep that took it and
    /// left the dir), a process another test forks just then still shares
    /// that open file, and with it the lock, until its exec closes it: for
    /// a moment the lock stays held.
    fn swept_once_free(dirs: &[&Path], mut sweep: impl FnMut()) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            sweep();
            if dirs.iter().all(|d| !d.exists()) {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn mounts() -> Option<Vec<Mount>> {
        Some(vec![Mount { id: 0, fstype: "ext4".into(), point: "/".into(), owner: None }])
    }

    /// Reads `m` as the mount points, every time.
    fn fixed(m: Option<Vec<Mount>>) -> impl FnMut() -> Option<Vec<Mount>> {
        move || m.clone()
    }

    #[test]
    fn live_dirs_stay_stale_ones_go() {
        let rt = runtime("live");
        let me = std::process::id();
        // Two live sessions (no process has the pids in their names: only
        // the lock counts), timestamps far in the future and the past (no
        // clock is consulted).
        let live = session_dir(&rt, fake_pid(1), true);
        let _held = hold(&live);
        let other = session_dir(&rt, fake_pid(9), true);
        let _held2 = hold(&other);
        for (d, t) in [(&live, 4_102_444_800i64), (&other, 1)] {
            let c = std::ffi::CString::new(d.as_os_str().as_encoded_bytes()).unwrap();
            let ts = [libc::timespec { tv_sec: t, tv_nsec: 0 }; 2];
            assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) }, 0);
        }
        // Stale: its lock is free (its waytty and watchdog are gone).
        let stale = session_dir(&rt, fake_pid(10), true);
        // Outside, behind a symlink in a stale dir.
        let outside = rt.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, stale.join("link")).unwrap();
        // A candidate that is a symlink to a dir: never followed.
        let target = rt.join("target");
        DirBuilder::new().mode(0o700).create(&target).unwrap();
        std::fs::write(target.join("keep"), "x").unwrap();
        std::os::unix::fs::symlink(&target, rt.join(format!("waytty-session-{}", fake_pid(2)))).unwrap();
        // Not ours to sweep: mode 0755.
        let open = session_dir(&rt, fake_pid(11), true);
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();

        sweep_in(&rt, None, DirKind::Session, me, &mut fixed(mounts()));
        assert!(live.join("pipewire/deep/file").exists() && live.join("bus").exists(), "live one intact");
        assert!(other.join("pipewire/deep/file").exists(), "other live one intact");
        assert!(!stale.exists(), "stale one gone");
        assert!(outside.join("keep").exists(), "symlinks not followed");
        assert!(target.join("keep").exists(), "symlinked candidate not followed");
        assert!(open.join("bus").exists(), "0755 one left alone");

        // Its waytty killed: its lock is free now; the next sweep takes it.
        drop(_held);
        let swept = swept_once_free(&[&live], || {
            sweep_in(&rt, None, DirKind::Session, me, &mut fixed(mounts()));
        });
        assert!(swept, "swept once its lock was free");
        assert!(other.exists());
        std::fs::remove_dir_all(rt).unwrap();
    }

    #[test]
    fn old_dirs_go_by_pid() {
        let rt = runtime("old");
        let me = std::process::id();
        // No lock file (an older waytty): pid 1 is alive, the other is not.
        let alive = session_dir(&rt, 1, false);
        let dead = session_dir(&rt, fake_pid(3), false);
        sweep_in(&rt, None, DirKind::Session, me, &mut fixed(mounts()));
        assert!(alive.join("bus").exists());
        assert!(!dead.exists());
        std::fs::remove_dir_all(rt).unwrap();
    }

    #[test]
    fn own_pid_leftover_goes() {
        let rt = runtime("own");
        // Our (injected) pid: alive, but its dir can only be a leftover.
        let me = std::process::id();
        let old = session_dir(&rt, me, false);
        sweep_in(&rt, Some(&format!("waytty-session-{me}")), DirKind::Session, me, &mut fixed(mounts()));
        assert!(!old.exists());
        let locked = session_dir(&rt, me, true);
        sweep_in(&rt, None, DirKind::Session, me, &mut fixed(mounts()));
        assert!(!locked.exists());
        // Our own live one, locked as `child_runtime_dir` does: stays.
        let d = rt.join(format!("waytty-session-{me}"));
        DirBuilder::new().mode(0o700).create(&d).unwrap();
        let lock = lock_dir(&d).unwrap();
        assert!(d.join(".waytty.lock").exists() && !d.join(".waytty.lock.new").exists());
        sweep_in(&rt, None, DirKind::Session, fake_pid(0), &mut fixed(mounts()));
        assert!(d.join(".waytty.lock").exists(), "held by us");
        drop(lock);
        std::fs::remove_dir_all(rt).unwrap();
    }

    /// A private runtime dir (`ensure_runtime_dir`) in `root`, with some
    /// content and a lock file if `lock`.
    fn private_runtime(root: &Path, suffix: &str, lock: bool) -> PathBuf {
        let d = root.join(format!("waytty-runtime-{}-{suffix}", unsafe { libc::getuid() }));
        DirBuilder::new().mode(0o700).create(&d).unwrap();
        std::fs::create_dir_all(d.join("dbus-1/deep")).unwrap();
        std::fs::write(d.join("dbus-1/deep/file"), "x").unwrap();
        std::os::unix::net::UnixListener::bind(d.join("wayland-1")).unwrap();
        if lock {
            std::fs::write(d.join(".waytty.lock"), "").unwrap();
        }
        d
    }

    #[test]
    fn private_runtime_dirs_go_only_when_unlocked() {
        let root = runtime("private");
        let me = std::process::id();
        let stale = private_runtime(&root, "aaaaaa", true);
        // With a stale session dir in it, its lock free too.
        let inner = session_dir(&stale, fake_pid(4), true);
        let live = private_runtime(&root, "bbbbbb", false);
        let held = lock_dir(&live).unwrap();
        // No lock file (an older waytty's, or one still being made).
        let unlocked = private_runtime(&root, "cccccc", false);
        // Stale itself, but a live session in it (a waytty run inside).
        let nested = private_runtime(&root, "dddddd", true);
        let nested_session = session_dir(&nested, fake_pid(12), true);
        let _nested_held = hold(&nested_session);
        // Not ours to sweep: mode 0755, another uid's name, a bad name.
        let open = private_runtime(&root, "eeeeee", true);
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        let other = root.join(format!("waytty-runtime-{}-ffffff", unsafe { libc::getuid() } + 1));
        DirBuilder::new().mode(0o700).create(&other).unwrap();
        std::fs::write(other.join(".waytty.lock"), "").unwrap();
        let long = private_runtime(&root, "ggggggg", true);
        // A symlink with a matching name: never followed.
        let target = root.join("target");
        DirBuilder::new().mode(0o700).create(&target).unwrap();
        std::fs::write(target.join(".waytty.lock"), "").unwrap();
        std::os::unix::fs::symlink(&target, root.join(format!("waytty-runtime-{}-hhhhhh", unsafe { libc::getuid() }))).unwrap();

        // Session dirs are not what this kind sweeps, and the reverse.
        sweep_in(&root, None, DirKind::Session, me, &mut fixed(mounts()));
        assert!(stale.exists(), "not a session dir");
        sweep_in(&root, None, DirKind::Runtime, me, &mut fixed(None));
        assert!(stale.join("dbus-1/deep/file").exists(), "mount points unknown: nothing deleted");
        std::fs::create_dir(stale.join("doc")).unwrap();
        let canon = std::fs::canonicalize(&stale).unwrap();
        sweep_in(&root, None, DirKind::Runtime, me, &mut fixed(Some(vec![Mount { id: 0, fstype: "tmpfs".into(), point: canon.join("doc"), owner: None }])));
        assert!(
            stale.join("doc").exists() && stale.join("dbus-1/deep/file").exists() && stale.join(".waytty.lock").exists(),
            "a mount in it (not FUSE: not unmounted): the dir stays whole"
        );
        std::fs::remove_dir(stale.join("doc")).unwrap();

        // Its lock was taken (and dropped) by the sweep before.
        let swept = swept_once_free(&[&stale, &inner], || {
            sweep_in(&root, None, DirKind::Runtime, me, &mut fixed(mounts()));
        });
        assert!(swept, "stale one gone, with its session dir");
        assert!(live.join("dbus-1/deep/file").exists(), "live one intact");
        assert!(unlocked.join("dbus-1/deep/file").exists(), "no lock file: left alone");
        assert!(nested_session.join("bus").exists() && nested.join("wayland-1").exists(), "live session in it: left alone");
        assert!(open.join("wayland-1").exists() && other.exists() && long.exists(), "not ours: left alone");
        assert!(target.join(".waytty.lock").exists(), "symlink not followed");

        // Its waytty killed: the next sweep takes it.
        drop(held);
        let swept = swept_once_free(&[&live], || {
            sweep_in(&root, None, DirKind::Runtime, me, &mut fixed(mounts()));
        });
        assert!(swept, "swept once its lock was free");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unknown_mounts_delete_nothing() {
        let rt = runtime("nomounts");
        let stale = session_dir(&rt, fake_pid(5), true);
        assert_eq!(sweep_in(&rt, None, DirKind::Session, std::process::id(), &mut fixed(None)), Sweep::Stopped);
        assert!(stale.join("pipewire/deep/file").exists());
        // Something still mounted in it (another uid's FUSE filesystem: not
        // ours to unmount): the dir stays whole.
        let canon = std::fs::canonicalize(&stale).unwrap();
        let other = Some(vec![Mount { id: 0, fstype: "fuse.x".into(), point: canon.join("pipewire"), owner: Some(unsafe { libc::getuid() } + 1) }]);
        sweep_in(&rt, None, DirKind::Session, std::process::id(), &mut fixed(other));
        assert!(stale.join("pipewire/deep/file").exists() && stale.join("bus").exists(), "nothing deleted");
        assert!(stale.join(".waytty.lock").exists(), "still recognisable as stale");
        std::fs::remove_dir_all(rt).unwrap();
        // Unknown after unmounting: nothing deleted either. A fresh dir: the
        // lock the sweep above took and dropped may stay held for a moment
        // (see `swept_once_free`).
        let rt = runtime("nomounts2");
        let stale = session_dir(&rt, fake_pid(21), true);
        let canon = std::fs::canonicalize(&stale).unwrap();
        let fuse = vec![Mount { id: 0, fstype: "fuse.portal".into(), point: canon.join("pipewire"), owner: None }];
        let mut reads = 0;
        sweep_in(&rt, None, DirKind::Session, std::process::id(), &mut || {
            reads += 1;
            (reads == 1).then(|| fuse.clone())
        });
        assert_eq!(reads, 2, "read again after unmounting");
        assert!(stale.join("bus").exists(), "nothing deleted");
        std::fs::remove_dir_all(rt).unwrap();
    }

    #[test]
    fn stale_fuse_mounts_are_unmounted_then_the_dir_goes() {
        let rt = runtime("unmount");
        let me = std::process::id();
        let uid = unsafe { libc::getuid() };
        let live = session_dir(&rt, fake_pid(13), true);
        let _held = hold(&live);
        let stale = session_dir(&rt, fake_pid(6), true);
        std::fs::create_dir(stale.join("doc")).unwrap();
        let (live_c, stale_c) = (std::fs::canonicalize(&live).unwrap(), std::fs::canonicalize(&stale).unwrap());
        let portal = |at: &Path| Mount { id: 0, fstype: "fuse.portal".into(), point: at.join("doc"), owner: Some(uid) };
        // Mounted in both: the live one's is never considered; the stale
        // one's (no real mount here: the helpers fail) is gone when looked
        // at again, so the dir goes.
        let first = vec![portal(&live_c), portal(&stale_c)];
        let mut reads = 0;
        sweep_in(&rt, None, DirKind::Session, me, &mut || {
            reads += 1;
            Some(if reads == 1 { first.clone() } else { vec![portal(&live_c)] })
        });
        assert_eq!(reads, 2, "read again after unmounting, once");
        assert!(!stale.exists(), "unmounted, then removed");
        assert!(live.join("bus").exists(), "live one intact");
        std::fs::remove_dir_all(rt).unwrap();
    }

    #[test]
    fn unreadable_mounts_after_unmounting_stop_the_sweep() {
        let rt = runtime("stop");
        let uid = unsafe { libc::getuid() };
        let (a, b) = (session_dir(&rt, fake_pid(7), true), session_dir(&rt, fake_pid(8), true));
        let portal = |at: &Path| Mount { id: 0, fstype: "fuse.portal".into(), point: std::fs::canonicalize(at).unwrap().join("doc"), owner: Some(uid) };
        let first = vec![portal(&a), portal(&b)];
        let mut reads = 0;
        let how = sweep_in(&rt, None, DirKind::Session, std::process::id(), &mut || {
            reads += 1;
            (reads == 1).then(|| first.clone())
        });
        assert_eq!(how, Sweep::Stopped);
        assert_eq!(reads, 2, "no further dir tried");
        assert!(a.join("bus").exists() && b.join("bus").exists(), "nothing deleted in either");
        std::fs::remove_dir_all(rt).unwrap();
    }

    /// Mount points that can't be read again while sweeping session dirs
    /// stop the private runtime dirs' sweep too; unknown from the start,
    /// they stop it as well.
    #[test]
    fn a_stopped_sweep_stops_both_scans() {
        let (rt, tmp) = (runtime("both-rt"), runtime("both-tmp"));
        let uid = unsafe { libc::getuid() };
        let session = session_dir(&rt, fake_pid(20), true);
        let private = private_runtime(&tmp, "zzzzzz", true);
        let fuse = vec![Mount { id: 0, fstype: "fuse.portal".into(), point: std::fs::canonicalize(&session).unwrap().join("doc"), owner: Some(uid) }];
        let mut reads = 0;
        sweep_dirs(Some(&rt), &tmp, std::process::id(), &mut || {
            reads += 1;
            (reads == 1).then(|| fuse.clone())
        });
        assert_eq!(reads, 2, "the temp dir's scan never read the mount points");
        assert!(session.join("bus").exists() && private.join("wayland-1").exists(), "nothing deleted in either");
        let mut reads = 0;
        sweep_dirs(Some(&rt), &tmp, std::process::id(), &mut || {
            reads += 1;
            None
        });
        assert_eq!(reads, 1, "unknown from the start: the temp dir isn't scanned");
        assert!(private.join("wayland-1").exists());
        // Known: both go (the session dir's lock was taken by the first).
        let swept = swept_once_free(&[&session, &private], || {
            sweep_dirs(Some(&rt), &tmp, std::process::id(), &mut fixed(mounts()));
        });
        assert!(swept);
        std::fs::remove_dir_all(rt).unwrap();
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn stale_cgroups_are_empty_and_their_waytty_gone() {
        let (empty, busy) = ("populated 0\nfrozen 0\n", "populated 1\nfrozen 0\n");
        let gone = |pid: u32| pid != 7;
        assert!(stale_cgroup(5, Some(empty), 1, gone), "empty, its waytty gone");
        assert!(!stale_cgroup(5, Some(busy), 1, gone), "processes left in it");
        assert!(!stale_cgroup(7, Some(empty), 1, gone), "its waytty lives (its session may be starting)");
        assert!(stale_cgroup(7, Some(empty), 7, gone), "our own pid: a leftover");
        assert!(!stale_cgroup(5, None, 1, gone), "cgroup.events unreadable");
        assert!(!stale_cgroup(5, Some("frozen 0\n"), 1, gone), "no populated line");
    }

    #[test]
    fn pinned_mounts_never_follow_symlinks() {
        let rt = runtime("pin");
        std::fs::create_dir_all(rt.join("d/a/b/doc")).unwrap();
        let outside = rt.join("outside");
        std::fs::create_dir_all(outside.join("doc")).unwrap();
        std::os::unix::fs::symlink(&outside, rt.join("d/link")).unwrap();
        std::os::unix::fs::symlink(outside.join("doc"), rt.join("d/a/b/swapped")).unwrap();
        let dir = File::open(rt.join("d")).unwrap();
        let canon = std::fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).unwrap();
        let at = |p: PathBuf| Mount { id: 0, fstype: "fuse.portal".into(), point: p, owner: None };
        let pin = |p: PathBuf, mounts: &[PathBuf]| pin_mount(dir.as_raw_fd(), &canon, &at(p), mounts);
        // A plain dir (on the dir's own mount) is no mount's root, whatever
        // id mountinfo gave.
        let plain = pin(canon.join("a/b/doc"), &[]).unwrap_err();
        assert!(plain.contains("not that mount"), "{plain}");
        let mut own = at(canon.join("a/b/doc"));
        own.id = mount_of(dir.as_raw_fd()).unwrap().0.unwrap();
        let same_id = pin_mount(dir.as_raw_fd(), &canon, &own, &[]).unwrap_err();
        assert!(same_id.contains("not a mount's root"), "{same_id}");
        assert_eq!(pin(canon.join("a/b/swapped"), &[]).unwrap_err(), "it is a symlink (or no dir) now");
        assert!(pin(canon.join("link/doc"), &[]).unwrap_err().contains("without leaving"), "symlink not followed");
        assert!(pin(canon.join("a/../link/doc"), &[]).unwrap_err().contains("without leaving"), "no ..");
        assert!(pin(outside.join("doc"), &[]).unwrap_err().contains("without leaving"), "not in the dir");
        assert!(pin(canon.join("a/b/doc"), &[canon.join("a")]).unwrap_err().contains("without leaving"), "no mount point passed");
        std::fs::remove_dir_all(rt).unwrap();
    }
}

#[cfg(test)]
mod mountinfo_tests {
    use super::*;

    #[test]
    fn parses_mountinfo() {
        let info = "22 1 0:21 / /run/user/1000 rw - tmpfs tmpfs rw\n\
                    90 22 0:60 / /run/user/1000/waytty-session-7/doc rw - fuse.portal portal rw,user_id=1000,group_id=1000\n\
                    92 22 0:62 / /run/user/1000/waytty-session-7/a\\040b rw - tmpfs none rw\n";
        let m = parse_mountinfo(info).unwrap();
        assert_eq!(m[1], Mount { id: 90, fstype: "fuse.portal".into(), point: "/run/user/1000/waytty-session-7/doc".into(), owner: Some(1000) });
        assert_eq!(m[0].owner, None);
        assert_eq!(m[2].point, PathBuf::from("/run/user/1000/waytty-session-7/a b"));
        // Anything off: unknown, not "no mounts".
        assert_eq!(parse_mountinfo(""), None);
        assert_eq!(parse_mountinfo("22 1 0:21 / /run/user/1000 rw tmpfs tmpfs rw\n"), None);
        assert_eq!(parse_mountinfo(&format!("{info}garbage\n")), None);
    }

    #[test]
    fn clear_dir_leaves_mounts_alone() {
        // A fake mountinfo: `keep/mnt` stands for a mount point.
        let tmp = std::env::temp_dir().join(format!("waytty-clear-test-{}", std::process::id()));
        std::fs::create_dir_all(tmp.join("keep/mnt/inside")).unwrap();
        std::fs::write(tmp.join("keep/mnt/inside/file"), "x").unwrap();
        std::fs::write(tmp.join("keep/sibling"), "x").unwrap();
        std::fs::create_dir_all(tmp.join("gone/deep")).unwrap();
        std::fs::write(tmp.join("gone/deep/file"), "x").unwrap();
        let canon = std::fs::canonicalize(&tmp).unwrap();
        let fd = File::open(&tmp).unwrap();
        let r = clear_dir(fd.as_raw_fd(), &canon, &[canon.join("keep/mnt")], None);
        assert!(r.is_err(), "not emptied");
        assert!(tmp.join("keep/mnt/inside/file").exists(), "the mount is untouched");
        assert!(!tmp.join("keep/sibling").exists() && !tmp.join("gone").exists(), "the rest is gone");
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn unmount_results_round_trip() {
        for r in [Unmounted::All, Unmounted::Remain, Unmounted::Unknown] {
            assert_eq!(Unmounted::from_byte(r.byte()), r);
        }
        // Anything else is no claim that the mounts are gone.
        assert_eq!(Unmounted::from_byte(b'u'), Unmounted::Unknown);
    }

    #[test]
    fn decodes_octal_escapes() {
        assert_eq!(unescape_mountinfo("/run/user/1000/a\\040b\\134c"), b"/run/user/1000/a b\\c");
        assert_eq!(unescape_mountinfo("/x\\01"), b"/x\\01");
        assert_eq!(unescape_mountinfo("/plain"), b"/plain");
    }
}
