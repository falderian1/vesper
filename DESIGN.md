# wisp — design (as built)

Wayland-only terminal emulator in Rust, resource footprint first. Companion to
`README.md`; this file records the architecture and the numbers actually measured.

## Scope delivered

- PTY + `$SHELL`, resize, 256/truecolor, SGR attrs, wide chars, alt screen, scrollback
  byte-capped at 1 MB by default, bracketed paste, DSR/DA replies, OSC 0/2/52.
- Regular / bold / italic / bold-italic faces, lazily loaded, ligatures via shaping.
- Premultiplied ARGB8888 background alpha (default 0.92); dark and light themes
  (`Ctrl+Shift+L` toggles, `WISP_THEME=light` initial). Inner grid padding default 8 px,
  configurable via `WISP_PADDING`.
- Tabs, binary split tree, per-pane PTY and grid, focus border, tab strip (always in CSD,
  only when >1 tab with server-side decorations). New tab on `Ctrl+Shift+T`.
- Selection (drag, double-click word, triple-click line), clipboard via
  `wl_data_device_manager` v3 + OSC 52, primary selection via
  `zwp_primary_selection_device_manager_v1` and middle-click paste.
- `xdg-decoration` server-side mode requested; compositor may choose client-side.
- `wp_fractional_scale_v1` + `wp_viewporter` for fractional HiDPI (buffer at
  `round(logical * scale)`, destination set to logical size, `buffer_scale = 1`);
  integer `wl_output.scale` fallback without fractional manager. `WISP_SCALE` overrides.
- Mouse reporting modes 1000/1002/1003 + SGR 1006 / legacy X10; Shift bypasses reporting;
  wheel in alternate screen sends arrow keys when not reported.
- Cursor shapes (`wp_cursor_shape_v1`, serial from wl_pointer.enter) and CSD edge resize
  (`xdg_toplevel.resize` with edge bitmask).
- Reflow: resize merges soft-wrapped rows (scrollback + main) into logical lines, re-splits
  at the new width with wide-char boundary handling, remaps cursor, splits overflow back
  into scrollback; alt screen is clipped, not reflowed.
- Single thread, `poll` over Wayland fd, timerfd and one PTY master per pane.

## Budget vs measured

Screen 1920x1080, release profile (`lto = "fat"`, `codegen-units = 1`, `panic = "abort"`,
`strip = true`, `opt-level = "z"`).

- Binary: 1,341,768 bytes (1.28 MiB) after the HiDPI/mouse/cursor/primary/reflow work.
  Target <= 1.5 MB: met.
- Idle RSS, tile 1896x1022 (compositor-provided size), interactive bash: 12,216 KiB
  (11.9 MiB). Target <= 12 MiB: met (before the five additions; buffer-dominated, the
  extra protocol objects add a few KiB).
- Idle RSS, 1920x1080 buffer: ~12,900 KiB (12.6 MiB). Target <= 12 MiB: missed by
  ~0.6 MiB. Fractional scale multiplies buffer bytes by scale squared.
- Buffer floor at 1080p: 1920*1080*4 = 8,100 KiB (7.9 MiB), 63% of the total.
  Remaining resident pages at idle: libc ~1.5 MiB, binary ~1.1 MiB, libm ~0.4 MiB
  (only `sincosf`/`tanf` used by shaping), libxkbcommon ~0.37 MiB, heap ~0.4 MiB,
  loader/stack/anon the rest.

Memory techniques that hold the number down:
- One retained shm buffer per window; recreated on resize, old buffer proxy destroyed.
- Fonts mmap'd read-only and faces loaded lazily per style.
- Before blocking, `malloc_trim(0)` and `madvise(MADV_DONTNEED)` over font mappings;
  glyph bitmaps and shaped runs stay cached, font file pages refault on demand.
- Cell = 12 bytes (`ch_attrs`, `fg`, `bg` packed colors/attrs).
- Scrollback stored lazily as scrolled-off rows under a byte cap (evict oldest).
- Glyph raster cache per (style, gid); shaping LRU capped at 256 entries (cleared when
  full, cleared on font size change).

## Crates (8 direct)

- `wayland-client` 0.31 — protocol bindings, pure-Rust backend.
- `wayland-protocols` 0.32 (`client`, `unstable`) — xdg-shell, xdg-decoration.
- `vte` 0.11 — VT parser only (`Perform` trait, byte-at-a-time feed).
- `xkbcommon` 0.8 — keymap from `wl_keyboard`, modifiers, keysyms, UTF-8.
- `rustybuzz` 0.20 — shaping/ligatures; output advances scaled by ab_glyph metrics.
- `ab_glyph` 0.2 — font parsing + coverage rasterization (chosen over fontdue because
  fontdue eagerly decodes every glyph outline into heap).
- `unicode-width` 0.2 — wide-char cell widths.
- `libc` 0.2 — `forkpty`, `poll`, timerfd, memfd, mmap/madvise, sigaction, pipe2.

Not used: winit, smithay-client-toolkit, tiny-skia, fontconfig/freetype link, tokio,
XCursor, GPU/EGL.

## Wayland protocols

Required: `wl_compositor` (v1..6), `wl_shm`, `wl_seat` (v1..5), `xdg_wm_base`,
`wl_data_device_manager` (v1..3).

Optional: `zxdg_decoration_manager_v1` (SSD negotiation), `wp_viewporter`,
`wp_fractional_scale_manager_v1`, `wp_cursor_shape_manager_v1`, `wl_output` (integer
scale fallback), `zwp_primary_selection_device_manager_v1`. Blur and IME not used.

## Module map (actual files)

```
src/config.rs   defaults <- config file ($XDG_CONFIG_HOME/wisp/config or
                WISP_CONFIG) <- WISP_* env; parser + precedence + tests
src/main.rs     entry point
src/term.rs     vte::Perform handler, Screen/Terminal, packed Cell, scrollback,
                modes, SGR/CSI/OSC, selection text, base64 (unit tested)
src/pty.rs      forkpty spawn, nonblocking master, TIOCSWINSZ, SIGCHLD install/reap
src/font.rs     mmap font files, lazy faces per style, ab_glyph metrics/raster cache,
                drop_pages() madvise helper, face path candidates
src/render.rs   software renderer: premult ARGB, rect fills/borders, per-glyph blit,
                shaped-run cache + rustybuzz, selection/cursor/decoration lines,
                UI text primitive, palette/theme
src/input.rs    xkbcommon state, modifier queries, key event -> PTY byte encoding,
                unit tests with synthesized US keymap
src/wayland.rs  window/shm buffers, xdg-shell + decoration, input dispatch, tabs/splits
                model and layout, clipboard/selection state machines, poll event loop
```

## Data model

- `Screen`: cells, cursor, saved cursor, wrap_pending, scroll region, origin/insert/
  autowrap. Alternate screen is a second `Screen`. Scrollback lives on `Terminal` and
  only main-screen line feeds at full scroll region push rows into it.
- `Cell` (12 bytes): low 21 bits codepoint, upper 11 attr bits (bold, dim, italic,
  underline, blink, reverse, hidden, strike, wide-lead, wide-cont, wrapped); fg/bg
  packed as 2-bit kind + palette index or 24-bit RGB.
- `Tab { root: Node, focus: pane_id }`, `Node = Leaf(id) | Split { axis, ratio, a, b }`.
  Layout in logical px with a 1 px divider gap; active tab's leaf rects cached in
  `pane_rects`; resizing/zooming calls `relayout()` then resizes each pane grid + PTY.
- Selection uses history coordinates `(line, col)` where lines index scrollback then
  active screen; rendering and text extraction share `Terminal::line_cells`.

## Rendering pipeline

PTY bytes -> `vte::Parser` -> `Terminal` mutates grid -> pane dirty -> loop renders
into the single shm buffer -> `wl_surface.attach/damage_buffer/commit`.
Buffer release event clears `busy` and schedules a redraw; no frame callbacks: release
pacing bounds redraw rate to the compositor refresh. Full-frame redraw is used; damage
is whole buffer.

Text pass: per-row backgrounds first (selection/cursor/reverse/colors with alpha on
default bg only), then foreground runs. Runs of same style/fg without cursor/wide cells
up to 128 bytes are shaped with rustybuzz and cached; ligature glyphs drawn at shaped
offsets. Cursor cell breaks the run and is drawn individually in inverted color.
Wide lead cells render standalone and skip continuation cells. Underline/strike are
rects; dim scales fg by 2/3. Missing glyphs render whatever the font's glyph 0 is
(tofu); no fallback chain.

## Event loop

Single loop in `wayland.rs::run`:
1. `dispatch_pending`; clipboard owner sync if pending; flush pane writes.
2. Draw if dirty and window configured and buffer released.
3. Flush connection; `prepare_read`; build pollfds: Wayland fd, timerfd, each pane PTY
   (POLLIN, plus POLLOUT when output queued); timeout from next cursor-blink or
   key-repeat deadline.
4. `poll`; read Wayland guard if readable; read PTYs; timer tick (blink every 530 ms
   only while keyboard-focused, key repeat from `wl_keyboard.repeat_info`).
5. `waitpid(-1, WNOHANG)`; close panes whose child exited (tab/window closes when last).

Keyboard: xkbcommon keymap from `wl_keyboard.keymap` fd (`new_from_fd`), modifiers via
`update_mask` and `update_key`, Ctrl+Shift shortcuts intercepted before encoding,
everything else encoded (`xterm-256color` sequences, app cursor mode, ctrl/alt mapping)
and queued to the focused pane. Clipboard: own selection is served directly from memory
on paste to avoid waiting on our own `send` event; foreign pastes use a pipe and flush
before blocking read.

## Tests & verification

- `cargo test`: 23 tests — VT printing/wrap, scrollback, cursor/erase, SGR, alt screen,
  wide chars, resize/cap, reflow widening/narrowing/scrollback/cursor mapping, selection
  text, OSC title/52, mouse mode parsing, mouse report encodings (SGR + legacy),
  renderer premult/palette, xkb typing/modifiers, special keys, config parsing/
  clamping/env precedence. All pass.
- Manual Wayland verification: configure/buffer commit logs, rendered frame dumps
  (screenshots via temporary debug PPM, removed) for colors, bold/italic faces,
  ligatures, unicode, split panes with focus border and tab strip, server-side
  decoration negotiation, light theme + padding, fractional scale 1.5 (990x1533 buffer
  for 660x1022 logical), primary-selection offer events, clean exit when shell exits.

## Known gaps / next steps

1. Fullscreen 1080p is 12.6 MiB, 0.6 MiB over the relaxed 12 MiB goal; fractional scale
   multiplies the buffer cost. Options: remove shaping/libm (~0.4 MiB), cut libc/loader
   footprint (musl/static, hard with libxkbcommon), or accept ~13 MiB at 1080p fullscreen.
2. Per-output scale tracking/transforms ignored; single `wl_output` scale used as fallback.
3. No IME/compose, sixel, emoji/CJK fallback, cursor shapes from DECSCUSR, drag-and-drop,
   mouse modes 1015/1005/pixel coords; alt screen is clipped instead of reflowed.
4. Scrollback fills the 1 MB cap -> RSS grows up to +1 MiB over the idle numbers.
