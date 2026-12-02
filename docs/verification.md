# Verification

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
