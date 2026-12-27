# vesper — design (as built)

Wayland-only terminal emulator in Rust, resource footprint first. Companion to
`README.md`; this file records the architecture and the numbers actually measured.

## Scope

See `README.md` Features for the delivered scope. The sections below record the
architecture and the numbers actually measured.

## Budget vs measured

Screen 1920x1080, release profile (`lto = "fat"`, `codegen-units = 1`, `panic = "abort"`,
`strip = true`, `opt-level = "z"`), plus `.cargo/config.toml` link flags
`-C force-frame-pointers=yes` and `-C link-arg=-Wl,--icf=all`.

- Binary: current release build is 2,220,168 bytes (~2.12 MiB), up from the earlier
  1,496,528-byte (1.43 MiB) footprint-pass baseline as protocol coverage, Unicode
  tables, session daemon, accessibility, packaging metadata and usability polish were
  completed. The original <= 1.5 MiB target is no longer met; the release profile keeps
  `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip = true`, `opt-level = "z"`.
- Baseline idle RSS (before hardening pass), tile 1896x1022 (compositor-provided size),
  prompt rendered, after first key (keymap parsed): 11,572 KiB (11.3 MiB) in the
  trimmed one-buffer phase. Target <= 12 MiB: met at baseline.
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
- Memory trims (extra shm buffers after ~250 ms idle, `malloc_trim(0)`, `madvise` over
  font mappings and clean read-only library/loader-cache pages) run only after ~600 ms
  without rendering, never on every event-loop iteration; writable/RELRO maps are skipped
  and dropped pages refault from page cache on demand; glyph bitmaps and shaped runs stay
  cached while focused, and are dropped on unfocused idle (they rebuild lazily).
- Cell = 24 bytes (`ch_attrs`, `fg`, `bg`, `link`, `cluster`, `ul_color` packed colors/attrs).
- Scrollback stored lazily as scrolled-off rows under a byte cap (evict oldest).
- Glyph raster cache per (style, gid), capped at 4096 entries and 8 MiB of coverage/
  color pixels; image decode cache capped at 32 entries and 8 MiB of RGBA; shaping cache
  capped at 256 entries (all cleared when full or on size/theme changes where
  applicable; image/glyph caches also trimmed on idle/unfocus).
- Per-row 64-bit hashes replace a full-frame shadow buffer for damage detection.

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
`wp_fractional_scale_manager_v1`, `wp_cursor_shape_manager_v1`, `wl_region` (opaque
region), `wl_output` (per-output integer scale fallback), `wl_data_manager` data source
for drag-out, `zwp_primary_selection_device_manager_v1`, `zwp_text_input_manager_v3`
(IME), `zwp_pointer_gestures_v1` (swipe tabs/scroll, pinch font zoom),
`ext_background_effect_manager_v1` (blur behind translucent surface when offered).

## Module map (actual files)

```
src/config.rs   defaults <- config file ($XDG_CONFIG_HOME/vesper/config or
                VESPER_CONFIG) <- VESPER_* env; parser + precedence + diagnostics +
                relative-to-config path resolution + tests
src/main.rs     entry point
src/a11y.rs     semantic accessibility tree (roles/names/states), focus
                announcements via spd-say/espeak or VESPER_SCREEN_READER_CMD
src/term.rs     vte::Perform handler, Screen/Terminal, packed Cell, scrollback,
                modes, SGR/CSI/OSC, selection text, base64 (unit tested)
src/unicode_tables.rs  generated Unicode 15.1 GCB/InCB/Extended_Pictographic ranges
src/pty.rs      forkpty spawn, nonblocking master, TIOCSWINSZ, SIGCHLD install/reap
src/font.rs     mmap font files, lazy faces per style, ab_glyph metrics/raster cache,
                synthetic style flags, recursive XDG/user/system font discovery, lazy
                outline fallback chain (Noto Sans Symbols 2/Noto Sans Symbols/Nerd
                Mono/CJK), drop_pages() madvise helper
src/render.rs   software renderer: premult ARGB, rect fills/borders, per-glyph blit,
                shaped-run cache + rustybuzz, selection/cursor/decoration lines,
                UI text primitive, palette/theme
src/input.rs    xkbcommon state, modifier queries, dead-key composition table, key event ->
                PTY byte encoding, unit tests with synthesized US keymap
src/math.rs     internal sin/cos/tan replacements so libm.so is not linked
src/url.rs      URL detection over visible rows (soft-wrap join, punctuation trim)
src/smart.rs    smart token classification (URL/path/file:line/email/hash/UUID/IP/...),
                logical-line and paragraph bounds for selection/actions
src/session.rs  persistent session daemon: Unix-socket control/data protocol, named
                PTY relay, raw replay log, list/kill, client attach/resize
src/wayland.rs  window/shm buffers, xdg-shell + decoration, input dispatch, tabs/splits
                model and layout, clipboard/selection state machines, poll event loop
```

## Data model

- `Screen`: cells, cursor, saved cursor, wrap_pending, scroll region, origin/insert/
  autowrap. Alternate screen is a second `Screen`. Scrollback lives on `Terminal` and
  only main-screen line feeds at full scroll region push rows into it.
- `Cell` (24 bytes): low 21 bits codepoint, upper 11 attr bits (bold, dim, italic,
  underline, blink, reverse, hidden, strike, wide-lead, wide-cont, wrapped); fg/bg
  packed as 2-bit kind + palette index or 24-bit RGB; `ul_color` holds kitty
  placeholder placement ids from SGR 58.
- `Tab { root: Node, focus: pane_id, cwd, zoomed }`, `Node = Leaf(id) | Split { axis, ratio, a, b }`.
  Layout in logical px with a configurable divider gap (`pane_gap` px); active tab's
  leaf rects cached in `pane_rects`; relayout computes rects for every tab (background
  tabs stay resized), zoom is per tab, then resizes each pane grid + PTY.
  `Ctrl+Shift+Enter` splits the focused pane and alternates left/right → top/bottom →
  left/right on each press, focusing the new pane.
  `Ctrl+Shift`+LMB on a divider walks the split tree to that node and drags its ratio
  (0.1..0.9), updating layout and PTYs live. Dragging a pane with the left mouse
  button into another pane swaps them as soon as the cursor enters it, unless a text
  selection drag has already extended past its anchor cell (selection wins); `Ctrl+Shift`+LMB
  starts an explicit pane drag previewing drop zones over sibling panes (edges dock
  left/right/top/bottom by splitting the target, center swaps on release).
  `Ctrl+Shift+N` cycles focus through panes in tree order. `tab_bar` controls strip
  visibility; `inactive_dim` dims foreground text in unfocused panes;
  `focus_follow_mouse` moves pane focus on hover; `line_height` scales row metrics.
  `--restore` serializes the tab split tree, focus, zoom and per-pane cwds to
  `$XDG_STATE_HOME/vesper/layout` on clean exit and reloads it at startup.
- Selection uses history coordinates `(line, col)` where lines index scrollback then
  active screen; rendering and text extraction share `Terminal::line_cells`. Linear
  selections span rows; block (Alt+drag) selections keep row range and column range and
  render/extract per row. Copy mode adds word/paragraph motions, linewise/block modes and
  an edit-before-copy modal. Right-click action menus and URL hint overlays are drawn
  last over panes. Reflow is a two-pass streaming transform: pass 1 maps source rows and
  the cursor without copying cells, pass 2 rebuilds one logical line at a time into a
  reusable chunk buffer and pushes output rows straight into scrollback or the screen.

## Rendering pipeline

PTY bytes -> `vte::Parser` -> `Terminal` mutates grid -> pane dirty -> loop renders
into a free shm buffer -> `wl_surface.attach/damage_buffer/commit`.
Buffer release clears `busy` only; redraws happen on dirty input/output, not on every
release (no idle busy-loop). Compositors such as KWin hold the current buffer until the
next commit replaces it, so the pool rotates two live buffers (allocate another when
the only one is busy) instead of waiting for a release before committing; the second
buffer is trimmed after ~250 ms idle to keep idle RSS at one buffer. Stale-size buffers
are destroyed on release. The active frame is rasterized into a shm buffer and compared
row-by-row against per-row hashes of the previous committed frame; damage_buffer covers
the changed row spans, falling back to the full frame on first draw/resize. Partial
repaints skip the full-frame hash: damage comes from the repainted row bands (hashes
refreshed inside bands only), the last committed buffer is reused when free, and
signature/changed-row vectors are recycled App-owned scratch. No full-frame
shadow copy is retained. Panes with DEC 2026
synchronized output skip their content updates for up to 1.5 s (other panes/UI keep
drawing), then force a draw and clear the mode; focus/tab changes reset it. URL hint mode
underlines detected URLs and draws single-cell hint badges on top (capped at 36; status
message reports visible/total).

Text pass: per-row backgrounds first (selection/cursor/reverse/colors with alpha on
default bg only), then foreground runs. Runs of same style/fg without cursor/wide cells
up to 128 bytes are shaped with rustybuzz and cached; glyphs are positioned by input
cluster on the cell grid (cell_w multiples, not raw shaping advances) so monospace text,
ligatures, cursor and selection stay aligned without adjacent glyph overlap. Wide lead
cells render standalone and skip continuation cells; cursor on a wide cell draws the
inverted glyph inside the block. Underline/strike are rects; dim scales fg by 2/3;
`inactive_dim` blends unfocused pane foreground toward the pane background (unless it
is the cursor). Theme tokens expose surface/surface2/hairline/text_dim/accent for
chrome, borders, cheatsheet/palette panels and focus accents; line height comes from
`FontSet.line_height` applied when building/reloading the renderer.
Characters missing from the primary face resolve through
lazy outline fallbacks (Noto Sans Symbols 2, Noto Sans Symbols, Nerd Font Mono) in wide,
single-cell, reverse/cursor and UI paths; fallback cells break shaping runs. Uncovered
glyphs render glyph 0 (tofu); color bitmap emoji use Noto Color Emoji PNG strikes when installed.

## Event loop

Single loop in `wayland.rs::run_window`:
1. `dispatch_pending`; portal pump; IME cursor rect; clipboard owner sync; flush pane
   writes.
2. Read dead/EOF PTYs; draw if dirty and window configured and a buffer is free; drain
   `pending_close` only after drawing/committing the final frame; flush connection.
3. `prepare_read`; build pollfds: Wayland fd, timerfd, optional portal D-Bus fd, each pane
   PTY (POLLIN, plus POLLOUT when output queued); timeout from next cursor-blink (only
   when blinking is enabled for focused pane), per-pane sync timeout, status expiry, key
   repeat, drag autoscroll, buffer trim, idle trim or foreground-process name poll deadlines.
4. `poll`; read Wayland guard if readable; read PTYs on POLLIN/HUP/ERR; tick if timerfd
   fired or any deadline passed (checked both before dispatch and after poll, so a flood
   of Wayland events can't starve key repeat); handle portal fd.
5. Tick handles cursor blink (530 ms, only while focused and enabled), per-pane DEC 2026
   timeout, key repeat from `wl_keyboard.repeat_info` or config overrides, selection
   auto-scroll, foreground process-name polling for tab titles, and idle-only memory
   trimming. On clean exit with `--restore`, the layout is saved before PTYs terminate.
6. `waitpid(-1, WNOHANG)`; mark matching panes exited and keep draining their PTY until
   EOF/EIO, so short-lived `-e` commands flush all output before the pane closes (last
   pane closes the window after its final frame is committed).

Keyboard: xkbcommon keymap from `wl_keyboard.keymap` fd (`new_from_fd`), modifiers via
`update_mask` and `update_key`, XKB Compose table for Multi_key sequences and dead keys
with an expanded built-in table (incl. Vietnamese) plus spacing-accent fallback and
status-bar dead-key hint; plain clipboard copy/paste with no confirmation layer;
kitty keyboard protocol
(flags 1/2/4/8/16 including event types and alternate keys), application keypad SS3,
Alt+Ctrl ESC prefix, command registry shared by configurable keybindings
(`key_<id> = chord`), command palette, and modal search/copy modes; everything else is
encoded (`xterm-256color` sequences, app cursor mode, ctrl/alt mapping) and queued to
the focused pane. Scrollback search is Unicode-aware, joins soft wraps, maps wide cells,
supports case-sensitive/whole-word/POSIX ERE regex options, and optional all-pane/tab
scope; copy mode provides vi-style navigation,
logical `$` line ends, selection and scroll-into-view; pane scrollback pans draw a thumb
indicator in a reserved gutter. The key-bindings overlay (`Ctrl+Shift+?`), cheatsheet
panels (scrollable via Up/Down/j/k/PgUp/PgDn when the list exceeds the window),
and export-scrollback command are drawn/keyed through the same modal registry;
export writes full scrollback (soft-wrap joined) under `$XDG_STATE_HOME/vesper/`.
Clipboard: own selection is served from memory on paste;
foreign pastes use a pipe with a 500 ms nonblocking-with-poll timeout so a stuck owner
cannot hang the UI; paste goes straight to the focused pane with no confirmation
prompt. IME commit strings are routed to active modals or the PTY;
delete-surrounding is applied to modal queries and bounded elsewhere.
Bulk close commands honor `confirm_close`; action/tab menus support keyboard and wheel
selection; modal wheel events never leak to panes; copy/paste/zoom actions report status
feedback. Startup surfaces collected config diagnostics via the status bar.

## Tests & verification

- `cargo test`: 186 unit tests — VT printing/wrap, scrollback, cursor/erase, SGR, alt screen,
  Unicode marks/progress/iterm2 inline images, DECRQSS/DECALN/DECSTR/XTVERSION/
  XTGETTCAP, custom tab stops, rectangular erase/fill/copy, DECRQCRA checksums,
  DECSCA protection and selective erase, DECBKM/LNM/DECNKM, XTSAVE/XTRESTORE,
  OSC 22 pointer shapes, title stack, SGR 53 overline, styled underlines,
  G0-G3 character sets/DEC special/UK, DECSERA selective rectangle erase, OSC 633,
  XTQMODKEYS, iTerm2 user variables/badges, gruvbox/solarized/dracula/nord/
  catppuccin-mocha/tokyo-night schemes, search scope toggle, notification clear-all,
  pane resize commands, left/right margins (DECLRMM/DECSLRM), reverse video (?5),
  reverse wraparound (?45), alternate-screen wheel mode (?1007), window/title CSI t
  reports, search match counter/clear, pane swap, last-tab and rename-tab commands,
  split equalization,
  wide chars and wide-pair edit invariants (1-col insert, overwrite, ICH/DCH/ECH),
  resize/cap, reflow widening/narrowing/scrollback/cursor mapping, selection
  text/block columns and last-line trim, OSC title/52/7/10/11/4/104 palette & color
  overrides, DECSCUSR cursor styles, DSR/DA replies, mouse mode parsing, mouse report
  encodings (SGR + legacy + UTF-8 + urxvt), modern modes (DEC 2026, kitty keyboard,
  1005/1015/1016), combining-mark attach and dead-key expansion/fallback, PTY
  spawn/EOF and SIGTERM flag, kitty CSI-u event types/alternate keys/release, app
  keypad, Alt+Ctrl prefix, renderer premult/palette, theme scheme presets, shaped grid
  positions, xkb typing/modifiers, raw modifiers without keymap, special keys, config
  parsing/clamping/env precedence/relative-to-file paths/colors/diagnostics/theme
  auto/scheme/keybindings, portal D-Bus message/variant decoding and reply-expected
  flags, URL detection (www, punctuation trim, soft-wrap join), smart token
  classification/trim and wrapped search (Unicode/wide columns), logical
  line/paragraph bounds, glyph fallback, keybinding tokens (F-keys/nav/keypad), UI
  fit_text/shell arg splitting, parser/reflow fuzz invariants, golden-frame render
  snapshot, split/drop/docking geometry, layout save/restore roundtrip and validation,
  search options (case/whole-word/regex), scrollback export text, pane gap divider
  math, config parsing of layout/theme settings, binding parse/override (including
  punctuation chords like `ctrl+shift+?`), command palette filter, regex validation
  errors, polish selection/footer/scheme/tab-bar helpers, libm replacement accuracy.
  All pass.
- Shutdown: SIGTERM/SIGHUP handlers set an exit flag that interrupts poll; the loop exits
  cleanly, sends SIGHUP to each pane process group, closes PTY masters and reaps children.
  With `--restore`, layout state is serialized before pane shutdown.
- Manual Wayland verification: configure/buffer commit logs, rendered frame dumps
  (screenshots via temporary debug PPM, removed) for colors, bold/italic faces,
  ligatures, unicode, split panes with focus border and tab strip, server-side
  decoration negotiation, light theme + padding, fractional scale 1.5 (990x1533 buffer
  for 660x1022 logical), primary-selection offer events, clean exit when shell exits,
  and isolated-sway pointer drags for selection-over-swap precedence and pane swapping.

## Known gaps / next steps

1. Fullscreen 1080p trimmed idle RSS is 11.4-11.7 MiB in the headless 1920x1080 mock
   (target <= 12 MiB met); cursor blink/active frames still transiently rotate a second
   shm buffer (HWM ~23.9 MiB), and fractional scale multiplies the buffer cost. Blink
   flips are cheap: the previous frame is reused and only cursor/blink rows repaint
   (`blink_pending` partial draw, full-draw fallback on any other change). Plain
   frames likewise repaint only rows whose signature changed (cells + theme/
   palette/query colors + cursor + blink state, per pane): full-screen TUIs
   that redraw the whole screen per keystroke skip shaping/blitting unchanged rows.
   `ligatures = false` skips rustybuzz shaping entirely (per-cell glyphs).
   Session daemon: named sessions keep local PTY masters in a background `--daemon`
   process; multiple clients attach concurrently via control + data Unix sockets (input
   shared, output broadcast to all data clients), resize via control messages, replay a
   capped raw log on attach, and detach independently on window close/terminate.
2. Per-output transform is applied via surface buffer transform. Integer scale follows
   the most recently entered output; fractional scale is compositor-driven per surface.
3. Color bitmap emoji (Noto Color Emoji), sixel and kitty/vesper graphics (chunked APC,
   PNG/raw RGB/RGBA, image/placement ids, source crops, z-order, delete selectors,
   animation frames with alpha/replace composition, gap/loop/client-frame controls and
   `N=1` transient hints, `U+10EEEE` placeholder grids with row/column/MSB diacritics,
   inherited values, virtual placements and underline-color placement ids, full 24-bit
   sixel palettes, regular-file and POSIX-shm payload transmission with offset/size,
   indexed palette formats, image numbers, relative placements, temporary-file medium,
   feature-query replies), grapheme-aware UI text width/truncation with ASCII cell fast
   path, grouped OSC 133 prompt entries with cmdline extraction and
   automatic shell hooks, and grapheme clusters (combining/spacing marks, Hangul
   jamo/syllables, prepend, Extended_Pictographic ZWJ boundaries, emoji
   modifiers/regional indicators/keycaps/tag sequences, variation selectors, and
   InCB linker/virama conjuncts with ZWNJ breaks) are supported; rare script-specific
   Unicode table edge cases remain approximate; alt screen is
   clipped instead of
   reflowed. IME uses text-input-v3 when offered, inline preedit at cursor. Touchpad
   swipe/pinch gestures use `pointer-gestures-v1` when offered; horizontal wheel reports
   to mouse-aware apps and otherwise switches tabs (Shift scrolls scrollback);
   vertical/horizontal swipe actions are line-based.
4. Config palette edits persist back to the active config file (comments preserved).
5. Scrollback fills the 1 MB cap -> RSS grows up to +1 MiB over the idle numbers.
6. Tab detach forks the process and runs a fresh Wayland window on the inherited panes
   (running PTYs survive), closing the old connection fd in the child rather than using
   an IPC daemon; no reattach across separate processes.
