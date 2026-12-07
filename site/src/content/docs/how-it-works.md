---
title: How it works
description: What lumen is built from, and the ideas in it that are its own.
---

lumen is written in Rust with no UI toolkit or external terminal engine in the desktop app.

- **The terminal engine (`src/vt/`)** is a single-pass SIMD VT parser (AVX2 and SSE2 ASCII scanning, bulk UTF-8 validation and table-free character width) over a 16-byte cell grid with branchless ring-buffer scrollback. `OSC 133` command marks live inline on each cell and row summary, and sparse per-row side tables hold hyperlinks, pictures, combining marks and underline colors.
- **The window and input (`src/platform.rs`)** speak Wayland directly through `wayland-client` (`xdg-shell`, decorations, fractional scale, viewporter, clipboard, primary selection, file drops, `xdg-activation`, KDE blur and `text-input-v3` IME) with `xkbcommon` for keymaps, compose and repeat.
- **Fonts and shaping (`src/fonts.rs`)** load `libfontconfig.so.1` via `dlopen` (only the configured faces on startup, with lazy per-codepoint fallback), rasterize with `swash` into shelf-packed `R8Unorm` and lazy `RGBA8` emoji atlases, and call `rustybuzz` only on runs that need ligatures or complex shaping.
- **The renderer (`src/render/`)** draws directly with Vulkan 1.2 (`ash`) using six precompiled SPIR-V shaders, a persistent `VkPipelineCache`, and persistently mapped per-pane `GpuCell` storage buffers.

## A grid that only uploads what changed

Each pane holds a persistently mapped `GpuCell` buffer on the GPU. When text arrives, only dirty rows are rewritten. On cursor blink or glide frames, zero grid bytes are touched.

The grid renders in two passes — backgrounds and search highlights first, then inline Kitty pictures, then text, underlines and combining marks — so wide CJK glyphs and italic overhangs never clip against neighboring cell backgrounds. Window frames, rounded corners, cutout drop shadows, icons and the cursor's glow are analytical signed-distance-field quads drawn in one shader.

The cursor is not a filled cell: it is a shape with a position of its own that glides smoothly toward the cell it belongs in.

## The thread that listens

A program in a terminal writes to a *PTY*, a pipe that behaves like a terminal. One thread per pane reads from it in level-triggered mode and parses bytes in a single pass. Terminal queries (`CPR`, `DA`, `XTVERSION`, `CSI 14/16/18 t`, `DECRQM`) answer straight back to the PTY without waiting for the UI thread. Keystrokes write non-blockingly straight to the master PTY on the main thread, falling back to `POLLOUT` only if the pipe is full.

When a program ends a Kitty graphics transfer (`ESC _ G`), the parser yields right after the closing sequence so PNG and zlib decoding runs outside the terminal lock, then applies the placement at that exact cursor cell before resuming the rest of the buffer.

## Pictures as cells

A picture occupies cells, as text does. Each placed cell records its placement ID and tile coordinates inside the row's sparse `RowExtra::images` side table, so the grid scrolls, reflows, erases and overwrites pictures alongside text without allocating strings or cloning links. Adjacent tiles are coalesced horizontally and vertically into a single textured draw call per image slice.

When no cell references a picture any more, because it scrolled past scrollback or was cleared, lumen frees it and evicts its GPU texture.

## Names as files

File names work the other way around. The program that prints a listing wraps each name in an ordinary `OSC 8` link. lumen interns each link once per grid, checks the link under the pointer, sees that it leads to a local file, and treats the covered cells as that file.

Nothing is guessed from the text. A path that merely looks like a file name is text, and a name is a file only because the program said so.

## A shell that waits

On cold start, the first shell is spawned concurrently with background Vulkan initialization so it is already running by the time the first frame appears. With [`prewarm`](/docs/instant-tabs/) on, each window also keeps one spare shell ready for the next tab or split.

## Built-in machine telemetry

`src/pulse.rs` reads `/proc/stat`, `/proc/meminfo`, and each tracked shell's subtree via `/proc/<pid>/task/*/children` (falling back to a full `/proc` scan only when a kernel hides `children`), only when a tab bar is visible or a command is running. No helper daemon is spawned.

## One lumen for every window

Usually a user has one lumen at a time. The first one listens on `lumen.sock` in `$XDG_RUNTIME_DIR/lumen`, checked with `SO_PEERCRED` so only the same user may connect. A `lumen` started while it runs connects before loading Vulkan, fonts or config: it hands over the folder, program, environment, display and activation token, and the running lumen opens the tab or window in a few milliseconds.

`lumen --daemon` waits without a window from login on. It holds no display until a launch names one, and when its last window closes it drops the display and prewarms a Vulkan device for the next one. See [Opening lumen again](/docs/launching/).

## Where things are

```text
src/
  main.rs       command line, single-threaded polling event loop
  platform.rs   native Wayland client, clipboard, DnD, IME, xkbcommon
  render/       native ash Vulkan 1.2 renderer + 6 GLSL/SPIR-V shaders
  vt/           pure-Rust SIMD VT parser, 16-byte cell grid, reflow, selection
  fonts.rs      dlopen libfontconfig, swash rasterizer, rustybuzz shaping, atlases
  ui_types.rs   lightweight geometry, color and keystroke value types
  instance.rs   one lumen for all windows: Unix socket IPC and daemon
  update.rs     lumen update: lumen, its tools and their skills
  config.rs     the config file and live inotify reload
  settings.rs   lumen settings: the config file in a menu
  slash.rs      /settings and the other words at a prompt that are lumen's
  terminal.rs   a running terminal: PTY, grid, cached OSC 7 working directory
  pty.rs        native openpty/fork, level-triggered reader, direct key writes
  commands.rs   inline OSC 133 command marks and output extraction
  graphics.rs   inline images: the kitty graphics protocol (RGBA8)
  pulse.rs      in-process Linux /proc subtree CPU and memory monitor
  element.rs    incremental dirty-row SSBO packer, blocks, ligatures, cursor glow
  view.rs       a terminal on screen: keyboard, mouse, selection, links, search
  links.rs      what a link leads to, and copying files
  keys.rs       key encoding and kitty keyboard protocol
  mouse.rs      mouse reports for programs that ask for them
  palette.rs    packed RGBA color lookup tables and theme overrides
  workspace.rs  tabs, recursive splits, CSD frame, gradients, wallpaper, notices
  actions.rs    actions and multi-key chord bindings
  lag.rs        key-to-frame recorder (--features lag)
  phone/        keeper sessions and pairing (uses alacritty_terminal)
```

The phone core (`crates/lumen-mobile`) and keeper (`src/phone/`) still use `alacritty_terminal` over SSH (`russh`). See [Contributing](/docs/contributing/).
