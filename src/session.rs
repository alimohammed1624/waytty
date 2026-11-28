//! Everything about the session around the compositor: desktop presets,
//! isolation directories, the runtime directory, the log file and stopping
//! the child's whole process tree.

use std::ffi::{OsStr, OsString};
use std::fs::{DirBuilder, File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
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
    /// The session's private runtime dir, if it has one: the watchdog
    /// unmounts the FUSE filesystems left there if waytty dies.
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

/// A private runtime dir for an isolated session,
/// `$XDG_RUNTIME_DIR/waytty-<pid>`, mode 0700. Keeps the session off the
/// real session's sockets (its bus, PipeWire and PulseAudio, the systemd
/// user manager, the keyring). `remove_runtime_dirs` removes it on exit.
pub fn child_runtime_dir(prefix: &str) -> anyhow::Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    let rt = PathBuf::from(base).join(format!("{prefix}-{}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&rt).with_context(|| format!("creating {}", rt.display()))?;
    register_runtime_dir(&rt);
    Ok(rt)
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
/// processes are gone. Allocates (and may run `fusermount`): in the panic
/// hook it runs after teardown, like the panic message itself.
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
            unmount_fuse_under(&d.path);
            match clear_dir(fd.as_raw_fd()) {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!("emptying {}: {e}", d.path.display());
                    false
                }
            }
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

/// Delete everything in the directory open as `dir`, never following
/// symlinks: every name is resolved relative to its verified parent.
fn clear_dir(dir: libc::c_int) -> std::io::Result<()> {
    let names = {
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
        names
    };
    let mut result = Ok(());
    for name in names {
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
        let sub = unsafe {
            libc::openat(dir, name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        };
        if sub >= 0 {
            let r = clear_dir(sub);
            unsafe { libc::close(sub) };
            if r.is_err() {
                result = r;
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

/// Lazily unmount the FUSE filesystems under `dir` that portal and gvfs
/// daemons may have left there (their daemons may still be running, or be
/// gone and the mounts disconnected).
fn unmount_fuse_under(dir: &Path) {
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mountinfo") else { return };
    for line in mounts.lines() {
        let Some((pre, post)) = line.split_once(" - ") else { continue };
        let Some(mp) = pre.split(' ').nth(4) else { continue };
        if !post.split(' ').next().is_some_and(|t| t == "fuse" || t.starts_with("fuse.")) {
            continue;
        }
        let mp = PathBuf::from(OsString::from_vec(unescape_mountinfo(mp)));
        if !mp.starts_with(dir) {
            continue;
        }
        let tries: [(&str, &[&str]); 3] = [("fusermount3", &["-u", "-z"]), ("fusermount", &["-u", "-z"]), ("umount", &["-l"])];
        for (prog, args) in tries {
            let ok = std::process::Command::new(prog)
                .args(args)
                .arg(&mp)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                break;
            }
        }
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

/// Gate messages: the session is in a cgroup of its own, or it isn't.
const GATE_CGROUP: u8 = b'c';
const GATE_NO_CGROUP: u8 = b'p';

/// Holds the spawned child, the watchdog, before it runs anything, so it
/// can be put in its own cgroup first (see `contain`): no process of the
/// session ever starts outside it. The pipe stays open for as long as waytty
/// runs: the watchdog takes its end of file for waytty's death.
pub struct Gate {
    fd: OwnedFd,
    /// The real command's name, for messages.
    pub name: String,
}

impl Gate {
    /// Let the watchdog start the real command; `contained`: the session is
    /// in a cgroup of its own. The write end is then kept open until waytty
    /// exits (it is close-on-exec, so nothing else waytty starts holds it).
    pub fn open(self, contained: bool) {
        use std::os::fd::IntoRawFd;
        let msg = if contained { GATE_CGROUP } else { GATE_NO_CGROUP };
        let n = unsafe { libc::write(self.fd.as_raw_fd(), [msg].as_ptr().cast(), 1) };
        if n != 1 {
            tracing::warn!("starting {}: {}", self.name, std::io::Error::last_os_error());
        }
        let _ = self.fd.into_raw_fd();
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
        let mut fds = [0; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error()).context("creating a pipe");
        }
        let (gate_read, gate_write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        // This very binary, even if it was replaced or deleted since.
        let mut cmd = std::process::Command::new("/proc/self/exe");
        cmd.arg0("waytty-watchdog");
        if self.isolate {
            for var in ISOLATED_UNSET {
                cmd.env_remove(var);
            }
        }
        cmd.arg(WATCHDOG_ARG)
            .arg(self.runtime_dir.as_deref().map(Path::as_os_str).unwrap_or_default())
            .args(&self.argv)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .env(SESSION_TAG_VAR, session_tag())
            .env_remove("WAYLAND_SOCKET")
            .env_remove("DISPLAY")
            .stdin(gate_read)
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?);
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
                Ok(())
            });
        }
        let name = Path::new(&self.argv[0]).file_name().unwrap_or(self.argv[0].as_os_str()).to_string_lossy().into_owned();
        Ok((cmd, Gate { fd: gate_write, name }))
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

/// `waytty --waytty-watchdog RUNTIME_DIR COMMAND...`: the session's first
/// process, in its cgroup and process group, holding the gate pipe on stdin.
///
/// It waits at the gate, then starts COMMAND (stdin from /dev/null) and
/// exits with its status (128 + the signal if it was killed), forwarding
/// termination signals sent to it alone. waytty never closes its end of the
/// pipe, so end of file means waytty died without a teardown (SIGKILL, say):
/// the watchdog then lazily unmounts the FUSE filesystems in RUNTIME_DIR (if
/// not empty) and kills the whole session, itself included, through its
/// cgroup's `cgroup.kill`; without a cgroup, every process of its process
/// group and every process carrying the session tag (see `SESSION_TAG_VAR`).
///
/// waytty itself rather than a shell: no quoting, a real cgroup check, and
/// the same /proc scan as teardown.
pub fn watchdog(args: Vec<OsString>) -> ! {
    unsafe { libc::prctl(libc::PR_SET_NAME, c"waytty-watchdog".as_ptr()) };
    let [runtime_dir, program, rest @ ..] = &args[..] else {
        eprintln!("waytty: {WATCHDOG_ARG} needs a runtime dir and a command");
        std::process::exit(2);
    };
    // waytty starts it in a session of its own: its process group is the
    // session's, never someone else's.
    if unsafe { libc::getsid(0) } != std::process::id() as i32 {
        eprintln!("waytty: {WATCHDOG_ARG} is for waytty's own use");
        std::process::exit(2);
    }
    let read = |fd: i32| loop {
        let mut b = 0u8;
        let n = unsafe { libc::read(fd, (&raw mut b).cast(), 1) };
        if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        break (n == 1).then_some(b);
    };
    // waytty gone before it opened the gate: nothing was started.
    let Some(msg) = read(0) else { std::process::exit(1) };
    let cg_kill = if msg == GATE_CGROUP { own_cgroup_kill() } else { None };
    // The pipe moves to a close-on-exec fd; the command gets /dev/null.
    let guard = unsafe { libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3) };
    let null = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if guard < 0 || null < 0 || unsafe { libc::dup2(null, 0) } < 0 {
        eprintln!("waytty-watchdog: {}", std::io::Error::last_os_error());
        std::process::exit(1);
    }
    unsafe { libc::close(null) };

    let child = match std::process::Command::new(program).args(rest).spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("waytty: starting {}: {e}", program.to_string_lossy());
            std::process::exit(if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 });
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
    let pid = child.id() as i32;
    drop(child);
    WATCHED.store(pid, Ordering::Relaxed);
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
        unsafe { libc::signal(sig, forward_signal as *const () as libc::sighandler_t) };
    }
    // SIGCHLD stays blocked except while waiting in ppoll, so the
    // command's exit always interrupts the wait.
    unsafe {
        libc::signal(libc::SIGCHLD, ignore_signal as *const () as libc::sighandler_t);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGCHLD);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
    // Only waytty writes to the pipe, and only the gate message: wait for
    // its end (waytty died) or the command's exit. When both have come,
    // waytty's death wins: the command may have exited because of it.
    let waytty_gone = || {
        let mut pfd = libc::pollfd { fd: guard, events: libc::POLLIN, revents: 0 };
        (unsafe { libc::poll(&mut pfd, 1, 0) }) == 1 && read(guard).is_none()
    };
    loop {
        if waytty_gone() {
            break;
        }
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let exited = unsafe {
            libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
        } == 0
            && unsafe { info.si_pid() } == pid;
        if exited {
            WATCHED.store(0, Ordering::Relaxed);
            let mut status = 0;
            unsafe { libc::waitpid(pid, &mut status, 0) };
            let code = if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else if libc::WIFSIGNALED(status) {
                128 + libc::WTERMSIG(status)
            } else {
                1
            };
            std::process::exit(code);
        }
        let mut pfd = libc::pollfd { fd: guard, events: libc::POLLIN, revents: 0 };
        let mut unblocked: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut unblocked);
            libc::ppoll(&mut pfd, 1, std::ptr::null(), &unblocked);
        }
    }
    eprintln!("waytty-watchdog: waytty is gone; stopping the session");
    if !runtime_dir.is_empty() {
        unmount_fuse_under(Path::new(runtime_dir));
    }
    if let Some(fd) = cg_kill
        && unsafe { libc::write(fd.as_raw_fd(), b"1".as_ptr().cast(), 1) } == 1
    {
        // Killed with the rest of the cgroup.
        loop {
            unsafe { libc::pause() };
        }
    }
    let pgid = unsafe { libc::getpgrp() };
    let tag = std::env::var(SESSION_TAG_VAR).ok();
    let mut procs = SCAN.lock().unwrap_or_else(|p| p.into_inner());
    for _ in 0..50 {
        let mut found = 0;
        let scanned = scan_session(pgid, tag.as_deref(), &mut procs[..], |p| {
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
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
    std::process::exit(137);
}

/// The watchdog's own cgroup's `cgroup.kill`, opened, if that cgroup is one
/// waytty made for the session (`contain`): never a cgroup it merely runs in.
fn own_cgroup_kill() -> Option<OwnedFd> {
    let cg = cgroup_of("self")?;
    let name = cg.rsplit('/').next()?;
    if !name.starts_with("waytty-") {
        eprintln!("waytty-watchdog: not in a session cgroup ({cg})");
        return None;
    }
    let path = cgroup2_mount()?.join(cg.trim_start_matches('/')).join("cgroup.kill");
    match OpenOptions::new().write(true).custom_flags(libc::O_CLOEXEC).open(&path) {
        Ok(f) => Some(f.into()),
        Err(e) => {
            eprintln!("waytty-watchdog: {}: {e}", path.display());
            None
        }
    }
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
/// PAM), create a private 0700 directory and use it. Returns that directory,
/// which `remove_runtime_dirs` removes on exit.
pub fn ensure_runtime_dir() -> anyhow::Result<Option<PathBuf>> {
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
    // Single-threaded at this point.
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", &dir) };
    register_runtime_dir(&dir);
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
/// Returns whether the child is in a cgroup of its own.
pub fn contain(pid: i32, name: &str) -> bool {
    #[cfg(debug_assertions)]
    if DEBUG_NO_CGROUP.load(Ordering::Relaxed) {
        tracing::warn!("WAYTTY_DEBUG_NO_CGROUP=1: no cgroup for the session");
        return false;
    }
    let Some(mount) = cgroup2_mount() else {
        tracing::warn!("no cgroup v2 mount; stopping the session through its process group and /proc");
        return false;
    };
    let scope = systemd_scope(pid, name, &mount);
    let (how, dir) = match scope {
        Ok(d) => ("systemd user scope", d),
        Err(scope_err) => match delegated_cgroup(pid, &mount) {
            Ok(d) => ("delegated cgroup", d),
            Err(e) => {
                tracing::warn!(
                    "no cgroup for the session (user scope: {scope_err:#}; delegated cgroup: {e:#}); \
                     stopping it through its process group and /proc"
                );
                return false;
            }
        },
    };
    match open_cgroup(&dir) {
        Ok(()) => tracing::info!("session in {how} {}", dir.display()),
        Err(e) => tracing::warn!("session in {how} {}, but {e:#}; stopping it through its process group and /proc", dir.display()),
    }
    true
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
/// the scope's cgroup dir once `pid` is in it.
fn systemd_scope(pid: i32, name: &str, mount: &Path) -> anyhow::Result<PathBuf> {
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
            return Ok(mount.join(cg.trim_start_matches('/')));
        }
        if Instant::now() > deadline {
            bail!("{unit} was created, but the session didn't move into it");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Make a cgroup for the session under waytty's own, if that one is
/// delegated (systemd's `Delegate=yes`), and move `pid` into it.
fn delegated_cgroup(pid: i32, mount: &Path) -> anyhow::Result<PathBuf> {
    let own = cgroup_of("self").context("reading /proc/self/cgroup")?;
    let dir = mount.join(own.trim_start_matches('/'));
    let c_dir = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())?;
    let delegated = [c"user.delegate", c"trusted.delegate"].iter().any(|attr| {
        let mut v = [0u8; 8];
        let n = unsafe { libc::getxattr(c_dir.as_ptr(), attr.as_ptr(), v.as_mut_ptr().cast(), v.len()) };
        n == 1 && v[0] == b'1'
    });
    if !delegated {
        bail!("{} is not delegated", dir.display());
    }
    let sub = dir.join(format!("waytty-session-{}", std::process::id()));
    DirBuilder::new().mode(0o755).create(&sub).with_context(|| format!("creating {}", sub.display()))?;
    if let Err(e) = std::fs::write(sub.join("cgroup.procs"), pid.to_string()) {
        let _ = std::fs::remove_dir(&sub);
        return Err(e).with_context(|| format!("moving the session into {}", sub.display()));
    }
    let _ = CG_OWN_DIR.set(std::ffi::CString::new(sub.as_os_str().as_encoded_bytes())?);
    Ok(sub)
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
/// as `procs`; returns how many there were. Allocation-free.
fn cg_signal(procs: i32, sig: i32) -> Option<usize> {
    if unsafe { libc::lseek(procs, 0, libc::SEEK_SET) } < 0 {
        return None;
    }
    let me = std::process::id() as i64;
    let mut count = 0;
    let mut num: Option<i64> = None;
    let mut handle = |pid: i64| {
        if pid > 0 && pid != me && pid <= i32::MAX as i64 {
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
    Some(count)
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

/// Why a /proc read failed: the process is gone (or not ours to read), or
/// the read itself failed (no file descriptors left, say), so the scan
/// can't be trusted.
enum ReadError {
    Gone,
    Failed,
}

/// Open `/proc/<pid>/<file>` read-only.
fn open_proc(pid: i32, file: &[u8]) -> Result<i32, ReadError> {
    let mut path = [0u8; 64];
    let path = proc_path(&mut path, pid, file);
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd >= 0 {
        return Ok(fd);
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ENOENT | libc::ESRCH | libc::EACCES | libc::EPERM) => Err(ReadError::Gone),
        _ => Err(ReadError::Failed),
    }
}

/// Read up to `buf.len()` bytes of `/proc/<pid>/stat`: (state, ppid, pgrp).
fn read_stat(pid: i32) -> Result<(u8, i32, i32), ReadError> {
    let fd = open_proc(pid, b"stat")?;
    // pid (comm) state ppid pgrp ...: comm is at most 16 bytes, but may
    // contain spaces and parens.
    let mut buf = [0u8; 256];
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    unsafe { libc::close(fd) };
    // A process that exits while we read it gives an empty read or ESRCH.
    let buf = &buf[..usize::try_from(n).map_err(|_| ReadError::Gone)?];
    let parse = || {
        let rest = &buf[buf.iter().rposition(|&b| b == b')')? + 1..];
        let mut fields = rest.split(|&b| b == b' ').filter(|f| !f.is_empty());
        let state = *fields.next()?.first()?;
        let num = |f: Option<&[u8]>| -> Option<i32> { std::str::from_utf8(f?).ok()?.parse().ok() };
        Some((state, num(fields.next())?, num(fields.next())?))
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
            unsafe { libc::close(fd) };
            return Err(ReadError::Failed);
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
/// this run's session tag, and every descendant of those and of waytty
/// (orphans reparent to waytty, the subreaper).
///
/// Every /proc entry is looked at. When `procs` is full, direct members
/// (group, tag, waytty's children) found after that go to `overflow`
/// instead, and the scan is incomplete: descendants of the processes left
/// out can't be resolved. An incomplete scan is no proof the session is
/// gone.
///
/// Allocation-free: /proc is read with `getdents64` into a stack buffer,
/// and each process's `stat` and `environ` into stack buffers.
fn scan_session(pgid: i32, tag: Option<&str>, procs: &mut [Proc], mut overflow: impl FnMut(i32)) -> Option<(usize, bool)> {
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
            let (state, ppid, pgrp) = match read_stat(pid) {
                Ok(s) => s,
                Err(ReadError::Gone) => continue,
                Err(ReadError::Failed) => {
                    break 'read false;
                }
            };
            if state == b'Z' {
                continue;
            }
            let member = if pgrp == pgid || ppid == me {
                true
            } else if needle.is_empty() {
                false
            } else {
                match environ_contains(pid, needle) {
                    Ok(found) => found,
                    Err(ReadError::Gone) => false,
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
/// `procs` is given) and the child's process group.
fn signal_session(pgid: i32, sig: i32, procs: Option<&mut [Proc]>) -> Left {
    reap_all();
    let mut left = Left { found: 0, known: false };
    if let (Some(list), Some(events)) = (cg_fd(&CG_PROCS), cg_fd(&CG_EVENTS)) {
        let listed = cg_signal(list, if sig == libc::SIGKILL { 0 } else { sig });
        if sig == libc::SIGKILL
            && let Some(kill) = cg_fd(&CG_KILL)
        {
            unsafe { libc::write(kill, b"1".as_ptr().cast(), 1) };
        }
        if let (Some(n), Some(populated)) = (listed, cg_populated(events)) {
            // Processes in a cgroup below it aren't listed, but count.
            left.found += n.max(populated as usize);
            left.known = true;
        }
    }
    if let Some(procs) = procs {
        let tag = SESSION_TAG.get().map(String::as_str);
        let mut extra = 0;
        let scanned = scan_session(pgid, tag, procs, |pid| {
            if sig != 0 {
                unsafe { libc::kill(pid, sig) };
            }
            extra += 1;
        });
        if let Some((n, complete)) = scanned {
            for p in procs[..n].iter().filter(|p| p.member) {
                if sig != 0 {
                    unsafe { libc::kill(p.pid, sig) };
                }
                left.found += 1;
            }
            left.found += extra;
            left.known |= complete;
        }
    }
    if unsafe { libc::kill(-pgid, sig) } == 0 && !left.known {
        left.found = left.found.max(1);
    }
    left
}

/// Stop the child's whole session: SIGTERM, then SIGKILL whatever is left
/// after `grace`, then wait up to two more seconds. Returns how many
/// processes needed SIGKILL.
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
/// Also runs from the panic hook: no allocation, no logging, bounded time.
/// If another teardown holds the scan buffer (a panic during teardown), only
/// the cgroup and the process group are signalled.
pub fn terminate_session(pgid: i32, grace: Duration) -> usize {
    if pgid <= 0 {
        return 0;
    }
    let killed = match SCAN.try_lock() {
        Ok(mut g) => stop_session(pgid, grace, Some(&mut g[..])),
        Err(std::sync::TryLockError::Poisoned(p)) => stop_session(pgid, grace, Some(&mut p.into_inner()[..])),
        Err(std::sync::TryLockError::WouldBlock) => stop_session(pgid, grace.min(Duration::from_millis(500)), None),
    };
    // A cgroup waytty made itself goes once empty (rmdir fails otherwise).
    if let Some(dir) = CG_OWN_DIR.get() {
        unsafe { libc::rmdir(dir.as_ptr()) };
    }
    killed
}

fn stop_session(pgid: i32, grace: Duration, mut procs: Option<&mut [Proc]>) -> usize {
    let mut round = |sig: i32| signal_session(pgid, sig, procs.as_deref_mut());
    let done = |l: &Left| l.known && l.found == 0;
    if done(&round(libc::SIGTERM)) {
        return 0;
    }
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        if done(&round(0)) {
            return 0;
        }
    }
    let killed = round(libc::SIGKILL).found;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        if done(&round(0)) {
            break;
        }
    }
    killed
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
        let (n, complete) = scan_session(pgid, None, &mut procs, |_| {}).expect("scan");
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
        let r = scan_session(pgid, None, &mut [], |pid| overflowed.push(pid));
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
        assert_eq!(cg_signal(procs.as_raw_fd(), 0), Some(2));
        assert_eq!(cg_signal(procs.as_raw_fd(), 0), Some(2));
        assert_eq!(cg_populated(events.as_raw_fd()), Some(true));
        std::fs::write(tmp.join("events"), "populated 0\nfrozen 0\n").unwrap();
        assert_eq!(cg_populated(events.as_raw_fd()), Some(false));
        std::fs::remove_dir_all(tmp).unwrap();
    }
}

#[cfg(test)]
mod runtime_dir_tests {
    use super::*;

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
mod mountinfo_tests {
    use super::unescape_mountinfo;

    #[test]
    fn decodes_octal_escapes() {
        assert_eq!(unescape_mountinfo("/run/user/1000/a\\040b\\134c"), b"/run/user/1000/a b\\c");
        assert_eq!(unescape_mountinfo("/x\\01"), b"/x\\01");
        assert_eq!(unescape_mountinfo("/plain"), b"/plain");
    }
}
