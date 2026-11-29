# waytty

A Wayland compositor whose output is your terminal.

waytty draws every frame into the terminal you're sitting in, using the
[kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/).
Keyboard and mouse input come from the same terminal. SSH from kitty into a
headless Linux box, run `waytty` (or `waytty --desktop sway`, `kde` or
`gnome`), and you get a whole desktop inside the terminal window. It's a remote desktop without VNC: one SSH
connection, no extra ports, no client app.

![labwc with two foot windows running inside waytty inside kitty](docs/screenshots/05-click-to-focus.png)

Videos of the full flow (starting waytty, typing, the root menu, a second
window, click to focus, resize, quit):
[`docs/videos/waytty-demo.mp4`](docs/videos/waytty-demo.mp4) and, with
`--desktop labwc`, [`docs/videos/waytty-labwc-demo.mp4`](docs/videos/waytty-labwc-demo.mp4).
GNOME (overview, search, foot, a click, a resize, quit):
[`docs/videos/waytty-gnome-demo.mp4`](docs/videos/waytty-gnome-demo.mp4).

| sway (`--desktop sway`) | KDE Plasma 6.7 (`--desktop kde`) |
| --- | --- |
| ![sway with two foot windows inside waytty](docs/screenshots/desktop-sway.png) | ![KDE Plasma with foot inside waytty](docs/screenshots/desktop-kde.png) |

| GNOME 51 (`--desktop gnome`) |
| --- |
| ![GNOME Shell's overview with foot inside waytty](docs/screenshots/desktop-gnome.png) |

| Screenshot | What it shows |
| --- | --- |
| [01-desktop](docs/screenshots/01-desktop.png) | labwc desktop plus autostarted foot, drawn by waytty inside kitty |
| [02-typing](docs/screenshots/02-typing.png) | a command typed into foot and its output |
| [03-root-menu](docs/screenshots/03-root-menu.png) | labwc's root menu opened with a right click |
| [04-second-window](docs/screenshots/04-second-window.png) | a second foot started from that menu, with text typed into it |
| [05-click-to-focus](docs/screenshots/05-click-to-focus.png) | clicking the first window raised and focused it |
| [06-resized](docs/screenshots/06-resized.png) | kitty's window shrunk; the output followed |
| [07-quit-restored](docs/screenshots/07-quit-restored.png) | after Ctrl+Alt+Shift+Q: the shell prompt is back, terminal restored |
| [ssh-02-desktop](docs/screenshots/ssh-02-desktop.png), [ssh-03-typing](docs/screenshots/ssh-03-typing.png), [ssh-04-root-menu](docs/screenshots/ssh-04-root-menu.png), [ssh-07-resized](docs/screenshots/ssh-07-resized.png) | the same flow from a second verification run at 1600×1000 |
| [desktop-sway](docs/screenshots/desktop-sway.png) | `waytty --desktop sway --isolate`: two foot windows, sway's bar |
| [desktop-kde](docs/screenshots/desktop-kde.png) | `waytty --desktop kde --isolate`: Plasma 6.7 with its panel and foot |
| [desktop-gnome](docs/screenshots/desktop-gnome.png) | `waytty --desktop gnome` (isolated by default): GNOME Shell 51's overview after Super, with foot showing a command's output |

## Install

On the Linux machine you want the desktop of:

```sh
curl -fsSL https://raw.githubusercontent.com/alimohammed1624/waytty/main/install.sh | sh
```

Then, from kitty (or another terminal with the kitty graphics protocol),
usually over SSH:

```sh
waytty
```

That's it. Quit with <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>Shift</kbd>+<kbd>Q</kbd>.
waytty keeps itself up to date (see [Updates](#updates)), so you run the
installer once.

<details>
<summary>Details: what the installer does, options, platforms</summary>

The installer downloads the latest
[release](https://github.com/alimohammed1624/waytty/releases), checks its
sha256 and installs the binary to `~/.local/share/waytty/bin/waytty`, which
you own, so waytty can [update itself](#updates). The `waytty` command is a
symlink to it in `/usr/local/bin`, made with sudo if you aren't root (it says
why and asks first; the prompt reads from your terminal). If there's no sudo,
or you decline, the symlink goes to `~/.local/bin`, which it adds to `PATH`
in `~/.profile` (and `~/.bashrc`/`~/.zshrc` if you have them). Run it as the
user who will run waytty. Re-running it over an older install (0.1.2 and
earlier put a root-owned binary in `/usr/local/bin`) replaces that file with
the symlink.

If none of labwc, sway, KDE Plasma, GNOME or Weston is installed, it
installs labwc, foot and swaybg with apt, dnf, pacman or zypper (Weston where
labwc isn't packaged, such as Ubuntu 22.04 and Debian 12), and pins that
choice in `~/.config/waytty/desktop`. Without root or sudo it skips this and
says what to install. If a desktop is already installed it pins nothing
(unless you set `WAYTTY_DESKTOP`), and `waytty` picks your own desktop when
it starts; see [Which desktop plain `waytty` runs](#which-desktop-plain-waytty-runs).

| Variable | Effect |
| --- | --- |
| `WAYTTY_VERSION=v0.1.1` | Install that release instead of the latest |
| `WAYTTY_INSTALL_DIR=DIR` | Put the `waytty` symlink in `DIR` |
| `WAYTTY_DESKTOP=labwc\|sway\|kde\|gnome\|weston\|none` | Desktop to install if needed and pin for plain `waytty` (`kde` installs the Plasma workspace and KWin; `gnome` installs gnome-shell, PipeWire, WirePlumber, dconf and dbus) |
| `WAYTTY_NO_SUDO=1` | Never use sudo |

For example: `curl -fsSL ... | WAYTTY_DESKTOP=sway sh`.

| Platform | Status |
| --- | --- |
| Linux x86_64, glibc 2.34+ (Ubuntu 22.04+, Debian 12+, Fedora 35+, Arch) | prebuilt |
| Linux aarch64, glibc 2.34+ | prebuilt |
| Other Linux (musl, other CPUs) | [build from source](#build-from-source) |
| macOS, Windows, BSD | client only: SSH from kitty into a Linux box running waytty |

waytty is the server end: it runs on the Linux machine whose desktop you want.
Your local machine only needs a terminal with the kitty graphics protocol,
so a Mac works fine as the client. Running a Mac as the server is tracked in
[issue #1](https://github.com/alimohammed1624/waytty/issues/1).

The release binary needs only glibc. libxkbcommon and Pixman are linked in,
and a compiled US keymap is built in for machines without the XKB data files
(other `--xkb-layout`s need them: `xkb-data` or `xkeyboard-config`).
`--desktop gnome` also needs `libpipewire-0.3`, which the release binary
loads only when you use that desktop.

Any wlroots compositor should work as a desktop, through `waytty -- COMMAND`.
GNOME needs `gnome-shell` (tested with 51), `pipewire`, `wireplumber`,
`dconf` and `dbus-run-session`; see [GNOME](#gnome).

</details>

### Build from source

waytty is a Rust program built on [Smithay](https://github.com/Smithay/smithay).
It renders in software with Pixman, so it needs no GPU.

Build dependencies (Debian/Ubuntu names): `libwayland-dev`, `libxkbcommon-dev`,
`libpixman-1-dev`, `pkg-config` and a Rust toolchain (1.85 or newer).

```sh
cargo install --path .
# or
cargo build --release   # binary: target/release/waytty
```

Building also needs `libpipewire-0.3-dev` and `libspa-0.2-dev` (0.3.65 or
newer) and `clang` (for the PipeWire bindings used by `--desktop gnome`). A
source build links libpipewire and libxkbcommon directly; the release
binaries are built by
[`.github/scripts/build-release.sh`](.github/scripts/build-release.sh), which
replaces libpipewire with a lazy-loading stub and links libxkbcommon and
Pixman statically.

## Usage

On your machine, in kitty:

```sh
kitten ssh myserver      # plain `ssh` works too
waytty                   # or: waytty --desktop sway, waytty -- labwc
```

With no arguments waytty runs your own desktop (see
[below](#which-desktop-plain-waytty-runs)). waytty spawns the command with `WAYLAND_DISPLAY` pointing at itself and exits
when the command exits, with its exit status (128 + the signal if it was
killed). Stopped by a signal itself (SIGTERM, SIGHUP, SIGINT, SIGQUIT), waytty
exits with 128 + that signal: 143, 129, 130, 131 (further signals during its
teardown are ignored). If the terminal goes away, e.g. a dropped SSH
connection, it exits 129 as for SIGHUP. A panic exits with 101, whichever
thread panicked. Every session is [isolated](#isolation) from your
real one by default: it gets its own config, data, state and cache dirs, so
a nested desktop can't rewrite your real settings or start your autostart
apps. The command can be any Wayland client: `waytty -- foot`
gives you one fullscreen foot window and no desktop.

For wlroots compositors, waytty sets `WLR_BACKENDS=wayland`,
`WLR_RENDERER=pixman` and `WLR_NO_HARDWARE_CURSORS=1` unless you already set
them (opt out with `--no-wlr-env`). It also unsets `DISPLAY`. The child's
stdout and stderr go to the log file, never to your terminal.

### Which desktop plain `waytty` runs

Without `--desktop` or a command, waytty runs the first of these that is
installed (the log says which one it picked and why):

1. **A pin:** a `desktop=NAME` line in `~/.config/waytty/desktop`
   (`$XDG_CONFIG_HOME/waytty/desktop`). The installer writes one only when it
   installed that desktop itself or you set `WAYTTY_DESKTOP`. Write one
   yourself to choose, e.g. `echo desktop=sway > ~/.config/waytty/desktop`;
   delete it to go back to automatic.
2. **Your own desktop:** the desktop of your graphical login sessions
   (logind's `Desktop`, else `XDG_CURRENT_DESKTOP` of your processes in that
   session; local sessions first), then the session AccountsService
   remembers for you, then the display manager's default session (GDM's
   `DefaultSession`, LightDM's `user-session`). So on a machine where you
   use Plasma or GNOME, you get Plasma or GNOME.
3. **An old pin:** a bare `NAME` in that file, as waytty 0.1.1's installer
   wrote it whenever any desktop was installed, is only a hint now.
4. **Full desktops before window managers:** kde, gnome, labwc, sway,
   weston.

### Desktops

`--desktop NAME` is shorthand for the right command and environment.
`waytty -- <command>` keeps working for anything else.

| Preset | Runs | Notes |
| --- | --- | --- |
| `labwc` | `labwc` | Stacking wlroots compositor. Right-click the desktop for its menu. |
| `sway` | `sway` | Tiling wlroots compositor. |
| `kde` | `dbus-run-session -- startplasma-wayland` | KDE Plasma 6 (tested with 6.7 and 6.8). KWin 6.8+ needs a GPU render node; see below. |
| `gnome` | `dbus-run-session` with `pipewire`, `wireplumber` and `gnome-shell --headless` | GNOME Shell, viewed through its remote-desktop API rather than nested. See [GNOME](#gnome). |
| `weston` | `weston --use-pixman` | Weston's desktop shell; its panel has a terminal launcher. The installer's fallback where labwc isn't packaged. |

labwc, sway and Weston use a config in the isolated config dir if you put
one there (e.g. `~/.local/state/waytty/isolate/sway/config/sway/config`; with
`--no-isolate`, your own `~/.config/labwc/`, `~/.config/sway/config` or
`~/.sway/config`, `~/.config/weston.ini`). Otherwise waytty writes a default config to
`~/.local/state/waytty/default-config/<name>/` and starts the WM with it, so
you never get a bare black screen: a coloured background (labwc uses
`swaybg` for it, if installed), a terminal on startup (foot, else
alacritty, kitty, wezterm, konsole or xterm) showing a short hint about the
WM's menu or keys and <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>Shift</kbd>+<kbd>Q</kbd>,
and for labwc a right-click menu with Terminal and Exit.

For `kde`, Plasma normally hands the session to the systemd user manager,
which over SSH is usually missing or shared with the machine's own session
(whose `plasma-workspace.target` is already running if you're logged in
locally). waytty starts it with `[General][$i] systemdBoot=false` instead, so
every Plasma process is waytty's descendant, isolated or not. The
setting comes from a private `startkderc` in `~/.local/state/waytty/kde-xdg/`,
placed in front of `XDG_CONFIG_DIRS`, so your own `~/.config` is not changed;
`[$i]` locks it so a `systemdBoot` in your own `startkderc` can't override it.
The same directory holds a `baloofilerc` default that turns file indexing
off, so Baloo doesn't index your whole home again for the nested session.

The nested Plasma has **no lock screen and no polkit agent**, isolated or
not. KWin's screen locker ignores waytty's logind detachment (see
[GNOME](#gnome)): it follows the SSH login's session, or your real graphical
session when waytty runs outside any session, so the nested desktop came up
locked whenever that session was locked, and set that session's lock state
itself. Its unlock prompt and Plasma's polkit dialogs (the network applet asks
for one at startup) check your password through PAM on the real machine,
where mistyped passwords count towards `pam_faillock`'s lockout of your
account. So waytty starts KWin with `--no-lockscreen` (through a
`kwin_wayland_wrapper` shim in `~/.local/state/waytty/kde-bin/`, put first in
the session's `PATH`, because `plasma_session` starts KWin with fixed
arguments), and `kde-xdg/autostart/` hides the polkit agent's autostart
entry. Actions that need a password are then refused at once.

KWin needs three globals from its host, which waytty provides:
`wp_single_pixel_buffer_manager_v1`, keyboard shortcuts inhibit (always
granted) and `xdg_toplevel_icon`.

KWin 6.8 removed its software (QPainter) renderer. Nested, it now composites
only with OpenGL, and only if the host offers `linux-dmabuf` naming a GPU
render node; otherwise it quits ("The used windowing system requires
compositing") and the screen stays black. So for `kde` with KWin 6.8+, waytty
offers `linux-dmabuf` with linear buffers on the first `/dev/dri/renderD*`
node you can open, and reads KWin's frames with the CPU (straight from the
buffer, with streaming loads; see [How it works](#how-it-works)). KWin 6.7
and older
keep their software renderer and aren't offered dmabuf (offered it, KWin 6.7
switches to OpenGL, which came out black on a virtio-gpu VM). Without a
usable render node (a VM without a GPU, say), KWin 6.8+ can't run nested;
the log says so.

KWin 6.8 draws its output into a subsurface of its window, above a
single-pixel background that it re-commits (damaging the whole output) on most
updates. waytty reads that subsurface directly with its own, accurate damage,
and diffs every frame against what the terminal shows, so a typed character
costs well under 1 KB at any window size.

**Plasma's Sleep, Restart and Shut Down act on the real machine**, like on a
local login. On a remote box that is normally what you want; just know that
"Shut Down" in the nested Plasma powers off the server.

### GNOME

GNOME Shell can't be nested in waytty: it has no nested mode, and its
`--devkit` viewer needs dmabuf, which waytty's wl_shm-only compositor doesn't
offer. So `--desktop gnome` doesn't host GNOME; it runs it headless and acts
as a viewer, much like gnome-remote-desktop does:

1. The child is a private `dbus-run-session` that starts PipeWire,
   WirePlumber and `gnome-shell --headless --wayland --no-x11`, with its own
   `XDG_RUNTIME_DIR` (`$XDG_RUNTIME_DIR/waytty-session-<pid>/`). No
   gnome-session is involved. The private bus address comes back to waytty
   on a pipe. waytty uses your own session bus only to put the session in
   a scope of your systemd user manager (see [Stopping](#stopping)).
2. waytty creates an `org.gnome.Mutter.RemoteDesktop` session with a linked
   ScreenCast `RecordVirtual` stream: a virtual monitor the size of the
   terminal. Frames arrive over PipeWire as shared-memory BGRx buffers (no
   GPU needed on waytty's side) and go through the same kitty encoder, frame
   acks and backpressure as everything else. PipeWire's damage metadata says
   which regions changed; waytty diffs 32 px tiles inside them to send only
   what really changed.
3. Keys go to `NotifyKeyboardKeycode` as evdev keycodes, so GNOME's own
   keymap and modifier handling apply. The keymap is set from `--xkb-layout`,
   `--xkb-variant` and `--xkb-options` (default `us`). The mouse goes to the
   absolute pointer, button and discrete scroll calls.
4. When the terminal is resized, waytty renegotiates the stream size and
   Mutter resizes the virtual monitor to match (after 250 ms without further
   resizes).

GNOME takes a few seconds to start; waytty shows "starting GNOME..." until
the first frame. The GNOME cursor is not drawn into the frames: your
terminal's own mouse pointer is the cursor, so it moves without a round trip.

**Protecting your real session.** Like every session, GNOME runs
[isolated](#isolation) by default, because a second GNOME Shell on your real
config shares dconf, GNOME Online Accounts, Evolution, Tracker and keyring
data with your desktop.

`--no-isolate` opts out: the nested GNOME then uses your real XDG dirs, so
you get your own extensions, wallpaper, keymap and settings, and anything
the nested session changes (settings, the Alt+F2 history, recent files, file
metadata) lands in your real profile, written concurrently with your own
session if one is running. The protections below still apply in both modes.

* A private dconf profile (`~/.local/state/waytty/gnome-dconf/`) puts a
  compiled waytty database below the user database (the isolated one, or
  your real one with `--no-isolate`). It disables and locks the lock screen,
  screen blanking, idle, the suspend/power-button actions, log out and user
  switching, so the nested session can neither use nor change them. Super+L
  doesn't lock. When isolated it also sets defaults you may change: the
  keymap from `--xkb-*`, no animations and no welcome dialog.
* logind: with `XDG_SESSION_ID` unset, GNOME Shell asks logind for "its"
  session, and a process outside any session (an SSH command, or anything
  under the systemd user manager) gets the user's *graphical* session. The
  nested shell would then set that session's `LockedHint`, take its sleep
  inhibitor and follow its Lock/Unlock signals. waytty sets
  `XDG_SESSION_ID` to an id logind rejects (for every desktop, isolated or
  not), so the nested shell has no logind session at all (it logs one
  "Could not get proxy for session" error and carries on).
* No polkit or network agent: GNOME Shell runs in a session mode of
  waytty's (`--mode=waytty`, from `~/.local/state/waytty/gnome-data/`, put
  first in `XDG_DATA_DIRS`): the user mode without those two components. A
  polkit password dialog in the nested shell checks your password through
  PAM on the real machine (mistypes count towards `pam_faillock`'s lockout),
  and the network agent would store Wi-Fi secrets in the machine's
  connections. Actions that need a password are refused at once.
* Power off, restart and suspend in the nested shell go through
  gnome-session, which isn't running, so they are unavailable. PipeWire and
  WirePlumber always run with waytty's own config and state dirs
  (`~/.local/state/waytty/gnome-pipewire/`), never your audio setup, and
  WirePlumber's ALSA, Bluetooth and camera monitors are disabled, so the
  nested session has no sound and never touches the machine's devices.
* GDM: GNOME Shell always calls GDM's `RegisterSession` and
  `RegisterDisplay` on the system bus (there is no option to skip them). In
  testing both returned without error, GDM's journal had no entries for
  them and the real session's logind state was unchanged. Avoiding them
  would mean cutting the nested shell off the system bus, which also breaks
  NetworkManager, UPower and logind queries, so waytty leaves them alone.

On exit waytty stops the remote-desktop session, stops the whole process
group (gnome-shell, PipeWire, WirePlumber, dbus-daemon and the ~25 services
it activated: portals, gvfs, Evolution, GOA, the keyring...), unmounts the
`doc` and `gvfs` FUSE mounts that portals and gvfs leave in the runtime dir,
and removes the dir.

### Isolation

Every session is isolated by default: plain `waytty`, any `--desktop` and
`waytty -- <command>`. A nested desktop on your real config rewrites it (a
nested Plasma once damaged a live Plasma session on another machine that
way), starts your autostart apps and shares app data with your own session.
Isolated, the nested session gets:

* Its own `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME` and
  `XDG_CACHE_HOME` under `~/.local/state/waytty/isolate/<name>/` (`<name>`
  is the preset, or the command's name). They persist between runs, so
  settings made inside the nested desktop are kept. Put a config there to
  customise it, e.g. `isolate/sway/config/sway/config`. Nothing nested writes
  to your real `~/.config`, `~/.local/share`, `~/.local/state` or `~/.cache`,
  and your own autostart entries (`~/.config/autostart`, Plasma's env
  scripts, your WM's autostart) don't run. System-wide ones in
  `/etc/xdg/autostart` still do.
* Its own D-Bus session bus (`dbus-run-session`), so D-Bus-activated
  services (dconf, portals, gvfs, keyring, terminals' servers) run inside
  the isolated session, never in your real one.
* Its own runtime dir, `$XDG_RUNTIME_DIR/waytty-session-<pid>/` (removed on
  exit; after a SIGKILL, by the next waytty to start), so it can't reach your real session's bus, PipeWire and PulseAudio
  sockets, keyring or systemd user manager. Nested sessions have no sound.
* No logind session (see [GNOME](#gnome)), so it can't lock your real
  session, set its idle state or take its sleep inhibitors.
* No password or authentication dialogs. Isolated Plasma has KWallet turned
  off, so the Secret Service (and the portal's secret API) isn't available
  in it: apps that keep passwords there can't store or read them, and
  nothing prompts for a wallet password. That is deliberate. Plasma's
  polkit agent and lock screen are off in every mode (see
  [Desktops](#desktops)).
* Mesa's shader cache turned off: programs with file capabilities, such as
  `kwin_wayland` (`cap_sys_nice`), ignore `XDG_CACHE_HOME` and would
  otherwise write it to your real `~/.cache`.
* Private Desktop, Templates and Public folders under
  `isolate/<name>/user-dirs/`, through a `user-dirs.dirs` in the isolated
  config dir (rewritten on every start), so a nested Plasma doesn't put its
  files in your real `~/Desktop`. Documents, Downloads, Music, Pictures and
  Videos stay your real ones (from your `user-dirs.dirs`, else the
  defaults). The `XDG_*_DIR` variables are set to match.
* No background work on your real files, where it is cheap to turn off.
  GNOME's overview search runs no external search providers (they are apps
  started for each search; Seahorse's runs gpg, which creates `~/.gnupg`), so
  it finds apps and settings only, and Tracker's indexer is set to index
  nothing. Plasma doesn't start Tracker's indexer (`localsearch`), Baloo
  doesn't index (see [Desktops](#desktops)) and KWallet is off, so nothing
  asks for a new wallet password. Services such as Evolution Data Server,
  GNOME Online Accounts and GNOME Keyring still start, with the private XDG
  dirs. These are defaults in waytty's dconf database and in
  `~/.local/state/waytty/kde-xdg-isolate/`; change them inside the nested
  session if you want them.

Not isolated:

* **`$HOME` and the rest of your home directory.** `$HOME` stays your real
  home, so your shell, dotfiles, SSH keys and personal folders work inside
  the nested session. Apps run as you: they can read and write your files,
  your shell writes its history (`~/.zsh_history`, `~/.bash_history`) and
  uses `~/.ssh` and `~/.gnupg` as usual, and apps that hard-code paths under
  `~` instead of using the XDG dirs can still write there.
* **One scope in your systemd user manager.** waytty itself (not the
  nested session) asks your user manager for a transient scope holding the
  session, so it can stop every process on exit (see [Stopping](#stopping)).
  The session itself can't reach the user manager.
* **The system bus and the machine.** NetworkManager, UPower, udisks and
  polkit are the machine's own. **Plasma's Sleep, Restart and Shut Down act
  on the real machine.**

`--no-isolate` is the opt-out. It shares your real XDG dirs, session bus and
runtime dir with the nested session, and waytty prints a warning before
starting it. Use it only if you want the nested desktop to use, and change,
your real settings. `--isolate` is still accepted and does nothing (it is
the default).

### Updates

On start, a release build of waytty checks GitHub for a newer release:
at most once an hour (the answer is cached in
`~/.local/state/waytty/update-check`), with a 1-second limit, and before it
touches the terminal. If there is one, it downloads the tarball for your
machine, checks it against its `.sha256`, checks that the new binary runs,
replaces its own binary (written next to it, then renamed over it) and
restarts itself with the same arguments, printing one line such as
`waytty: updated 0.1.3 → 0.1.4`. When offline, or on any error, it starts
normally and says nothing (the log has a note).

If the binary isn't writable by you (an install by waytty 0.1.2's installer
or older, which put a root-owned binary in `/usr/local/bin`), waytty prints
one line asking you to re-run the installer once, and starts normally.

Turn updates off with `--no-update` or `WAYTTY_NO_UPDATE=1`. Builds from
source never update themselves.

### Stopping

On exit, waytty stops the child's whole session, not only the direct child.
The child starts in a cgroup of its own, before it runs anything: a
transient scope of your systemd user manager (`waytty-<pid>-<n>.scope`, as
`systemd-run --user --scope` makes), or, without a reachable user manager, a
new cgroup under waytty's own if that one is delegated to you (marked with
systemd's `user.delegate`), removed after teardown; one a killed waytty
left behind (`waytty-session-<pid>`, empty, its waytty gone) is removed by
the next start, with `rmdir` only. Every process
the session starts lands there, including daemons that detach (`setsid`,
double forks, D-Bus-activated services, portals, `kded`). On exit they get
SIGTERM, then SIGKILL through `cgroup.kill` after 3 seconds; the cgroup's
files are opened at startup, so this works even when waytty is out of file
descriptors or panicking. A Plasma session leaves about 40 such processes;
none survive.

To create the scope, waytty itself calls the user manager over the session
bus in its own environment (`DBUS_SESSION_BUS_ADDRESS`, else
`$XDG_RUNTIME_DIR/bus`). That is the only thing it asks of your real
session: an isolated session never gets that bus address (with
`--no-isolate` it shares your bus anyway), and the scope only holds the
session's processes (systemd removes it when they are gone).

Without a cgroup (no systemd user manager, as over SSH without
`pam_systemd`), waytty falls back to finding the session through `/proc`:
the child runs in its own process group, its first process (the watchdog,
below) is a child subreaper, so detached daemons stay its descendants
(found through their parents alone, even ones that are non-dumpable or
cleared their environment), and anything carrying the
`WAYTTY_SESSION` variable waytty sets for the child counts too. The process
group is signalled even if `/proc` can't be read, and a scan that fails or
is cut short counts as "unknown", never as "nothing left". Only this
fallback can miss a daemon: one that left both the process group and
waytty's process tree while `/proc` can't be read.

If waytty itself is killed (SIGKILL, say), at any point up to the end of
its teardown, the session's first process still stops the session: a small
watchdog (waytty itself, in the session's cgroup and process group) that
started the real command and holds one end of a socket pair with waytty.
It reports the command's exit status to waytty but never exits on its own:
it waits for waytty's end to close, which waytty does only after its own
teardown, or by dying. Then it always kills the whole cgroup, itself
included (without a cgroup: its process group, its descendants and
everything carrying `WAYTTY_SESSION`).

The watchdog alone unmounts the FUSE filesystems in the session's private
runtime dir, so its unmount helpers run inside the session (its cgroup and
process group) and never outlive it, even if waytty dies mid-unmount. On a
normal exit waytty asks it to, once everything else is stopped; it kills
whatever is left but itself, lazily unmounts, each unmount helper getting
2 seconds and all of them 5 (a stuck one is killed and the next one
tried), looks again and answers: all unmounted, some still mounted, or
mount points unknown. Unless the answer was "all unmounted" (or waytty
died, or panicked), it tries again when waytty's end closes, before the
final kill: a stalled helper never keeps the session alive.
If the watchdog is gone (killed) or doesn't answer in time (stopped, say),
waytty kills the whole session itself, the watchdog included. Unless the
watchdog answered "all unmounted", waytty then looks once the session is
gone, whatever became of the watchdog (it may have died during its last
unmount; a panic never waits for its answer), and runs the same bounded
unmount on whatever FUSE filesystem is still there. Those helpers are
waytty's, outside the session: one could only outlive it if waytty died
during that unmount too (see [Caveats](#caveats)).
It checks what it is given first:
the runtime dir must be waytty's own `waytty-session-<pid>` (or the private
`XDG_RUNTIME_DIR` waytty made; ours, 0700, not a symlink) and the cgroup
exactly the one waytty made for it, or it leaves them alone.

A panic runs the same teardown before waytty exits (the watchdog
unmounts, then waytty unmounts whatever is left), then removes the private
runtime dirs waytty made. Removal never
crosses into another filesystem: whatever is still mounted there stays,
with the dirs holding it. If `/proc/self/mountinfo` can't be read, nothing
in them is deleted.

The session's runtime dir holds a lock file, `.waytty.lock`, locked
(`flock`) by waytty and its watchdog for as long as either lives. The next
waytty to start removes dirs whose lock is free (left by a SIGKILL), through
file descriptors, without following symlinks or crossing mounts. If both
the watchdog and waytty failed to unmount, FUSE filesystems may still be
mounted in such a dir: the next waytty finds them in
`/proc/self/mountinfo` by the path the dir's verified file descriptor
resolves to (only FUSE ones, and only ours), unmounts them with the same
bounded helpers, through that file descriptor (`/proc/self/fd/N/NAME`, the
dir holding the mount point opened one name at a time without following
symlinks), and looks again. Only if nothing at all is mounted there any
more is the dir removed; otherwise it stays whole, logged, for the next
start. A live session's dir (its lock held) is never touched. A dir without a lock file
(from an older waytty) goes once the waytty its name names is gone. Isolated sessions run
with `GVFS_DISABLE_FUSE=1`, so gvfs mounts nothing there. A runtime dir is only removed while it is still
the one waytty created. The private `XDG_RUNTIME_DIR` waytty makes when none
is set, if it holds the session's own runtime dir, loses only what waytty put
there and is then removed only if empty.

### Keybindings

| Keys | Action |
| --- | --- |
| <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>Shift</kbd>+<kbd>Q</kbd> | Quit waytty and stop the child |

Every other key that reaches waytty goes to the focused Wayland client.
kitty's own shortcuts, such as <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>T</kbd>,
are handled by kitty first and never reach waytty.

### Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--graphics auto\|kitty` | `auto` | `auto` probes the terminal and refuses to start without kitty graphics. `kitty` skips the check. |
| `--max-fps N` | `60` | Upper bound on frames sent to the terminal |
| `--frames-in-flight N` | `2` | Frames that may be on their way to the terminal at once (1 = wait for each frame's answer) |
| `--scale F` | `1` | Render at this fraction (0.25–1) of the terminal's pixel size; the terminal scales the image up. Try `0.5` for a big window on a slow link |
| `--zlib-level N` | `1` | zlib level for pixel data (0–9) |
| `--xkb-layout`, `--xkb-variant`, `--xkb-options` | `us` | Keymap presented to clients, or GNOME's input source (see Caveats) |
| `--desktop labwc\|sway\|kde\|gnome\|weston` | see [Install](#install) | Run a desktop preset instead of a command (see Desktops) |
| `--isolate` | on | Accepted for compatibility; isolation is the default (see [Isolation](#isolation)) |
| `--no-isolate` | off | Share your real XDG config/data/state/cache dirs, session bus and runtime dir with the nested session; prints a warning |
| `--no-update` | off | Don't check for or install a newer release on start (also `WAYTTY_NO_UPDATE=1`; see [Updates](#updates)) |
| `--log FILE` | `$XDG_RUNTIME_DIR/waytty-<pid>.log` | Log for waytty, its stderr and the child's output; created with mode 0600 and never through a symlink |
| `--probe-timeout MS` | `3000` | How long to wait for the terminal's answers at startup |
| `--no-wlr-env` | off | Don't set the `WLR_*` defaults for the child |

Set `WAYTTY_LOG=debug` (a `tracing` filter) for per-frame logging. Key
events are never logged with their contents.

Set `WAYTTY_PROFILE=1` to log timings (target `waytty::profile`): startup
phases (update check, terminal probe, child start, first commit, first frame
queued, flushed and answered); for every frame the damaged, diffed and sent
pixels, render (including buffer reads), diff, conversion, zlib and base64
times, bytes, write calls and how often the terminal pushed back, and the
flush and answer times; for key presses and pointer input, the time to the
client's commit, to the frame being flushed and to the terminal's answer;
and for each new client dmabuf its format, modifier and CPU read speed.

If `XDG_RUNTIME_DIR` is unset (e.g. sshd without PAM), waytty creates a
private 0700 directory in `/tmp` for its socket, removes it on exit, and puts
the default log in `~/.local/state/waytty/` instead. That directory is
locked while the session runs, like a session's private runtime dir: after
a SIGKILL, the next waytty removes it once its lock is free, with the same
care (ours, 0700, not a symlink, never crossing a mount, unmounting stale
FUSE filesystems in it first as above, nothing at all if the mount points
are unknown).

## How it works

```
 your machine                          remote box
┌─────────────┐   ssh (one stream)   ┌───────────────────────────────────────┐
│   kitty     │◀──── kitty graphics ─│ waytty ── Smithay compositor          │
│             │───── keys / mouse ──▶│   ▲  wl_shm buffers, Pixman renderer  │
└─────────────┘                      │   │                                   │
                                     │ labwc (WLR_BACKENDS=wayland) ── foot  │
                                     └───────────────────────────────────────┘
```

* **Output.** The output's size is the terminal's text area in pixels:
  `TIOCGWINSZ` `ws_xpixel`/`ws_ypixel`, or the `CSI 14 t` / `CSI 16 t` replies
  if the kernel doesn't know. No rows are reserved. On `SIGWINCH` the output
  mode changes and every window is reconfigured. The signals waytty handles
  are blocked before any thread starts: a thread that doesn't block them
  (zbus, used to look up your desktop with logind, starts some) would receive
  `SIGWINCH` instead of waytty's event loop, and the desktop wouldn't follow
  the terminal's size.
* **Probing.** At startup waytty sends a kitty graphics query (`a=q`), a kitty
  keyboard query, the two pixel-size queries and then DA1. Every terminal
  answers DA1, so its reply ends the wait. waytty never trusts environment
  variables for this, because over SSH they say little about the terminal on
  the other end.
* **Rendering.** Smithay renders the window stack with Pixman into an
  offscreen XRGB buffer. Its damage tracker reports which rectangles changed.
  When the whole output is one dmabuf window (a nested KWin 6.8+: the
  topmost surface with a buffer in the only window's tree is an output-sized
  dmabuf), waytty skips Pixman and copies the damaged rectangles straight out
  of the buffer with SSE4.1 streaming loads: GPU buffers are mapped
  write-combined, and plain loads read them at about 46 MB/s on an AMD Strix
  Halo against 1.4 GB/s streamed. Each rectangle is read again on the next
  frame, in case the GPU was still drawing it (some VMs' GPUs attach no
  fence to the buffer); the log says when this direct path is on or off, and
  why.
* **Diffing.** waytty keeps a copy of what the terminal shows and compares
  every damaged rectangle with it in 32 px tiles; only tiles that really
  changed are sent. KWin with OpenGL reports the whole output as damaged on
  every frame, so without this a typed character cost a full frame.
* **Encoding.** The screen is a grid of tile images of about 320×300 pixels,
  each a whole number of cells, sent once (`a=T`) and placed at their cells
  without moving the cursor. After that, only damaged rectangles are sent, as
  edits to the root frame of the tiles they touch (`a=f,r=1,X=1`), or a tile
  is sent again whole when most of it changed. Tiles because kitty's cost for
  a frame edit grows with the size of the image edited, not of the edit: on a
  2560×1424 image each edit took 4–7 ms, so a large update (hundreds of
  edits) took seconds; on a tile it takes 0.2–0.3 ms. Pixels are raw RGB
  (`f=24`), zlib-compressed (`o=z`), base64-encoded, with `q=2` to suppress
  replies. Each update is wrapped in synchronized output (mode 2026). The
  tiles follow the cell size from `CSI 16 t`, asked again on every resize.
  * kitty 0.48 mishandles frame edits split into several chunks (`m=1`): it
    replaces the whole image with the patch and stretches it over the
    placement. So waytty sends every frame edit as one chunk of at most 4096
    base64 bytes, and splits larger rectangles into bands until each band fits.
    The full-frame `a=T` transmit is chunked normally.
  * Large updates are compressed in horizontal stripes on several threads.
  * With `--scale` below 1 the screen is one image, placed over the whole
    text area (`c=`, `r=`), so the terminal scales it up.
* **Backpressure.** waytty writes through its own non-blocking file
  description of `/dev/tty`. Each frame ends with a tiny kitty graphics query
  whose image id carries a frame sequence number, which the terminal echoes
  back once it has processed the frame. Up to `--frames-in-flight` frames
  (default 2) may be unanswered at once, as long as they add up to less than
  256 KB: small updates such as typing overlap the round trip, big ones wait
  for the terminal. Meanwhile damage keeps accumulating and goes out as one
  update. If no answer arrives within 3 s, waytty moves on; the tag means a
  late answer is recognised as stale instead of acking a later frame.
  `wl_surface.frame` callbacks and presentation-time feedback are released
  when there is room for another frame. Input is read the whole time, and
  `--max-fps` (default 60) caps the rate. An idle desktop sends nothing at
  all.
* **Input.** The terminal is in raw mode. waytty enables the kitty keyboard
  protocol (disambiguate, event types, alternate keys, all keys as escape
  codes), SGR-pixel mouse reporting (1016 + 1003 + 1006) and focus events
  (1004). Keys become evdev keycodes on a `us` xkb keymap; modifier keys are
  real key events, so xkb tracks the modifier state. The terminal's own key
  repeat drives repeats, and client-side repeat is disabled, so a slow link
  can't cause runaway repeats. Losing focus releases every held key. Mouse
  coordinates are output pixels.
  * With the kitty keyboard protocol every key is an escape sequence, so a
    lone ESC byte is never treated as the Escape key, however slow the link.
    In legacy mode, a lone ESC (or `ESC` plus one byte, i.e. Alt+key) becomes
    a key after 50 ms with nothing following; a longer partial sequence waits
    1 s and is then dropped rather than typed. Alt+`[`, `P`, `]`, `_`, `O`
    never start a string sequence that swallows input, and string sequences
    are capped at 4 KB and cancelled by the next ESC.
* **Window policy.** Every toplevel fills the output, with the maximized and
  tiled states set and server-side decorations (of which waytty draws none).
  The newest window goes on top and gets focus; clicking a window raises and
  focuses it. xdg popups and popup grabs work.
* **Globals.** `wl_compositor`, `wl_subcompositor`, `wl_shm`, `xdg_wm_base`,
  `zxdg_decoration_manager_v1`, `wl_seat`, `wl_output` + `zxdg_output_manager_v1`,
  `wl_data_device_manager`, primary selection, `wp_viewporter`,
  `wp_presentation`, relative pointer, pointer constraints, pointer gestures,
  cursor-shape, single-pixel buffers, keyboard shortcuts inhibit and
  toplevel icons. That covers what wlroots' and KWin's wayland backends
  require and most of what they optionally use.
* **Nested-wlroots details.** wlroots' wayland backend ignores the size in the
  first configure, so waytty configures a window again once it maps at the
  wrong size. Relative motion is sent before the absolute position; the
  opposite order makes the nested cursor overshoot.
* **Cleanup.** The terminal is restored on every exit path: normal exit,
  child exit, errors (including startup errors after raw mode), panics and
  SIGINT/SIGTERM/SIGHUP/SIGQUIT. The signals are blocked before raw mode is
  entered, so even one that arrives during the startup probe is handled. The
  restore uses its own duplicate of the terminal fd. It first closes an
  escape sequence cut off mid-write (`ESC \`) and any open chunked image
  transfer (an empty final chunk), then undoes raw mode, resets every mode
  and deletes the image. At exit waytty also waits briefly for the last
  frame's answer, so it isn't left for your shell to read.
* **stderr.** After startup, waytty's own stderr points at the log, so stray
  library output (e.g. `WAYLAND_DEBUG`) can't land inside graphics escapes.
  The child's stdout and stderr also go to the log; stdin is `/dev/null`.

For `--desktop gnome` the right-hand side is different: waytty is a
remote-desktop client of a headless GNOME Shell (see [GNOME](#gnome)). Both
are a `Guest` (a frame source and input sink) behind the same terminal
backend, input translation and event loop.

Source layout: `src/kitty.rs` (encoder), `src/parser.rs` (terminal input
parser), `src/keymap.rs`, `src/tty.rs` (raw mode, probing, restore),
`src/writer.rs` (bounded non-blocking writer), `src/backend.rs` (encoding
and pacing frames), `src/guest.rs` (the `Guest` trait and the event loop),
`src/input.rs` (terminal input to evdev keys and mouse reports),
`src/compositor.rs` (the Smithay guest: rendering and seat input),
`src/handlers.rs` (protocols and window policy), `src/gnome.rs` (the GNOME
guest: session setup, D-Bus, PipeWire), `src/session.rs` (desktop presets,
isolation, runtime dir, log, stopping the session), `src/state.rs` and
`src/main.rs`.

## Measured throughput

Measured with kitty 0.48.2 on a 1593×972 px output, with labwc and foot, on
loopback, using the per-frame byte counts from `WAYTTY_LOG=debug`:

| Situation | Bytes written |
| --- | --- |
| Idle desktop | 0 (no frames at all; 0 CPU ticks in 5 s) |
| Full frame (labwc desktop with one or two foot windows) | ≈ 30–66 KB |
| One typed character in foot | ≈ 740 B per update on average (max ≈ 1.2 KB) |
| Pointer motion over the desktop (labwc draws a software cursor) | ≈ 900 B per update |
| Fast scrolling `ls -la` output in a 420×235 px foot window | ≈ 46 KB per update, ≈ 11 updates/s, ≈ 500 KB/s |
| The whole 31 s demo session (startup, typing, menus, two resizes) | 591 KB in 116 updates; median 877 B, p90 8.2 KB |
| GNOME demo session, 1264×680 (overview, search, foot, typing, maximize, resize) | 411 KB in 40 updates, 10 KB on average; animations are off |

0.1.4 against 0.1.3, measured with `WAYTTY_PROFILE=1` over SSH (loopback)
from kitty 0.48.2 in a headless labwc, 1264×680 output. Typing is the time
from waytty reading a key press to the terminal's answer for the frame that
shows it (median); scrolling is a shell loop printing 100 lines/s into foot:

| Desktop | Typing 0.1.3 → 0.1.4 | Scrolling 0.1.3 → 0.1.4 | Pointer motion 0.1.3 → 0.1.4 |
| --- | --- | --- | --- |
| KDE Plasma 6.7 | 740 ms → 22 ms (640 KB → 0.6 KB per update) | 3.5 → 45 updates/s | (KWin's cursor isn't in the frames) |
| labwc | 20 ms → 21 ms | 9.9 → 51 updates/s | 18 → 33 updates/s, 40 → 21 ms |
| GNOME 51 | 21 ms → 21 ms | 26 → 50 updates/s | (GNOME's cursor isn't in the frames) |

On an AMD Strix Halo with Plasma 6.8 (KWin compositing with OpenGL into
dmabufs), 0.1.3 took 670 ms per typed character: every frame was a full
950 KB update, and Pixman read the write-combined GPU buffer at about
46 MB/s.

## Caveats

* **Bandwidth.** These are raw pixels with zlib, not a video codec. Text and
  flat UI compress well. Video, photos, gradients and big scrolling windows
  don't: a full 1600×1000 frame of busy content is several megabytes. On slow
  links, frames are simply sent less often. Backpressure keeps the session
  responsive, but expect a low frame rate.
* **No GPU.** Rendering is software-only (Pixman, `wl_shm`). No dmabuf or
  EGL, so GPU-accelerated clients fall back to software rendering, or fail if
  they can't. The exception is `--desktop kde`, where waytty offers linear
  dmabufs for KWin 6.8+ (see [Desktops](#desktops)).
* **Terminals.** Only terminals that support kitty graphics frame editing
  work, such as kitty. Others are refused with `--graphics auto`. The kitty
  keyboard protocol is used when available. Without it, waytty falls back to
  legacy key input, which can't report key releases or many key combinations.
* **tmux / screen.** Graphics only pass through tmux with
  `set -g allow-passthrough on`. Even then, waytty's escape sequences aren't
  wrapped in tmux's passthrough syntax, so expect it not to work. Run waytty
  directly in the terminal, or inside SSH without a multiplexer.
* **Keyboard layouts.** Clients see a `us` keymap by default. waytty sends the
  key whose character you typed, so Latin layouts, including Dvorak, type
  correctly. Characters that don't exist on a US keyboard, such as `é`, can't
  be typed that way. Pass `--xkb-layout de` (or whatever layout you use
  locally) to give clients the same layout as yours; waytty then sends
  physical key positions.
* **Two pointers.** kitty shows its own mouse pointer. With
  `WLR_NO_HARDWARE_CURSORS=1`, a nested wlroots compositor also draws its
  cursor into the frame, slightly behind kitty's pointer.
* **Single output, single seat.** There is no layer-shell, no Xwayland in
  waytty itself (run labwc, which has Xwayland), no clipboard sync with your
  local machine, no touch and no tablets.
* **GNOME.** Startup takes a few seconds and starts GNOME's usual services
  (Evolution, GOA, gvfs, portals). There is no sound. The cursor shape
  inside GNOME isn't shown (your terminal's pointer stays an arrow).
  GNOME's pointer starts in the hot corner, and the first move out of it
  would open the overview, so waytty moves it to the middle of the screen
  (along the top edge, which doesn't trigger the corner) once the virtual
  monitor exists.
* **A stalled unmount helper can outlive waytty.** If the watchdog dies, and
  then waytty is SIGKILLed during its own fallback unmount while a
  `fusermount3` or `umount` it started hangs, that helper is left running
  (it is outside the session). The mount it was after is unmounted by the
  next waytty to start; the helper itself is left alone and exits when its
  unmount does.
* **A SIGKILLed waytty leaves its `wayland-N` socket and lock file** in
  `XDG_RUNTIME_DIR`, as any Wayland compositor does; the next compositor to
  bind that name reuses them.
* **Fonts look large in nested labwc.** wlroots reports a physical size of 0
  mm for nested outputs, and some apps pick a larger default font then.

## Verification

The screenshots and videos in `docs/` come from an end-to-end run on a private
headless stack:

1. A headless labwc (`WLR_BACKENDS=headless WLR_RENDERER=pixman`) with its own
   `XDG_RUNTIME_DIR` and a 1600×1000 output, as the outer host.
2. kitty 0.48.2 inside it, with `LIBGL_ALWAYS_SOFTWARE=1`.
3. In kitty: `waytty -- labwc -C <private config>`, with labwc autostarting
   foot. (SSH to localhost wasn't possible on the test machine because key
   auth isn't set up, so waytty ran directly in kitty. The code path is the
   same: waytty only talks to `/dev/tty`.)
4. Keyboard input with `wtype` and mouse input with `wlrctl pointer` against
   the outer host, so it goes through kitty's real input encoding. Screenshots
   taken with `grim`, video recorded with `wf-recorder`. Resizing used
   `kitten @ resize-os-window`, and the output-mode route (changing the host's
   output size) was also tested.

The desktop presets were checked on the same kind of stack (a headless labwc
at 1280×720 as the outer host, kitty inside it), with a throwaway `HOME`:
`waytty --desktop labwc`, `--desktop sway --isolate` and `--desktop kde
--isolate` (Plasma 6.7.5). For each one: typing into foot, a click (labwc's
root menu, sway focus, Plasma's launcher), then Ctrl+Alt+Shift+Q. After every
quit, `pgrep` found no desktop process left, and `stty -a` matched the value
from before the run. Error exits (`waytty -- nonexistent-cmd`,
`--xkb-layout bogus`), SIGTERM during the probe, a frozen terminal
(SIGSTOP on kitty) during heavy output, a missing `XDG_RUNTIME_DIR` and
`WAYLAND_DEBUG=1` all left the terminal clean as well.

`--desktop gnome` (GNOME Shell 51.0, PipeWire 1.6.8, WirePlumber 0.5.17) was
checked on the same stack, at 1280×720: Super opens the overview,
typing `foot` and Enter launches foot, a command with quotes, `$((...))`,
pipes and capitals typed into it runs, a click maximizes foot, `kitten @
resize-os-window` resizes the virtual monitor (1264×680 to 960×544 and
1000×595) and typing continues, and Super+L doesn't lock. Ctrl+Alt+Shift+Q,
SIGTERM to waytty and SIGKILL to gnome-shell each ended the session with no
process left (checked by `XDG_RUNTIME_DIR` in every process's environment),
the runtime dir and its FUSE mounts gone, and `stty` back to `icanon echo`.
The real session's logind `LockedHint` stayed `no` throughout. A labwc run
on the same build confirmed the Smithay path still works.

With `WAYLAND_DEBUG=1` on fresh foot windows, the first click reached the
window every time (`wl_pointer.button`, then `set_maximized`): four fresh
windows over two sessions, each session's first pointer input included,
plus one in a `--no-isolate` session. `--no-isolate` was
checked by reading gnome-shell's `/proc/<pid>/environ` (no `XDG_*_HOME`
overrides; `XDG_SESSION_ID=waytty-no-session` still set) and seeing the
real profile's dock and wallpaper. `lock-enabled` read `false` and was not
writable inside it. A `dconf dump /` of the real profile before and after
that run differed only by the Alt+F2 command typed in the test
(`org.gnome.shell command-history`).

Isolation by default (0.1.3) was checked on the same kind of private
stack, but with the real home directory: plain `waytty` (which picked
GNOME), `--desktop kde` (Plasma 6.7.5) and `--desktop labwc`, each with a
terminal opened, typed into and Ctrl+Alt+Shift+Q. Before and after each run,
`find ~/.config ~/.local/share ~/.local/state ~/.cache -newer <stamp>` listed
nothing from the nested session (only the real desktop's own activity), and
`strace -f` over the whole session tree showed no file created or written in
those dirs. The first Plasma run did write to the real `~/.cache`: KWin's Mesa
shader cache, which is why waytty now turns that cache off. gnome-shell's and
kwin_wayland's `/proc/<pid>/environ` showed the private dirs. A
`--no-isolate` labwc run used the real dirs and printed the warning.

Unit tests cover the encoder and chunker, the GNOME tile diff and dconf
keyfile, the terminal input parser (including the legacy-mode ESC handling),
the keymap and the quit combination: `cargo test`.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
