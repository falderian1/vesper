# wisp — design (as built)

Wayland-only terminal emulator in Rust, resource footprint first. Companion to
`README.md`; this file records the architecture and the numbers actually measured.

## Scope delivered

- PTY + `$SHELL`, resize, 256/truecolor, SGR attrs, wide chars, alt screen, scrollback
  byte-capped at 1 MB by default, bracketed paste, DSR/DA replies, OSC 0/2/52.
- Regular / bold / italic / bold-italic faces, lazily loaded, ligatures via shaping.
- Premultiplied ARGB8888 background alpha (default 0.92); theme modes `auto` (default,
  follows `org.freedesktop.portal.Settings` `org.freedesktop.appearance/color-scheme`
  over raw D-Bus on the session bus, live `SettingChanged` updates, dark fallback),
  forced `dark` / `light`, and color schemes `default`, `flexoki`, `vscode`, `kanso`
  (dark/light palettes; `Ctrl+Shift+L` manual toggle, `Ctrl+Shift+A` auto, palette/config
  `scheme`/`WISP_SCHEME`). Inner grid padding default 8 px, configurable via
  `WISP_PADDING`.
- Tabs, binary split tree, per-pane PTY and grid, focus border, tab strip (always in CSD,
  only when >1 tab with server-side decorations). New tab on `Ctrl+Shift+T`;
  `Ctrl+Tab`/`Ctrl+Shift+Tab` and `Alt+1..9` switch tabs; `Ctrl+Shift+PageUp/PageDown`
  also cycle tabs. Non-ASCII whitespace is skipped like ASCII space when rendering.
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
- Single thread, `poll` over Wayland fd, timerfd, optional portal D-Bus socket and one
  PTY master per pane. The portal client in `src/syscolor.rs` speaks the D-Bus wire
  protocol directly (SASL EXTERNAL auth, `Hello`, `AddMatch`, `Settings.Read`, parses
  `SettingChanged`), nonblocking with decoded replies handled in the main loop.

## Budget vs measured

Screen 1920x1080, release profile (`lto = "fat"`, `codegen-units = 1`, `panic = "abort"`,
`strip = true`, `opt-level = "z"`), plus `.cargo/config.toml` link flags
`-C force-frame-pointers=yes` and `-C link-arg=-Wl,--icf=all` (PKGBUILD appends ICF when
makepkg's `RUSTFLAGS` override is active).

- Binary: 1,496,528 bytes (1.43 MiB) after footprint pass. Targets <= 1.5 MiB and
  <= 1,500,000 bytes: both met (~3.5 KiB margin under decimal 1.5 MB).
- Idle RSS, tile 1896x1022 (compositor-provided size), prompt rendered, after first key
  (keymap parsed): 11,572 KiB (11.3 MiB) in the trimmed one-buffer phase. Target <= 12
  MiB: met.
- Idle RSS, 1920x1080 buffer, prompt rendered: 11,712 KiB (11.4 MiB) fresh (keymap lazy)
  and 12,020 KiB (11.7 MiB) after first key, in the trimmed one-buffer phase. Target
  <= 12 MiB: met (~0.25 MiB margin). Cursor blink/active frames transiently rotate a
  second shm buffer (HWM ~23.9 MiB); fractional scale multiplies buffer bytes squared.
- Buffer floor at 1080p: 1920*1080*4 = 8,100 KiB (7.9 MiB), 69% of trimmed idle.
  Remaining resident pages: libc ~1.5 MiB, binary ~1.35 MiB, heap ~0.45 MiB (includes
  parsed keymap/glyph cache), grid ~0.14 MiB, stack/anon the rest; libxkbcommon/gcc/loader
  text and ld.so.cache pages are dropped from RSS before sleeping, libm is not linked.

Memory techniques that hold the number down:
- One retained shm buffer per window at idle, rotating a second buffer while drawing;
  extra buffers are trimmed after ~250 ms idle, stale-size buffers are destroyed on
  release.
- Fonts mmap'd read-only and faces loaded lazily per style.
- XKB Compose table is loaded only when Multi_key is first used; the keymap from
  `wl_keyboard` is stored as an fd and parsed on the first key event (raw modifier masks
  answer Shift/Ctrl/Alt queries until then).
- Before blocking, `malloc_trim(0)`, `madvise(MADV_DONTNEED)` over font mappings, clean
  read-only executable pages of libxkbcommon/libgcc_s/ld-linux, and `/etc/ld.so.cache`;
  writable/RELRO maps are skipped and dropped pages refault from page cache on demand;
  glyph bitmaps and shaped runs stay cached.
- Cell = 12 bytes (`ch_attrs`, `fg`, `bg` packed colors/attrs).
- Scrollback stored lazily as scrolled-off rows under a byte cap (evict oldest).
- Glyph raster cache per (style, gid), capped at 4096 entries; shaping LRU capped at 256
  entries (cleared when full, cleared on font size change).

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
scale fallback), `zwp_primary_selection_device_manager_v1`, `zwp_text_input_manager_v3`
(IME). Blur not used.

## Module map (actual files)

```
src/config.rs   defaults <- config file ($XDG_CONFIG_HOME/wisp/config or
                WISP_CONFIG) <- WISP_* env; parser + precedence + tests
src/main.rs     entry point
src/term.rs     vte::Perform handler, Screen/Terminal, packed Cell, scrollback,
                modes, SGR/CSI/OSC, selection text, base64 (unit tested)
src/pty.rs      forkpty spawn, nonblocking master, TIOCSWINSZ, SIGCHLD install/reap
src/font.rs     mmap font files, lazy faces per style, ab_glyph metrics/raster cache,
                lazy outline fallback chain (Noto Sans Symbols 2/Noto Sans Symbols/Nerd
                Mono), drop_pages() madvise helper, face path candidates
src/render.rs   software renderer: premult ARGB, rect fills/borders, per-glyph blit,
                shaped-run cache + rustybuzz, selection/cursor/decoration lines,
                UI text primitive, palette/theme
src/input.rs    xkbcommon state, modifier queries, dead-key composition table, key event ->
                PTY byte encoding, unit tests with synthesized US keymap
src/math.rs     internal sin/cos/tan replacements so libm.so is not linked
src/url.rs      URL detection over visible rows (soft-wrap join, punctuation trim)
src/smart.rs    smart token classification (URL/path/file:line/email/hash/UUID/IP/...),
                logical-line and paragraph bounds for selection/actions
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
  `Ctrl+Shift+Enter` splits the focused pane and alternates left/right → top/bottom →
  left/right on each press, focusing the new pane.
  `Ctrl+Shift`+LMB on a divider walks the split tree to that node and drags its ratio
  (0.1..0.9), updating layout and PTYs live. `Ctrl+Shift`+LMB dragging a pane onto
  another: center swaps leaf ids, edge (left/right/top/bottom) detaches source and docks
  it around the target as a new 50/50 split; the drop zone is previewed by an accent
  half-pane highlight and target outline. `Ctrl+Shift+N` cycles focus through panes in
  tree order.
- Selection uses history coordinates `(line, col)` where lines index scrollback then
  active screen; rendering and text extraction share `Terminal::line_cells`. Linear
  selections span rows; block (Alt+drag) selections keep row range and column range and
  render/extract per row. Right-click action menus and URL hint overlays are drawn last
  over panes.

## Rendering pipeline

PTY bytes -> `vte::Parser` -> `Terminal` mutates grid -> pane dirty -> loop renders
into a free shm buffer -> `wl_surface.attach/damage_buffer/commit`.
Buffer release clears `busy` only; redraws happen on dirty input/output, not on every
release (no idle busy-loop). Compositors such as KWin hold the current buffer until the
next commit replaces it, so the pool rotates two live buffers (allocate another when
the only one is busy) instead of waiting for a release before committing; the second
buffer is trimmed after ~250 ms idle to keep idle RSS at one buffer. Stale-size buffers
are destroyed on release. Full-frame redraw is used; damage is whole buffer. While any
pane has DEC 2026 synchronized output enabled, draws are held until the mode is turned
off so application frames commit atomically (avoids flicker). URL hint mode underlines
detected URLs and draws single-cell hint badges on top.

Text pass: per-row backgrounds first (selection/cursor/reverse/colors with alpha on
default bg only), then foreground runs. Runs of same style/fg without cursor/wide cells
up to 128 bytes are shaped with rustybuzz and cached; glyphs are positioned by input
cluster on the cell grid (cell_w multiples, not raw shaping advances) so monospace text,
ligatures, cursor and selection stay aligned without adjacent glyph overlap. Wide lead
cells render standalone and skip continuation cells; cursor on a wide cell draws the
inverted glyph inside the block. Underline/strike are rects; dim scales fg by 2/3.
Characters missing from the primary face resolve through
lazy outline fallbacks (Noto Sans Symbols 2, Noto Sans Symbols, Nerd Font Mono) in wide,
single-cell, reverse/cursor and UI paths; fallback cells break shaping runs. Uncovered
glyphs render glyph 0 (tofu); color bitmap emoji are not supported.

## Event loop

Single loop in `wayland.rs::run`:
1. `dispatch_pending`; clipboard owner sync if pending; flush pane writes.
2. Draw if dirty and window configured and buffer released.
3. Flush connection; `prepare_read`; build pollfds: Wayland fd, timerfd, optional portal
   D-Bus fd, each pane PTY (POLLIN, plus POLLOUT when output queued); timeout from next
   cursor-blink, key-repeat or drag-autoscroll deadline (minimum 1 ms so the timerfd can
   actually expire).
4. `poll`; read Wayland guard if readable; read PTYs; tick if timerfd fired or any
   deadline passed (checked both before dispatch and after poll, so a flood of Wayland
   events can't starve key repeat); handle portal fd.
5. Tick handles cursor blink (every 530 ms while focused), key repeat from
   `wl_keyboard.repeat_info` (600 ms delay / rate; initial press + repeats to focused
   PTY) and selection auto-scroll (50 ms per line while dragging near top/bottom edge).
6. `waitpid(-1, WNOHANG)`; close panes whose child exited (tab/window closes when last).

Keyboard: xkbcommon keymap from `wl_keyboard.keymap` fd (`new_from_fd`), modifiers via
`update_mask` and `update_key`, dead-key composition table for common accents plus the
XKB Compose table (Multi_key), kitty keyboard protocol flags/stack, command
registry shared by configurable keybindings (`key_<id> = chord`), command palette, and
modal search/copy modes; everything else encoded (`xterm-256color` sequences, app cursor
mode, ctrl/alt mapping) and queued to the focused pane. Scrollback search selects and
scrolls to matches; copy mode provides vi-style navigation/selection; pane scrollback
pans draw a thumb indicator. Clipboard: own selection is served directly from memory
on paste to avoid waiting on our own `send` event; foreign pastes use a pipe and flush
before blocking read.

## Tests & verification

- `cargo test`: 62 tests — VT printing/wrap, scrollback, cursor/erase, SGR, alt screen,
  wide chars, resize/cap, reflow widening/narrowing/scrollback/cursor mapping, selection
  text/block columns, OSC title/52/7/10/11, DECSCUSR cursor styles, mouse mode parsing,
  mouse report encodings (SGR + legacy + UTF-8 + urxvt), modern modes (DEC 2026, kitty
  keyboard, 1005/1015/1016), combining-mark attach, PTY spawn/EOF and SIGTERM flag,
  kitty CSI-u encoding, renderer premult/palette, theme scheme presets,
  shaped grid positions, xkb typing/modifiers, dead-key compose, lazy compose table, raw modifiers without keymap, special keys, config
  parsing/clamping/env precedence/theme auto/scheme/keybindings, portal D-Bus message/
  variant decoding, URL detection (punctuation trim, soft-wrap join), smart token
  classification/trim, text search matches, logical line/paragraph bounds, glyph
  fallback, parser/reflow fuzz invariants, golden-frame render snapshot, split/drop
  geometry, binding parse/override, command palette filter, libm replacement accuracy.
  All pass.
- Shutdown: SIGTERM/SIGHUP handlers set an exit flag that interrupts poll; the loop exits
  cleanly, sends SIGHUP to each pane process group, closes PTY masters and reaps children.
- Headless mock-Wayland verification: held key repeat bytes + redraws, URL hint mode
  opening via `xdg-open`, buffer release pacing. No real windows created.
- Manual Wayland verification: configure/buffer commit logs, rendered frame dumps
  (screenshots via temporary debug PPM, removed) for colors, bold/italic faces,
  ligatures, unicode, split panes with focus border and tab strip, server-side
  decoration negotiation, light theme + padding, fractional scale 1.5 (990x1533 buffer
  for 660x1022 logical), primary-selection offer events, clean exit when shell exits.

## Known gaps / next steps

1. Fullscreen 1080p trimmed idle RSS is 11.4-11.7 MiB in the headless 1920x1080 mock
   (target <= 12 MiB met); cursor blink/active frames still transiently rotate a second
   shm buffer (HWM ~23.9 MiB), and fractional scale multiplies the buffer cost.
2. Per-output scale tracking/transforms ignored; single `wl_output` scale used as fallback.
3. No color/bitmap emoji, sixel/kitty graphics, or full grapheme clusters (combining
   marks compose common pairs; ZWJ emoji sequences not stored per cell); alt screen is
   clipped instead of reflowed. IME uses text-input-v3 when offered, preedit in status
   bar.
4. Scrollback fills the 1 MB cap -> RSS grows up to +1 MiB over the idle numbers.
5. Tab detach forks the process and runs a fresh Wayland window on the inherited panes
   (running PTYs survive), closing the old connection fd in the child rather than using
   an IPC daemon; no reattach across separate processes.
