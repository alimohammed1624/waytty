# How it works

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
remote-desktop client of a headless GNOME Shell (see [GNOME](desktops.md#gnome)). Both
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
