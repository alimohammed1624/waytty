//! Bundled default configs for the window-manager presets (labwc, sway,
//! weston). Without a config of its own, labwc shows a black screen with a
//! menu nobody knows about. So when the user has no config for the WM,
//! waytty writes one to its state dir and points the WM at it: a coloured
//! background, a terminal started on login, and a short hint in that
//! terminal saying how to get around and how to quit.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::session::{Desktop, find_in_path, private_dir, state_dir};

const BACKGROUND: &str = "2e3440";

/// Terminals to autostart, best first, with the argument that precedes the
/// command to run. Single-instance terminals that hand windows to a server
/// on the session bus (gnome-terminal, ptyxis, kgx, xfce4-terminal) are left
/// out: over SSH that bus belongs to the user's real desktop, so the window
/// would open there.
const TERMINALS: &[(&str, &[&str])] = &[
    ("foot", &[]),
    ("alacritty", &["-e"]),
    ("kitty", &[]),
    ("wezterm", &["start", "--"]),
    ("konsole", &["-e"]),
    ("xterm", &["-e"]),
];

/// The WM arguments for a config of the user's own for `desktop`, looked up
/// the way the WM does with `config_home` as XDG_CONFIG_HOME, or None if
/// there is none. `home` is None for an isolated session: sway would
/// otherwise still find `~/.sway/config` and `~/.i3/config` in the real
/// home, so it gets the private config by path.
pub fn user_config(desktop: Desktop, config_home: &Path, home: Option<&Path>) -> Option<Vec<OsString>> {
    match desktop {
        Desktop::Labwc => config_home.join("labwc").is_dir().then(Vec::new),
        Desktop::Sway => {
            let mut candidates = vec![config_home.join("sway/config"), config_home.join("i3/config")];
            if let Some(home) = home {
                candidates = vec![home.join(".sway/config"), candidates[0].clone(), home.join(".i3/config"), candidates[1].clone()];
            }
            let found = candidates.into_iter().find(|p| p.exists())?;
            Some(vec!["-c".into(), found.into_os_string()])
        }
        Desktop::Weston => config_home.join("weston.ini").exists().then(Vec::new),
        Desktop::Kde | Desktop::Gnome => Some(Vec::new()),
    }
}

/// Quote `s` for sh.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The terminal to autostart, as a shell command running `script`, and as a
/// plain command for menus.
fn terminal(script: &Path) -> Option<(String, String)> {
    TERMINALS.iter().find(|(t, _)| find_in_path(t.as_ref()).is_some()).map(|(t, pre)| {
        let mut cmd = vec![t.to_string()];
        cmd.extend(pre.iter().map(|s| s.to_string()));
        cmd.push(sh_quote(&script.to_string_lossy()));
        (cmd.join(" "), t.to_string())
    })
}

/// Write the bundled config for `desktop` and return the WM's arguments to
/// use it. Logs what it chose through the returned note.
pub fn prepare(desktop: Desktop) -> anyhow::Result<(Vec<OsString>, String)> {
    let dir = state_dir()?.join("default-config").join(desktop.name());
    private_dir(&dir)?;
    let hint = match desktop {
        Desktop::Labwc => "Right-click the desktop for the menu (Terminal, Exit).",
        Desktop::Sway => "Super+Enter opens a terminal, Super+Shift+Q closes a window, Super+Shift+E exits sway.",
        Desktop::Weston => "The terminal icon in the top panel opens another terminal.",
        Desktop::Kde | Desktop::Gnome => unreachable!("full desktops have their own config"),
    };
    let welcome = dir.join("welcome.sh");
    write(
        &welcome,
        &format!(
            "#!/bin/sh\n\
             # Written by waytty: the hint shown in the first terminal.\n\
             cat <<'EOF'\n\n  waytty: {} with waytty's default config\n  {hint}\n  \
             Ctrl+Alt+Shift+Q quits waytty.\n\nEOF\n\
             exec \"${{SHELL:-/bin/sh}}\"\n",
            desktop.name()
        ),
        true,
    )?;
    let term = terminal(&welcome);
    let swaybg = find_in_path("swaybg".as_ref()).is_some();
    let mut note = match &term {
        Some((_, name)) => format!("waytty default config for {} in {} (terminal: {name}", desktop.name(), dir.display()),
        None => format!("waytty default config for {} in {} (no terminal found", desktop.name(), dir.display()),
    };
    match desktop {
        Desktop::Labwc => {
            note.push_str(if swaybg { ", background: swaybg)" } else { ", no swaybg for a background)" });
            write(
                &dir.join("rc.xml"),
                "<?xml version=\"1.0\"?>\n<!-- Written by waytty. A labwc config in the session's config dir replaces it. -->\n\
                 <labwc_config>\n  <core><decoration>server</decoration></core>\n  \
                 <placement><policy>center</policy></placement>\n</labwc_config>\n",
                false,
            )?;
            let terminal_item = term
                .as_ref()
                .map(|(_, t)| format!("    <item label=\"Terminal\"><action name=\"Execute\" command=\"{t}\"/></item>\n    <separator/>\n"))
                .unwrap_or_default();
            write(
                &dir.join("menu.xml"),
                &format!(
                    "<?xml version=\"1.0\"?>\n<openbox_menu>\n  <menu id=\"root-menu\" label=\"\">\n{terminal_item}    \
                     <item label=\"Reconfigure\"><action name=\"Reconfigure\"/></item>\n    \
                     <item label=\"Exit (quits waytty)\"><action name=\"Exit\"/></item>\n  </menu>\n</openbox_menu>\n"
                ),
                false,
            )?;
            let mut autostart = String::from("# Written by waytty.\n");
            if swaybg {
                autostart.push_str(&format!("swaybg -c '#{BACKGROUND}' >/dev/null 2>&1 &\n"));
            }
            if let Some((cmd, _)) = &term {
                autostart.push_str(&format!("{cmd} >/dev/null 2>&1 &\n"));
            }
            write(&dir.join("autostart"), &autostart, false)?;
            Ok((vec!["-C".into(), dir.into_os_string()], note))
        }
        Desktop::Sway => {
            note.push(')');
            let t = term.as_ref().map_or("foot", |(_, t)| t.as_str()).to_string();
            let mut conf = format!(
                "# Written by waytty. A sway config in the session's config dir replaces it.\n\
                 set $mod Mod4\n\
                 set $term {t}\n\
                 output * bg #{BACKGROUND} solid_color\n\
                 default_border pixel 2\n\
                 floating_modifier $mod normal\n\
                 bindsym $mod+Return exec $term\n\
                 bindsym $mod+Shift+q kill\n\
                 bindsym $mod+Shift+e exit\n\
                 bindsym $mod+Shift+c reload\n\
                 bindsym $mod+f fullscreen\n\
                 bindsym $mod+e layout toggle split\n\
                 bindsym $mod+Shift+space floating toggle\n"
            );
            for (key, dir_name) in [("Left", "left"), ("Down", "down"), ("Up", "up"), ("Right", "right")] {
                conf.push_str(&format!("bindsym $mod+{key} focus {dir_name}\nbindsym $mod+Shift+{key} move {dir_name}\n"));
            }
            for n in 1..=4 {
                conf.push_str(&format!(
                    "bindsym $mod+{n} workspace number {n}\nbindsym $mod+Shift+{n} move container to workspace number {n}\n"
                ));
            }
            conf.push_str(
                "bar {\n    position top\n    status_command while date +'%a %d %b %H:%M'; do sleep 30; done\n}\n",
            );
            if let Some((cmd, _)) = &term {
                conf.push_str(&format!("exec {cmd}\n"));
            }
            let path = dir.join("config");
            write(&path, &conf, false)?;
            Ok((vec!["-c".into(), path.into_os_string()], note))
        }
        Desktop::Weston => {
            note.push(')');
            let mut ini = format!(
                "# Written by waytty. A weston.ini in the session's config dir replaces it.\n\
                 [core]\nidle-time=0\n\n[shell]\nbackground-color=0xff{BACKGROUND}\npanel-position=top\nlocking=false\n"
            );
            if let Some((cmd, _)) = &term {
                // [autolaunch] takes a bare executable, so wrap the command.
                let launch = dir.join("autolaunch.sh");
                write(&launch, &format!("#!/bin/sh\nexec {cmd}\n"), true)?;
                ini.push_str(&format!("\n[autolaunch]\npath={}\n", launch.display()));
            }
            let path = dir.join("weston.ini");
            write(&path, &ini, false)?;
            let mut arg = OsString::from("--config=");
            arg.push(&path);
            Ok((vec![arg], note))
        }
        Desktop::Kde | Desktop::Gnome => unreachable!(),
    }
}

fn write(path: &PathBuf, text: &str, executable: bool) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
    let mode = if executable { 0o700 } else { 0o600 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting permissions on {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("/home/a b/x"), "'/home/a b/x'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn user_config_lookup() {
        let tmp = std::env::temp_dir().join(format!("waytty-wmdefault-test-{}", std::process::id()));
        let (cfg, home) = (tmp.join("cfg"), tmp.join("home"));
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        for d in [Desktop::Labwc, Desktop::Sway, Desktop::Weston] {
            assert!(user_config(d, &cfg, Some(&home)).is_none(), "{d:?}");
        }
        std::fs::create_dir_all(cfg.join("labwc")).unwrap();
        std::fs::create_dir_all(home.join(".sway")).unwrap();
        std::fs::write(home.join(".sway/config"), "").unwrap();
        std::fs::write(cfg.join("weston.ini"), "").unwrap();
        for d in [Desktop::Labwc, Desktop::Sway, Desktop::Weston] {
            assert!(user_config(d, &cfg, Some(&home)).is_some(), "{d:?}");
        }
        // Isolated: the real home's sway config is ignored...
        assert!(user_config(Desktop::Sway, &cfg, None).is_none());
        // ...and a private one is passed by path, ahead of the real home's.
        std::fs::create_dir_all(cfg.join("sway")).unwrap();
        std::fs::write(cfg.join("sway/config"), "").unwrap();
        let private = vec![OsString::from("-c"), cfg.join("sway/config").into_os_string()];
        assert_eq!(user_config(Desktop::Sway, &cfg, None), Some(private));
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
