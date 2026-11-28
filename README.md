# waytty

A Wayland compositor whose output is your terminal.

waytty draws every frame into the terminal you're sitting in, using the
[kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/).
Keyboard and mouse input come from the same terminal. SSH from kitty into a
headless Linux box, run `waytty -- labwc`, and you get a whole labwc desktop
inside the terminal window. It's a remote desktop without VNC: one SSH
connection, no extra ports, no client app.

![labwc with two foot windows running inside waytty inside kitty](docs/screenshots/05-click-to-focus.png)

A 31-second video of the full flow (starting waytty, typing, the root menu,
a second window, click to focus, resize, quit):
[`docs/videos/waytty-demo.mp4`](docs/videos/waytty-demo.mp4).

| Screenshot | What it shows |
| --- | --- |
| [01-desktop](docs/screenshots/01-desktop.png) | labwc desktop plus autostarted foot, drawn by waytty inside kitty |
| [02-typing](docs/screenshots/02-typing.png) | a command typed into foot and its output |
| [03-root-menu](docs/screenshots/03-root-menu.png) | labwc's root menu opened with a right click |
| [04-second-window](docs/screenshots/04-second-window.png) | a second foot started from that menu, with text typed into it |
| [05-click-to-focus](docs/screenshots/05-click-to-focus.png) | clicking the first window raised and focused it |
| [06-resized](docs/screenshots/06-resized.png) | kitty's window shrunk; the output followed |
| [07-quit-restored](docs/screenshots/07-quit-restored.png) | after Ctrl+Alt+Shift+Q: the shell prompt is back, terminal restored |

## Install

waytty is a Rust program built on [Smithay](https://github.com/Smithay/smithay).
It renders in software with Pixman, so it needs no GPU.

Build dependencies (Debian/Ubuntu names): `libwayland-dev`, `libxkbcommon-dev`,
`libpixman-1-dev`, `pkg-config` and a Rust toolchain (1.85 or newer).

```sh
cargo install --path .
# or
cargo build --release   # binary: target/release/waytty
```

To run a desktop you also need a nested compositor, such as `labwc` (any
wlroots compositor should work), plus some apps, such as `foot`.

## Usage

On your machine, in kitty:

```sh
kitten ssh myserver      # plain `ssh` works too
waytty -- labwc
```

waytty spawns the command with `WAYLAND_DISPLAY` pointing at itself and exits
when the command exits. The command can be any Wayland client: `waytty -- foot`
gives you one fullscreen foot window and no desktop.

For wlroots compositors, waytty sets `WLR_BACKENDS=wayland`,
`WLR_RENDERER=pixman` and `WLR_NO_HARDWARE_CURSORS=1` unless you already set
them (opt out with `--no-wlr-env`). It also unsets `DISPLAY`. The child's
stdout and stderr go to the log file, never to your terminal.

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
| `--max-fps N` | `30` | Upper bound on frames sent to the terminal |
| `--zlib-level N` | `1` | zlib level for pixel data (0–9) |
| `--xkb-layout`, `--xkb-variant`, `--xkb-options` | `us` | Keymap presented to clients (see Caveats) |
| `--log FILE` | `$XDG_RUNTIME_DIR/waytty-<pid>.log` | Log for waytty and the child's output |
| `--probe-timeout MS` | `3000` | How long to wait for the terminal's answers at startup |
| `--no-wlr-env` | off | Don't set the `WLR_*` defaults for the child |

Set `WAYTTY_LOG=debug` (a `tracing` filter) for per-frame logging.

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
  mode changes and every window is reconfigured.
* **Probing.** At startup waytty sends a kitty graphics query (`a=q`), a kitty
  keyboard query, the two pixel-size queries and then DA1. Every terminal
  answers DA1, so its reply ends the wait. waytty never trusts environment
  variables for this, because over SSH they say little about the terminal on
  the other end.
* **Rendering.** Smithay renders the window stack with Pixman into an
  offscreen XRGB buffer. Its damage tracker reports which rectangles changed.
* **Encoding.** The first frame is sent once as an image (`a=T`) and placed at
  the top-left without moving the cursor. After that, only damaged rectangles
  are sent, as edits to that image's root frame (`a=f,r=1,X=1`). Pixels are
  raw RGB (`f=24`), zlib-compressed (`o=z`), base64-encoded, with `q=2` to
  suppress replies. Each update is wrapped in synchronized output (mode 2026).
  * kitty 0.48 mishandles frame edits split into several chunks (`m=1`): it
    replaces the whole image with the patch and stretches it over the
    placement. So waytty sends every frame edit as one chunk of at most 4096
    base64 bytes, and splits larger rectangles into bands until each band fits.
    The full-frame `a=T` transmit is chunked normally.
* **Backpressure.** waytty writes through its own non-blocking file
  description of `/dev/tty`. Each frame ends with a DSR (`CSI 5 n`). Until the
  terminal answers `CSI 0 n`, nothing new is rendered, and damage keeps
  accumulating and goes out as one update. `wl_surface.frame` callbacks and
  presentation-time feedback are released on that answer. At most one frame
  is ever queued, input is read the whole time, and `--max-fps` caps the rate.
  An idle desktop sends nothing at all.
* **Input.** The terminal is in raw mode. waytty enables the kitty keyboard
  protocol (disambiguate, event types, alternate keys, all keys as escape
  codes), SGR-pixel mouse reporting (1016 + 1003 + 1006) and focus events
  (1004). Keys become evdev keycodes on a `us` xkb keymap; modifier keys are
  real key events, so xkb tracks the modifier state. The terminal's own key
  repeat drives repeats, and client-side repeat is disabled, so a slow link
  can't cause runaway repeats. Losing focus releases every held key. Mouse
  coordinates are output pixels.
* **Window policy.** Every toplevel fills the output, with the maximized and
  tiled states set and server-side decorations (of which waytty draws none).
  The newest window goes on top and gets focus; clicking a window raises and
  focuses it. xdg popups and popup grabs work.
* **Globals.** `wl_compositor`, `wl_subcompositor`, `wl_shm`, `xdg_wm_base`,
  `zxdg_decoration_manager_v1`, `wl_seat`, `wl_output` + `zxdg_output_manager_v1`,
  `wl_data_device_manager`, primary selection, `wp_viewporter`,
  `wp_presentation`, relative pointer, pointer constraints, pointer gestures
  and cursor-shape. That covers what wlroots' wayland backend requires and
  most of what it optionally uses.
* **Nested-wlroots details.** wlroots' wayland backend ignores the size in the
  first configure, so waytty configures a window again once it maps at the
  wrong size. Relative motion is sent before the absolute position; the
  opposite order makes the nested cursor overshoot.
* **Cleanup.** The terminal is restored on normal exit, on panic and on
  SIGINT/SIGTERM/SIGHUP. Raw mode is undone, every mode is reset, the image is
  deleted, and any escape sequence cut off mid-write is finished first.

Source layout: `src/kitty.rs` (encoder), `src/parser.rs` (terminal input
parser), `src/keymap.rs`, `src/tty.rs` (raw mode, probing, restore),
`src/writer.rs` (bounded non-blocking writer), `src/backend.rs` (render,
encode, pacing), `src/input.rs`, `src/handlers.rs` (protocols and window
policy), `src/state.rs` and `src/main.rs`.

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

## Caveats

* **Bandwidth.** These are raw pixels with zlib, not a video codec. Text and
  flat UI compress well. Video, photos, gradients and big scrolling windows
  don't: a full 1600×1000 frame of busy content is several megabytes. On slow
  links, frames are simply sent less often. Backpressure keeps the session
  responsive, but expect a low frame rate.
* **No GPU.** Rendering is software-only (Pixman, `wl_shm`). No dmabuf or
  EGL, so GPU-accelerated clients fall back to software rendering, or fail if
  they can't.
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

Unit tests cover the encoder and chunker, the terminal input parser, the
keymap and the quit combination: `cargo test`.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
