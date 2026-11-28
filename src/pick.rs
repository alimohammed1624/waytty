//! Picking the desktop for plain `waytty` (no `--desktop`, no command).
//!
//! In order, the first one that is installed wins:
//!
//! 1. An explicit pin: `desktop=NAME` in `${XDG_CONFIG_HOME:-~/.config}/waytty/desktop`,
//!    written by the installer only when it installed that desktop or was
//!    given `WAYTTY_DESKTOP`, or by the user.
//! 2. The user's own desktop: their graphical logind sessions (the session's
//!    `Desktop`, else `XDG_CURRENT_DESKTOP`/`XDG_SESSION_DESKTOP` of their
//!    processes in it), then AccountsService's session for the user, then
//!    the display manager's default session.
//! 3. A bare `NAME` in that file, as waytty 0.1.1's installer wrote it
//!    whenever any desktop was installed: only a hint.
//! 4. Full desktops before window managers: kde, gnome, labwc, sway, weston.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedObjectPath;

use crate::session::Desktop;

/// The fallback order when nothing says which desktop the user has.
const FALLBACK: [Desktop; 5] = [Desktop::Kde, Desktop::Gnome, Desktop::Labwc, Desktop::Sway, Desktop::Weston];

#[derive(Debug, PartialEq, Eq)]
pub enum Pin {
    /// `desktop=NAME`: the user's (or the installer's deliberate) choice.
    Explicit(Desktop),
    /// A bare `NAME` (waytty 0.1.1's format), or nothing usable.
    Hint(Desktop),
    None,
}

/// Parse the pin file. `desktop=NAME` (comments start with `#`) is explicit;
/// a bare desktop name is the old format and only a hint.
pub fn parse_pin(text: &str) -> Pin {
    let mut bare = None;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            if key.trim() == "desktop" {
                return Desktop::from_str(value.trim(), true).map_or(Pin::None, Pin::Explicit);
            }
        } else if bare.is_none() {
            bare = Desktop::from_str(line, true).ok();
        }
    }
    bare.map_or(Pin::None, Pin::Hint)
}

/// Map desktop names as found in `XDG_CURRENT_DESKTOP`, `XDG_SESSION_DESKTOP`,
/// logind's `Desktop` or a session file's `DesktopNames` to a preset.
pub fn desktop_from_names(names: &str) -> Option<Desktop> {
    let tokens: Vec<String> = names
        .split(|c: char| c == ':' || c == ';' || c == ',' || c.is_whitespace())
        .filter(|t| !t.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    // Full desktops first, so "ubuntu:GNOME" or "KDE;wlroots"-style lists
    // resolve to the desktop rather than a component.
    let has = |names: &[&str]| tokens.iter().any(|t| names.contains(&t.as_str()));
    if has(&["gnome", "gnome-xorg", "gnome-wayland", "gnome-classic", "ubuntu", "ubuntu-xorg", "ubuntu-wayland"]) {
        Some(Desktop::Gnome)
    } else if has(&["kde", "plasma", "plasmawayland", "plasmax11", "plasma-wayland"]) {
        Some(Desktop::Kde)
    } else if has(&["labwc"]) {
        Some(Desktop::Labwc)
    } else if has(&["sway"]) {
        Some(Desktop::Sway)
    } else if has(&["weston"]) {
        Some(Desktop::Weston)
    } else {
        None
    }
}

/// The value of `key` in the `[Desktop Entry]`-style or ini `text`, ignoring
/// sections and comments.
fn ini_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().map(str::trim).filter(|l| !l.starts_with('#')).find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim()).filter(|v| !v.is_empty())
    })
}

/// A session name like `plasma` or `ubuntu.desktop`, resolved through its
/// session file's `DesktopNames` when there is one.
fn desktop_from_session_name(name: &str) -> Option<Desktop> {
    let name = name.trim().trim_end_matches(".desktop");
    if name.is_empty() || name.contains('/') {
        return None;
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    for dir in data_dirs.split(':').filter(|d| !d.is_empty()) {
        for kind in ["wayland-sessions", "xsessions"] {
            let path = PathBuf::from(dir).join(kind).join(format!("{name}.desktop"));
            if let Ok(text) = std::fs::read_to_string(&path)
                && let Some(d) = ini_value(&text, "DesktopNames").and_then(desktop_from_names)
            {
                return Some(d);
            }
        }
    }
    desktop_from_names(name)
}

struct LogindSession {
    id: String,
    desktop: String,
    remote: bool,
    active: bool,
}

/// The user's graphical (wayland or x11) logind sessions, local and active
/// ones first.
fn logind_sessions(conn: &Connection) -> zbus::Result<Vec<LogindSession>> {
    let uid = unsafe { libc::getuid() };
    let manager = Proxy::new(conn, "org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager")?;
    let list: Vec<(String, u32, String, String, OwnedObjectPath)> = manager.call("ListSessions", &())?;
    let mut out = Vec::new();
    for (id, owner, _, _, path) in list {
        if owner != uid {
            continue;
        }
        let s = Proxy::new(conn, "org.freedesktop.login1", path, "org.freedesktop.login1.Session")?;
        let ty: String = s.get_property("Type").unwrap_or_default();
        let class: String = s.get_property("Class").unwrap_or_default();
        if !matches!(ty.as_str(), "wayland" | "x11") || class != "user" {
            continue;
        }
        out.push(LogindSession {
            id,
            desktop: s.get_property("Desktop").unwrap_or_default(),
            remote: s.get_property("Remote").unwrap_or(false),
            active: s.get_property("Active").unwrap_or(false),
        });
    }
    out.sort_by_key(|s| (s.remote, !s.active));
    Ok(out)
}

/// The desktop of the user's oldest process in logind session `id` that
/// says which desktop it runs in. Some display managers (GDM) leave logind's
/// `Desktop` empty but set these variables for the session.
fn desktop_from_session_processes(id: &str) -> Option<Desktop> {
    let uid = unsafe { libc::getuid() };
    let mut best: Option<(u64, Desktop)> = None;
    for e in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        if e.metadata().map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        let Ok(environ) = std::fs::read(format!("/proc/{pid}/environ")) else { continue };
        let vars: HashMap<&[u8], &[u8]> = environ
            .split(|&b| b == 0)
            .filter_map(|kv| kv.iter().position(|&b| b == b'=').map(|i| (&kv[..i], &kv[i + 1..])))
            .collect();
        if vars.get(&b"XDG_SESSION_ID"[..]) != Some(&id.as_bytes()) {
            continue;
        }
        let names = [&b"XDG_CURRENT_DESKTOP"[..], b"XDG_SESSION_DESKTOP"]
            .iter()
            .filter_map(|k| vars.get(k))
            .filter_map(|v| std::str::from_utf8(v).ok())
            .find_map(desktop_from_names);
        let Some(desktop) = names else { continue };
        // Start time (field 22 of stat) orders processes by age.
        let start = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| s.rfind(')').and_then(|i| s[i + 1..].split_whitespace().nth(19)?.parse().ok()))
            .unwrap_or(u64::MAX);
        if best.is_none_or(|(t, _)| start < t) {
            best = Some((start, desktop));
        }
    }
    best.map(|(_, d)| d)
}

/// AccountsService's remembered session for this user (what the login
/// screen preselects).
fn accounts_service_session(conn: &Connection) -> zbus::Result<Option<Desktop>> {
    let uid = unsafe { libc::getuid() } as i64;
    let accounts = Proxy::new(conn, "org.freedesktop.Accounts", "/org/freedesktop/Accounts", "org.freedesktop.Accounts")?;
    let path: OwnedObjectPath = accounts.call("FindUserById", &(uid,))?;
    let user = Proxy::new(conn, "org.freedesktop.Accounts", path, "org.freedesktop.Accounts.User")?;
    for prop in ["Session", "XSession"] {
        let name: String = user.get_property(prop).unwrap_or_default();
        if let Some(d) = desktop_from_session_name(&name) {
            return Ok(Some(d));
        }
    }
    Ok(None)
}

/// The display manager's configured default session (GDM, LightDM).
fn display_manager_default() -> Option<Desktop> {
    [
        ("/etc/gdm3/custom.conf", "DefaultSession"),
        ("/etc/gdm/custom.conf", "DefaultSession"),
        ("/etc/lightdm/lightdm.conf", "user-session"),
    ]
    .iter()
    .find_map(|(file, key)| {
        let text = std::fs::read_to_string(file).ok()?;
        desktop_from_session_name(ini_value(&text, key)?)
    })
}

/// The user's own desktop, if anything on the machine says what it is, and
/// where that came from.
fn detect_user_desktop(installed: &dyn Fn(Desktop) -> bool) -> Option<(Desktop, String)> {
    let conn = Connection::system().ok();
    if let Some(conn) = &conn {
        for s in logind_sessions(conn).unwrap_or_default() {
            let found = desktop_from_names(&s.desktop)
                .map(|d| (d, format!("Desktop={} of your logind session {}", s.desktop, s.id)))
                .or_else(|| {
                    desktop_from_session_processes(&s.id)
                        .map(|d| (d, format!("XDG_CURRENT_DESKTOP of your logind session {}", s.id)))
                });
            if let Some((d, why)) = found
                && installed(d)
            {
                return Some((d, why));
            }
        }
        if let Ok(Some(d)) = accounts_service_session(conn)
            && installed(d)
        {
            return Some((d, "your AccountsService session".into()));
        }
    }
    display_manager_default()
        .filter(|&d| installed(d))
        .map(|d| (d, "the display manager's default session".into()))
}

/// The desktop to run when neither `--desktop` nor a command is given, and
/// why (for the log).
pub fn default_desktop() -> anyhow::Result<(Desktop, String)> {
    let installed = |d: Desktop| d.missing_program().is_none();
    let pin_path = crate::session::config_dir().map(|d| d.join("desktop"));
    let pin = pin_path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map_or(Pin::None, |t| parse_pin(&t));
    if let Pin::Explicit(d) = pin
        && installed(d)
    {
        return Ok((d, format!("desktop= in {}", pin_path.as_deref().unwrap_or(Path::new("")).display())));
    }
    if let Some(found) = detect_user_desktop(&installed) {
        return Ok(found);
    }
    if let Pin::Hint(d) = pin
        && installed(d)
    {
        return Ok((d, format!("the old installer's choice in {}", pin_path.as_deref().unwrap_or(Path::new("")).display())));
    }
    FALLBACK
        .into_iter()
        .find(|&d| installed(d))
        .map(|d| (d, "the first installed of kde, gnome, labwc, sway, weston".into()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no desktop installed (kde, gnome, labwc, sway or weston); install one, e.g. by \
                 rerunning: curl -fsSL https://raw.githubusercontent.com/alimohammed1624/waytty/main/install.sh | sh"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_formats() {
        assert_eq!(parse_pin("labwc\n"), Pin::Hint(Desktop::Labwc));
        assert_eq!(parse_pin("# chosen by the installer\ndesktop=sway\n"), Pin::Explicit(Desktop::Sway));
        assert_eq!(parse_pin("desktop = KDE"), Pin::Explicit(Desktop::Kde));
        assert_eq!(parse_pin("desktop=nonsense\nlabwc"), Pin::None);
        assert_eq!(parse_pin("# only a comment\n"), Pin::None);
        assert_eq!(parse_pin(""), Pin::None);
    }

    #[test]
    fn desktop_names() {
        assert_eq!(desktop_from_names("ubuntu:GNOME"), Some(Desktop::Gnome));
        assert_eq!(desktop_from_names("ubuntu"), Some(Desktop::Gnome));
        assert_eq!(desktop_from_names("KDE"), Some(Desktop::Kde));
        assert_eq!(desktop_from_names("sway;wlroots"), Some(Desktop::Sway));
        assert_eq!(desktop_from_names("labwc:wlroots"), Some(Desktop::Labwc));
        assert_eq!(desktop_from_names("COSMIC"), None);
        assert_eq!(desktop_from_names(""), None);
    }

    #[test]
    fn ini_lookup() {
        let t = "[Desktop Entry]\n# DesktopNames=KDE\nName=Ubuntu\nDesktopNames=ubuntu;GNOME\n";
        assert_eq!(ini_value(t, "DesktopNames"), Some("ubuntu;GNOME"));
        assert_eq!(ini_value("[daemon]\nDefaultSession=\n", "DefaultSession"), None);
    }
}
