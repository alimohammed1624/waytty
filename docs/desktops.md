# Desktops

Details for the `--desktop` presets. The list of presets is in the [README](../README.md#desktops).

## Default configs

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

## KDE Plasma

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
buffer, with streaming loads; see [How it works](how-it-works.md)). KWin 6.7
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

## GNOME

GNOME Shell can't be nested in waytty: it has no nested mode, and its
`--devkit` viewer needs dmabuf, which waytty's wl_shm-only compositor doesn't
offer. So `--desktop gnome` doesn't host GNOME; it runs it headless and acts
as a viewer, much like gnome-remote-desktop does:

1. The child is a private `dbus-run-session` that starts PipeWire,
   WirePlumber and `gnome-shell --headless --wayland --no-x11`, with its own
   `XDG_RUNTIME_DIR` (`$XDG_RUNTIME_DIR/waytty-session-<pid>/`). No
   gnome-session is involved. The private bus address comes back to waytty
   on a pipe. waytty uses your own session bus only to put the session in
   a scope of your systemd user manager (see [Stopping](isolation.md#stopping)).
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
[isolated](isolation.md#isolation) by default, because a second GNOME Shell on your real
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
