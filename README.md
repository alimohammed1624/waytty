<p align="center">
  <picture>
    <source srcset="media/wordmark-dark.svg" media="(prefers-color-scheme: dark)">
    <source srcset="media/wordmark-light.svg" media="(prefers-color-scheme: light)">
    <img src="media/wordmark-light.svg" alt="waytty" width="380">
  </picture>
</p>

<p align="center">A Wayland compositor whose output is your terminal. A remote desktop over plain SSH.</p>

<p align="center">
  <a href="https://github.com/alimohammed1624/waytty/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/alimohammed1624/waytty?style=flat-square"></a>
  <img alt="Platform: Linux" src="https://img.shields.io/badge/platform-Linux-informational?style=flat-square">
  <img alt="Rust 2024" src="https://img.shields.io/badge/Rust-2024-b7410e?style=flat-square">
  <img alt="Built on Smithay" src="https://img.shields.io/badge/built%20on-Smithay-6e5494?style=flat-square">
  <a href="#license"><img alt="License: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue?style=flat-square"></a>
</p>

<p align="center">
  <a href="#install"><strong>Install</strong></a> ·
  <a href="#usage">Usage</a> ·
  <a href="#desktops">Desktops</a> ·
  <a href="docs/videos/waytty-demo.mp4">Demo video</a> ·
  <a href="docs/how-it-works.md">How it works</a> ·
  <a href="https://github.com/alimohammed1624/waytty/releases">Releases</a>
</p>

<p align="center">
  <img src="docs/screenshots/desktop-kde.png" width="100%" alt="KDE Plasma with foot inside waytty">
</p>

<p align="center"><sub>
  KDE Plasma 6.7 (<code>waytty --desktop kde</code>) drawn by waytty inside kitty.
  Videos: <a href="docs/videos/waytty-demo.mp4">full flow</a> ·
  <a href="docs/videos/waytty-labwc-demo.mp4">labwc</a> ·
  <a href="docs/videos/waytty-gnome-demo.mp4">GNOME</a>
</sub></p>

## What it is

waytty draws every frame into the terminal you're sitting in, using the
[kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/).
Keyboard and mouse input come from the same terminal. SSH from kitty into a
headless Linux box, run `waytty` (or `waytty --desktop sway`, `kde` or
`gnome`), and you get a whole desktop inside the terminal window.

- **One SSH connection.** A remote desktop without VNC: no extra ports, no client app.
- **No GPU needed.** It renders in software with Pixman (KWin 6.8+ is the exception; see [KDE Plasma](docs/desktops.md#kde-plasma)).
- **Your desktop, or any Wayland client.** labwc, sway, KDE Plasma, GNOME and Weston presets, or `waytty -- COMMAND`.
- **Isolated by default.** A nested desktop can't rewrite your real settings or start your autostart apps.
- **Sends only what changed.** An idle desktop sends nothing at all.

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

| Platform | Status |
| --- | --- |
| Linux x86_64, glibc 2.34+ (Ubuntu 22.04+, Debian 12+, Fedora 35+, Arch) | prebuilt |
| Linux aarch64, glibc 2.34+ | prebuilt |
| Other Linux (musl, other CPUs) | [build from source](#build-from-source) |
| macOS, Windows, BSD | client only: SSH from kitty into a Linux box running waytty |

<details>
<summary><strong>What the installer does, and its options</strong></summary>

<br>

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
`dconf` and `dbus-run-session`; see [GNOME](docs/desktops.md#gnome).

</details>

### Build from source

waytty is a Rust program built on [Smithay](https://github.com/Smithay/smithay).
It renders in software with Pixman, so it needs no GPU.

```sh
cargo install --path .
# or
cargo build --release   # binary: target/release/waytty
```

<details>
<summary><strong>Build dependencies</strong></summary>

<br>

Build dependencies (Debian/Ubuntu names): `libwayland-dev`, `libxkbcommon-dev`,
`libpixman-1-dev`, `pkg-config` and a Rust toolchain (1.85 or newer).

Building also needs `libpipewire-0.3-dev` and `libspa-0.2-dev` (0.3.65 or
newer) and `clang` (for the PipeWire bindings used by `--desktop gnome`). A
source build links libpipewire and libxkbcommon directly; the release
binaries are built by
[`.github/scripts/build-release.sh`](.github/scripts/build-release.sh), which
replaces libpipewire with a lazy-loading stub and links libxkbcommon and
Pixman statically.

</details>

## Usage

On your machine, in kitty:

```sh
kitten ssh myserver      # plain `ssh` works too
waytty                   # or: waytty --desktop sway, waytty -- labwc
```

| Command | What you get |
| --- | --- |
| `waytty` | Your own desktop (see [below](#which-desktop-plain-waytty-runs)) |
| `waytty --desktop NAME` | A [desktop preset](#desktops): `labwc`, `sway`, `kde`, `gnome` or `weston` |
| `waytty -- labwc` | Any Wayland compositor or client as the session |
| `waytty -- foot` | One fullscreen foot window and no desktop |

Every session is [isolated](#isolation) from your real one by default.

<details>
<summary><strong>Exit status and environment</strong></summary>

<br>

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

</details>

### Which desktop plain `waytty` runs

Without `--desktop` or a command, waytty runs the first of these that is
installed (the log says which one it picked and why):

<details>
<summary><strong>A pin, then your own desktop, then full desktops before window managers</strong></summary>

<br>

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

</details>

### Keybindings

| Keys | Action |
| --- | --- |
| <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>Shift</kbd>+<kbd>Q</kbd> | Quit waytty and stop the child |

Every other key that reaches waytty goes to the focused Wayland client.
kitty's own shortcuts, such as <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>T</kbd>,
are handled by kitty first and never reach waytty.

### Flags

<details>
<summary><strong>All flags</strong> (<code>--scale</code>, <code>--max-fps</code>, <code>--xkb-layout</code>, <code>--no-isolate</code>, <code>--log</code> and more)</summary>

<br>

| Flag | Default | Meaning |
| --- | --- | --- |
| `--graphics auto\|kitty` | `auto` | `auto` probes the terminal and refuses to start without kitty graphics. `kitty` skips the check. |
| `--max-fps N` | `60` | Upper bound on frames sent to the terminal |
| `--frames-in-flight N` | `2` | Frames that may be on their way to the terminal at once (1 = wait for each frame's answer) |
| `--scale F` | `1` | Render at this fraction (0.25–1) of the terminal's pixel size; the terminal scales the image up. Try `0.5` for a big window on a slow link |
| `--zlib-level N` | `1` | zlib level for pixel data (0–9) |
| `--xkb-layout`, `--xkb-variant`, `--xkb-options` | `us` | Keymap presented to clients, or GNOME's input source (see [Caveats](#caveats)) |
| `--desktop labwc\|sway\|kde\|gnome\|weston` | see [Install](#install) | Run a desktop preset instead of a command (see [Desktops](#desktops)) |
| `--isolate` | on | Accepted for compatibility; isolation is the default (see [Isolation](#isolation)) |
| `--no-isolate` | off | Share your real XDG config/data/state/cache dirs, session bus and runtime dir with the nested session; prints a warning |
| `--no-update` | off | Don't check for or install a newer release on start (also `WAYTTY_NO_UPDATE=1`; see [Updates](#updates)) |
| `--log FILE` | `$XDG_RUNTIME_DIR/waytty-<pid>.log` | Log for waytty, its stderr and the child's output; created with mode 0600 and never through a symlink |
| `--probe-timeout MS` | `3000` | How long to wait for the terminal's answers at startup |
| `--no-wlr-env` | off | Don't set the `WLR_*` defaults for the child |

</details>

<details>
<summary><strong>Logging and profiling</strong></summary>

<br>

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
private 0700 directory in `/tmp`; see
[Without `XDG_RUNTIME_DIR`](docs/isolation.md#without-xdg_runtime_dir).

</details>

## Desktops

`--desktop NAME` is shorthand for the right command and environment.
`waytty -- <command>` keeps working for anything else.

| Preset | Runs | Notes |
| --- | --- | --- |
| `labwc` | `labwc` | Stacking wlroots compositor. Right-click the desktop for its menu. |
| `sway` | `sway` | Tiling wlroots compositor. |
| `kde` | `dbus-run-session -- startplasma-wayland` | KDE Plasma 6 (tested with 6.7 and 6.8). KWin 6.8+ needs a GPU render node; see [KDE Plasma](docs/desktops.md#kde-plasma). |
| `gnome` | `dbus-run-session` with `pipewire`, `wireplumber` and `gnome-shell --headless` | GNOME Shell, viewed through its remote-desktop API rather than nested. See [GNOME](docs/desktops.md#gnome). |
| `weston` | `weston --use-pixman` | Weston's desktop shell; its panel has a terminal launcher. The installer's fallback where labwc isn't packaged. |

<table>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/screenshots/desktop-sway.png" width="100%" alt="sway with two foot windows inside waytty">
      <p align="center"><sub><b>sway</b> (<code>--desktop sway</code>): two foot windows, sway's bar</sub></p>
    </td>
    <td width="50%" valign="top">
      <img src="docs/screenshots/desktop-gnome.png" width="100%" alt="GNOME Shell's overview with foot inside waytty">
      <p align="center"><sub><b>GNOME 51</b> (<code>--desktop gnome</code>): the overview after Super, with foot</sub></p>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/screenshots/03-root-menu.png" width="100%" alt="labwc's root menu inside waytty">
      <p align="center"><sub><b>labwc:</b> the root menu opened with a right click</sub></p>
    </td>
    <td width="50%" valign="top">
      <img src="docs/screenshots/05-click-to-focus.png" width="100%" alt="labwc with two foot windows running inside waytty inside kitty">
      <p align="center"><sub><b>labwc:</b> clicking the first window raised and focused it</sub></p>
    </td>
  </tr>
</table>

labwc, sway and Weston get a default config unless you put your own in place,
so you never get a bare black screen. Desktop-specific details (default configs, KDE
Plasma's lock screen and KWin 6.8, how GNOME is viewed rather than nested)
are in **[docs/desktops.md](docs/desktops.md)**.

<details>
<summary><strong>All screenshots</strong></summary>

<br>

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

Videos of the full flow (starting waytty, typing, the root menu, a second
window, click to focus, resize, quit):
[`docs/videos/waytty-demo.mp4`](docs/videos/waytty-demo.mp4) and, with
`--desktop labwc`, [`docs/videos/waytty-labwc-demo.mp4`](docs/videos/waytty-labwc-demo.mp4).
GNOME (overview, search, foot, a click, a resize, quit):
[`docs/videos/waytty-gnome-demo.mp4`](docs/videos/waytty-gnome-demo.mp4).

How these were captured: [docs/verification.md](docs/verification.md).

</details>

> [!WARNING]
> **Plasma's Sleep, Restart and Shut Down act on the real machine**, like on a
> local login. On a remote box that is normally what you want; just know that
> "Shut Down" in the nested Plasma powers off the server.

## Isolation

Every session is isolated by default: plain `waytty`, any `--desktop` and
`waytty -- <command>`. The nested session gets:

| Isolated | Not isolated |
| --- | --- |
| `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME` and `XDG_CACHE_HOME`, under `~/.local/state/waytty/isolate/<name>/` | `$HOME` and the rest of your home directory |
| Its own D-Bus session bus | The system bus and the machine |
| Its own runtime dir, and no logind session, so it can't lock your real session | One scope in your systemd user manager, so waytty can stop every process on exit |

`--no-isolate` is the opt-out. It shares your real XDG dirs, session bus and
runtime dir with the nested session, and waytty prints a warning before
starting it.

The full list, and how waytty stops every process the session started, is in
**[docs/isolation.md](docs/isolation.md)**.

## Updates

On start, a release build of waytty checks GitHub for a newer release:
at most once an hour (the answer is cached in
`~/.local/state/waytty/update-check`), with a 1-second limit, and before it
touches the terminal. If there is one, it downloads the tarball for your
machine, checks it against its `.sha256`, checks that the new binary runs,
replaces its own binary (written next to it, then renamed over it) and
restarts itself with the same arguments, printing one line such as
`waytty: updated 0.1.3 → 0.1.4`. When offline, or on any error, it starts
normally and says nothing (the log has a note).

<details>
<summary><strong>Older installs and turning updates off</strong></summary>

<br>

If the binary isn't writable by you (an install by waytty 0.1.2's installer
or older, which put a root-owned binary in `/usr/local/bin`), waytty prints
one line asking you to re-run the installer once, and starts normally.

Turn updates off with `--no-update` or `WAYTTY_NO_UPDATE=1`. Builds from
source never update themselves.

</details>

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

waytty keeps a copy of what the terminal shows and compares every damaged
rectangle with it in 32 px tiles; only tiles that really changed are sent.
Measured with kitty 0.48.2 on a 1593×972 px output, with labwc and foot, on
loopback:

| Situation | Bytes written |
| --- | --- |
| Idle desktop | 0 (no frames at all; 0 CPU ticks in 5 s) |
| Full frame (labwc desktop with one or two foot windows) | ≈ 30–66 KB |
| One typed character in foot | ≈ 740 B per update on average (max ≈ 1.2 KB) |
| Pointer motion over the desktop (labwc draws a software cursor) | ≈ 900 B per update |

Output, probing, rendering, encoding, backpressure, input, the source layout
and the full measurements: **[docs/how-it-works.md](docs/how-it-works.md)**.

## Caveats

<details>
<summary><strong>Bandwidth, no GPU, terminals, tmux, keyboard layouts and more</strong></summary>

<br>

* **Bandwidth.** These are raw pixels with zlib, not a video codec. Text and
  flat UI compress well. Video, photos, gradients and big scrolling windows
  don't: a full 1600×1000 frame of busy content is several megabytes. On slow
  links, frames are simply sent less often. Backpressure keeps the session
  responsive, but expect a low frame rate.
* **No GPU.** Rendering is software-only (Pixman, `wl_shm`). No dmabuf or
  EGL, so GPU-accelerated clients fall back to software rendering, or fail if
  they can't. The exception is `--desktop kde`, where waytty offers linear
  dmabufs for KWin 6.8+ (see [KDE Plasma](docs/desktops.md#kde-plasma)).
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

</details>

## Docs

| Doc | What's in it |
| --- | --- |
| [docs/desktops.md](docs/desktops.md) | Default configs, KDE Plasma and GNOME details |
| [docs/isolation.md](docs/isolation.md) | What is and isn't isolated, and how the session is stopped |
| [docs/how-it-works.md](docs/how-it-works.md) | Rendering, encoding, backpressure, input, source layout, measured throughput |
| [docs/verification.md](docs/verification.md) | How the screenshots, videos and desktop presets were checked |

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
