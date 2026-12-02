# Isolation and stopping

How waytty keeps a nested session away from your real one, and how it stops every process the session started.

## Isolation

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
* No logind session (see [GNOME](desktops.md#gnome)), so it can't lock your real
  session, set its idle state or take its sleep inhibitors.
* No password or authentication dialogs. Isolated Plasma has KWallet turned
  off, so the Secret Service (and the portal's secret API) isn't available
  in it: apps that keep passwords there can't store or read them, and
  nothing prompts for a wallet password. That is deliberate. Plasma's
  polkit agent and lock screen are off in every mode (see
  [Desktops](desktops.md#kde-plasma)).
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
  doesn't index (see [Desktops](desktops.md#kde-plasma)) and KWallet is off, so nothing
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

## Stopping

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
during that unmount too (see [Caveats](../README.md#caveats)).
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

## Without `XDG_RUNTIME_DIR`

If `XDG_RUNTIME_DIR` is unset (e.g. sshd without PAM), waytty creates a
private 0700 directory in `/tmp` for its socket, removes it on exit, and puts
the default log in `~/.local/state/waytty/` instead. That directory is
locked while the session runs, like a session's private runtime dir: after
a SIGKILL, the next waytty removes it once its lock is free, with the same
care (ours, 0700, not a symlink, never crossing a mount, unmounting stale
FUSE filesystems in it first as above, nothing at all if the mount points
are unknown).
