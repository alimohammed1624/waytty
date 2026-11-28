//! Everything about the session around the compositor: desktop presets,
//! isolation directories, the runtime directory, the log file and stopping
//! the child's whole process tree.

use std::ffi::{OsStr, OsString};
use std::fs::{DirBuilder, File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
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
    Ok((Launch { argv, env, isolate }, notes))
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

/// Unmount the FUSE filesystems under `dir` that portal and gvfs daemons
/// may have left there.
fn unmount_fuse_under(dir: &Path) {
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mountinfo") else { return };
    for line in mounts.lines() {
        let Some(mp) = line.split(' ').nth(4) else { continue };
        let mp = mp.replace("\\040", " ");
        if Path::new(&mp).starts_with(dir) {
            for prog in ["fusermount3", "fusermount"] {
                let ok = std::process::Command::new(prog)
                    .args(["-u", "-z", &mp])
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
}

impl Launch {
    /// The child command: its own session and process group (so it never
    /// touches our terminal and is stopped as a whole), output to `log`, and
    /// no blocked signals.
    pub fn command(&self, log: &File) -> anyhow::Result<std::process::Command> {
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new(&self.argv[0]);
        if self.isolate {
            for var in ISOLATED_UNSET {
                cmd.env_remove(var);
            }
        }
        cmd.args(&self.argv[1..])
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .env(SESSION_TAG_VAR, session_tag())
            .env_remove("WAYLAND_SOCKET")
            .env_remove("DISPLAY")
            .stdin(std::process::Stdio::null())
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
        Ok(cmd)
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

/// A process seen in /proc.
#[derive(Clone, Copy)]
struct Proc {
    pid: i32,
    ppid: i32,
    /// Part of the session.
    member: bool,
}

/// At most this many processes are looked at (more than a desktop machine
/// runs). A fixed buffer: teardown also runs from the panic hook, where it
/// must not allocate.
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
        if n <= 0 {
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
/// test that teardown still stops the process group.
#[cfg(debug_assertions)]
static DEBUG_SCAN_FAIL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Read the debug settings for teardown (debug builds only). Call before
/// the child starts: the panic hook can't read the environment.
pub fn init_debug() {
    #[cfg(debug_assertions)]
    if std::env::var_os("WAYTTY_DEBUG_SCAN_FAIL").is_some_and(|v| v == "1") {
        DEBUG_SCAN_FAIL.store(true, std::sync::atomic::Ordering::Relaxed);
        tracing::warn!("WAYTTY_DEBUG_SCAN_FAIL=1: every /proc scan fails");
    }
}

/// Mark the session's live processes in `procs`; returns how many entries
/// were filled in, or `None` if /proc couldn't be read (then nothing is
/// known about the session, not even that it is empty). Members are the
/// child's process group, processes carrying this run's session tag, and
/// every descendant of those and of waytty (orphans reparent to waytty, the
/// subreaper).
///
/// Allocation-free: /proc is read with `getdents64` into a stack buffer,
/// and each process's `stat` and `environ` into stack buffers.
fn scan_session(pgid: i32, tag: Option<&str>, procs: &mut [Proc]) -> Option<usize> {
    #[cfg(debug_assertions)]
    if DEBUG_SCAN_FAIL.load(std::sync::atomic::Ordering::Relaxed) {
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

    let dir = unsafe { libc::open(c"/proc".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if dir < 0 {
        return None;
    }
    // struct linux_dirent64: u64 ino, i64 off, u16 reclen, u8 type, name.
    const NAME: usize = 19;
    let mut buf = [0u8; 8192];
    let mut n = 0;
    let mut ok = true;
    'read: while n < procs.len() {
        let got = unsafe { libc::syscall(libc::SYS_getdents64, dir, buf.as_mut_ptr(), buf.len()) };
        if got <= 0 {
            ok = got == 0;
            break;
        }
        let got = (got as usize).min(buf.len());
        let mut off = 0;
        while off + NAME < got {
            let reclen = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
            if reclen <= NAME || off + reclen > got {
                ok = false;
                break 'read;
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
                    ok = false;
                    break 'read;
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
                        ok = false;
                        break 'read;
                    }
                }
            };
            procs[n] = Proc { pid, ppid, member };
            n += 1;
            if n == procs.len() {
                break 'read;
            }
        }
    }
    unsafe { libc::close(dir) };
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
    Some(n)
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

/// Stop the child's whole session (see `scan_session` for what belongs to
/// it): SIGTERM, then SIGKILL whatever is left after `grace`, then wait up
/// to two more seconds. Returns how many processes needed SIGKILL.
///
/// The child's process group is always signalled, whatever the scan finds:
/// a scan that fails (no file descriptors left, say) means the session is
/// unknown, not empty. The child itself is always in that group: it is a
/// session leader (`setsid`), which can't change its process group.
///
/// Also runs from the panic hook: no allocation, no logging, bounded time.
/// If another teardown holds the scan buffer (a panic during teardown), only
/// the process group is signalled.
pub fn terminate_session(pgid: i32, grace: Duration) -> usize {
    if pgid <= 0 {
        return 0;
    }
    let mut guard = match SCAN.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            unsafe { libc::kill(-pgid, libc::SIGTERM) };
            std::thread::sleep(grace.min(Duration::from_millis(500)));
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
            return 0;
        }
    };
    let procs = &mut guard[..];
    let tag = SESSION_TAG.get().map(String::as_str);
    // Signal the members found and the process group (`sig` 0 only checks);
    // returns how many processes are left: the members found, or if the
    // scan failed, 1 while the process group still exists.
    let mut signal_all = |sig: i32| -> usize {
        reap_all();
        let scanned = scan_session(pgid, tag, procs);
        let mut left = 0;
        for p in procs[..scanned.unwrap_or(0)].iter().filter(|p| p.member) {
            if sig != 0 {
                unsafe { libc::kill(p.pid, sig) };
            }
            left += 1;
        }
        let group_exists = unsafe { libc::kill(-pgid, sig) } == 0;
        if scanned.is_none() && group_exists {
            left = 1;
        }
        left
    };
    if signal_all(libc::SIGTERM) == 0 {
        return 0;
    }
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        if signal_all(0) == 0 {
            return 0;
        }
    }
    let killed = signal_all(libc::SIGKILL);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        if signal_all(0) == 0 {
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
        let n = scan_session(pgid, None, &mut procs).expect("scan");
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
