//! Everything about the session around the compositor: desktop presets,
//! isolation directories, the runtime directory, the log file and stopping
//! the child's whole process tree.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{DirBuilder, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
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
    /// (isolated unless --no-isolate; needs pipewire and wireplumber).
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

/// What to run, and the extra environment for it.
pub struct Launch {
    pub argv: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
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

/// The command and environment for `--desktop` / `COMMAND`, plus isolation.
/// Also returns notes for the log (the log isn't open yet).
pub fn launch(desktop: Option<Desktop>, command: &[OsString], isolate: bool) -> anyhow::Result<(Launch, Vec<String>)> {
    let mut env: Vec<(OsString, OsString)> = Vec::new();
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
    }
    // The XDG_CONFIG_HOME the child will see.
    let child_config_home = env
        .iter()
        .find(|(k, _)| k == "XDG_CONFIG_HOME")
        .map(|(_, v)| PathBuf::from(v))
        .or_else(config_home);
    // A WM preset without a config of the user's own gets waytty's default.
    let mut wm_args = |d: Desktop| -> anyhow::Result<Vec<OsString>> {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        match &child_config_home {
            Some(c) if crate::wmdefault::has_user_config(d, c, &home) => {
                notes.push(format!("{}: using your own config", d.name()));
                Ok(Vec::new())
            }
            _ => {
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
            let mut dirs = dir.into_os_string();
            dirs.push(":");
            dirs.push(std::env::var_os("XDG_CONFIG_DIRS").unwrap_or_else(|| "/etc/xdg".into()));
            env.push(("XDG_CONFIG_DIRS".into(), dirs));
            vec!["dbus-run-session".into(), "--".into(), "startplasma-wayland".into()]
        }
    };
    if argv.is_empty() {
        bail!("no command given (use --desktop or `waytty -- COMMAND`)");
    }
    Ok((Launch { argv, env }, notes))
}

impl Launch {
    /// The child command: its own session and process group (so it never
    /// touches our terminal and is stopped as a whole), output to `log`, and
    /// no blocked signals.
    pub fn command(&self, log: &File) -> anyhow::Result<std::process::Command> {
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new(&self.argv[0]);
        cmd.args(&self.argv[1..])
            .envs(self.env.iter().map(|(k, v)| (k, v)))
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
/// which the caller removes on exit.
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

/// Every live process in the child's process group or below waytty in the
/// process tree.
fn session_processes(pgid: i32) -> Vec<i32> {
    let me = std::process::id() as i32;
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    let mut in_group = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        // pid (comm) state ppid pgrp ...; comm may contain spaces and parens.
        let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else { continue };
        let f: Vec<&str> = rest.split_whitespace().collect();
        if f.len() < 3 || f[0] == "Z" {
            continue;
        }
        let ppid: i32 = f[1].parse().unwrap_or(0);
        let pgrp: i32 = f[2].parse().unwrap_or(0);
        children.entry(ppid).or_default().push(pid);
        if pgrp == pgid {
            in_group.push(pid);
        }
    }
    let mut seen: HashSet<i32> = in_group.iter().copied().collect();
    let mut stack = vec![me];
    while let Some(p) = stack.pop() {
        for &c in children.get(&p).map(Vec::as_slice).unwrap_or(&[]) {
            if seen.insert(c) {
                stack.push(c);
            }
        }
    }
    seen.remove(&me);
    seen.into_iter().collect()
}

fn reap_all() {
    loop {
        let mut status = 0;
        if unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) } <= 0 {
            break;
        }
    }
}

/// Stop the child's whole session: SIGTERM to its process group and every
/// descendant, then SIGKILL whatever is left after `grace`.
pub fn terminate_session(pgid: i32, grace: Duration) {
    if pgid <= 0 {
        return;
    }
    let signal_all = |sig: i32| {
        unsafe { libc::kill(-pgid, sig) };
        for pid in session_processes(pgid) {
            unsafe { libc::kill(pid, sig) };
        }
    };
    reap_all();
    if session_processes(pgid).is_empty() {
        return;
    }
    signal_all(libc::SIGTERM);
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        reap_all();
        if session_processes(pgid).is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let left = session_processes(pgid);
    tracing::warn!(count = left.len(), "processes ignored SIGTERM; sending SIGKILL");
    signal_all(libc::SIGKILL);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        reap_all();
        if session_processes(pgid).is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
