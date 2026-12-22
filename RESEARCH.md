# wisp audit: missing features, defects, and UI/UX issues

Static audit of `/mnt/shared/Projects/ai-apps/wisp` at commit `3d7721d` (2026-12-21).
Read all 11 `src/*.rs` files (~10.9k lines), `README.md`, `DESIGN.md`, `ROADMAP.md`,
`config.example`, `Cargo.toml`, `wisp.1`, `wisp.ti`, `wisp.desktop`, `PKGBUILD`,
`.SRCINFO`, `.cargo/config.toml`, and git history (3 commits). Checked the existing
`target/release/wisp` (1,496,528 bytes, matches README.md:161) with `ldd`, and counted
62 `#[test]` functions. No code was changed; no GUI session was run.

Legend:
- `[confirmed]` — directly visible in the cited code path (may still need runtime repro).
- `[not implemented]` — absent from code/docs by inspection.
- `[unclear]` — suspicious, needs live-environment verification before acting.
- Severity: Critical > High > Medium > Low.

## Executive summary

- Strong scope for a 1.4 MiB terminal: tabs/splits, search, copy mode, smart tokens,
  URL hints, portal theme, fractional scale, IME, mouse modes, 62 unit tests are real.
- Two crash/data-loss bugs stand out: a wide-char + insert-mode out-of-bounds panic in
  `term.rs`, and closing a pane on child exit without draining its PTY (breaks `-e`).
- DEC 2026 synchronized output is global: one stuck pane freezes rendering for all
  tabs/panes. Clipboard paste does a blocking read with no timeout and can hang the UI.
- Wayland portal code sets D-Bus header flag `NO_REPLY_EXPECTED` on replies it awaits
  (`syscolor.rs:390`); if the bus honors it, auto theme is broken. Needs a live-bus test.
- Smart actions use wisp's cwd, not the pane cwd (`OSC 7` is tracked but unused), and
  "Open in editor" spawns terminal editors with `/dev/null` stdio.
- README/man promise `Ctrl+Shift+Arrows` pane focus (not implemented) and
  `Alt+Shift+Arrows` resize (only horizontal axis is ever changed).
- Pane zoom + keyboard focus change desynchronizes drawing from input; background tabs
  are not resized until focused; font discovery uses hardcoded paths that miss common
  distro layouts and abort startup with a stderr-only error.
- Per-loop `malloc_trim` + `/proc/self/maps` scan + `madvise` of font/library pages runs
  on every event-loop iteration, causing repeated refaults during normal use.
- Bell is parsed but never consumed (silent), SGR blink is parsed but never rendered,
  cursor blink is fixed 530 ms with no off switch, and steady cursors still trigger a
  full-frame redraw every 530 ms.
- Missing features vs ROADMAP: OSC 8/133/4/12/notifications, DnD, damage/dirty-row
  rendering, per-output scale/transforms, color emoji/ZWJ, sixel/kitty graphics,
  config reload, custom palettes, fullscreen/window controls, and more (Section 1).
- Packaging/docs drift: unused `wisp.ti` (TERM is hardcoded `xterm-256color`), no
  LICENSE/CI/lint config, questionable PKGBUILD runtime deps, stale ROADMAP/DESIGN claims,
  and no committed Wayland/mock test harness despite DESIGN.md section "Tests".

## 1. Product/feature gaps: promises vs code

### 1.1 Documented claims that are false, broken, or stale `[confirmed]`

- `Ctrl+Shift+Arrows` moves pane focus: promised in `README.md:99` and `wisp.1:44`;
  `handle_shortcut` has no arrow-focus branch (`src/wayland.rs:2138-2183`) and
  `CMD_TABLE` has no such binding (`src/wayland.rs:259-290`). Only `Ctrl+Shift+N`
  cycles panes (`src/wayland.rs:265,2192`).
- `Alt+Shift+Arrows` resizes the split: promised `README.md:102`; every arrow key calls
  `resize_split(Axis::LeftRight, ...)` (`src/wayland.rs:2160-2168`). Vertical splits
  and Up/Down arrows are no-ops (`adjust_parent_split` rejects axis mismatch,
  `src/wayland.rs:566-583`).
- "Admin/config relative paths expand": `config.example:2` says "Relative / ~ paths
  expand"; code only expands a leading `~/` (`src/config.rs:277-286,298`) and leaves
  relative paths relative to the process cwd, not the config file.
- Man page says "customizable color schemes" (`wisp.1:12`): only four fixed presets
  exist (`src/config.rs:12-18`, `src/render.rs:99-173`); there is no palette config.
- `README.md:117-118` says drag a tab out of the strip detaches it; code refuses when
  there is only one tab (`src/wayland.rs:1322`). Detach also re-runs startup config, so
  manual theme/scheme/font-zoom changes are lost in the new window
  (`src/wayland.rs:1321-1370`, `src/wayland.rs:3553-3579`).
- DESIGN fallback-chain description is stale: lists only Noto Symbols 2/Noto Symbols/
  Nerd Mono (`DESIGN.md:114-115,175-177`), missing the CJK/broad fallback added in
  `src/font.rs:272-323` and described accurately in `README.md:70-75`.
- DESIGN claims "Headless mock-Wayland verification" and temporary PPM screenshot
  verification (`DESIGN.md:225-231`); no mock harness, PPM code, or integration test is
  committed (grep finds only doc text; Wayland tests cover pure helpers only,
  `src/wayland.rs:4377-4476`).
- ROADMAP is stale: "watcher for PTY errors" listed as next (`ROADMAP.md:26`) but later
  marked done (`ROADMAP.md:75`); "swap panes, divider drag" listed under LATER
  (`ROADMAP.md:54`) though described as shipped (`README.md:110-113`, `DESIGN.md:142-147`);
  `.desktop + icon` listed as next (`ROADMAP.md:39`) though desktop file ships
  (`README.md:83`) with no icon asset in the repo.
- README says config unknown keys/bad values print warnings (`README.md:136-137`):
  true for file keys (`src/config.rs:139-207`), not for `WISP_*` env values, which are
  silently ignored on parse failure (`src/config.rs:217-275`).

### 1.2 Not implemented (roadmap/expected terminal features) `[not implemented]`

- OSC handlers only cover 0/1/2 title, 7 cwd, 10/11 color query/set, 52 clipboard
  (`src/term.rs:1165-1224`). Missing: OSC 4/104 palette, OSC 8 hyperlinks
  (`ROADMAP.md:47`), OSC 9/777/99 notifications (`ROADMAP.md:49`), OSC 12 cursor color,
  OSC 22 pointer shape, OSC 133 shell integration (`ROADMAP.md:48`). OSC 52 selectors
  are ignored (`let _ = sel` at `src/term.rs:1190`).
- CSI gaps: no DECRQM replies, XTWINOPS/window ops, DECSCA, cursor back-tab (`CSI Z`),
  CHT (`CSI I`), modifyOtherKeys (and it corrupts SGR; see R11), underline styles
  (`4:2/4:3`), underline color (`58`), overline (`53`), font select (`10-19`).
  Ignored actions: `g q t p ! ~` (`src/term.rs:1142`).
- DEC private modes only 1/6/7/25/47/1047/1048/1049/2004/2026/1005/1015/1016/
  9/1000/1002/1003/1006 (`src/term.rs:796-838`). Missing: focus events 1004, cursor
  blink mode 12, grapheme clustering 2027, alt-scroll disable 1007, DECCOLM, reverse
  video 5, app keypad via DECSET 66. DnD is a roadmap item (`ROADMAP.md:50`).
- No visual bell/urgency/desktop notifications (`ROADMAP.md:49`; `bell` never read,
  see R10); no DnD of files/text/uris (`README.md:187`, `ROADMAP.md:50`); no
  fullscreen/maximize/minimize or CSD window buttons (no fullscreen command in
  `src/wayland.rs:259-290`; Configure states ignored at `src/wayland.rs:4129-4140`).
- No custom colors/palette config, no cursor-blink disable, no bell setting, no key
  repeat setting, no initial window size/geometry option (settings struct only has
  `font,font_size,alpha,padding,theme,scheme,scale,scrollback_kb,shell,key_*`,
  `src/config.rs:49-62`; `init_w/init_h` hardcoded 1200x720, `src/config.rs:302-303`).
- No config reload or settings UI/command: only `--config` at startup
  (`src/wayland.rs:3546-3551`); no reload signal/command (only SIGTERM/SIGHUP exit,
  `src/pty.rs:213-228`; command list `src/wayland.rs:259-290`).
- No grapheme clusters/ZWJ, color bitmap emoji, sixel/kitty graphics, alt-screen
  reflow, per-output scale/transforms/hotplug, blur, damage rects/dirty rows,
  scrollback line numbers (all acknowledged in `README.md:177-190`,
  `DESIGN.md:233-246`, `ROADMAP.md:46-61`; code confirms: combining marks only,
  `src/term.rs:1463-1480`; alt screen clipped resize, `src/term.rs:264-269,1271-1292`;
  full-buffer damage, `src/wayland.rs:1769`; single output scale,
  `src/wayland.rs:694-696,3952-3958`).
- No fontconfig/family selection: `font` must be a path, search is hardcoded
  (`src/font.rs:347-386`; document says no fontconfig, `README.md:157`).
- No multiline paste confirmation and no OSC 52 policy/disable switch
  (`src/wayland.rs:153-163,2513-2549`; `src/term.rs:1181-1196`).
- No pane move between tabs (dock only within active tab, `src/wayland.rs:1229-1245`);
  no scrollbar dragging (indicator only, `src/wayland.rs:1707-1725`).
- No interactivity/accessibility exposure (all UI drawn into `wl_shm`; no AT-SPI,
  no cursor-blink disable, no high-contrast option; render path `src/render.rs:390-625`).

## 2. Ranked findings by area

### A. Robustness, correctness, data loss

**R1 [Critical][confirmed] Out-of-bounds write / process abort on 1-column pane with
wide char + insert mode**
- What: `puts` in insert mode copies `w` cells into the row without clamping the loop
  to `cols` (`src/term.rs:582-594`). For a wide char (`w=2`) when `cols==1` (and
  autowrap linefeeds or autowrap-off sets cx=0, `src/term.rs:562-576`), `k=1` writes
  `row_start+1`; on the bottom row that is `cells.len()` -> panic. Release uses
  `panic = "abort"` (`Cargo.toml:19`).
- Reachable: `sync_pane_sizes` forces min cols to 1 (`src/wayland.rs:1125-1126`);
  a narrow split pane (window clamped to 200 px, `src/wayland.rs:1154-1156`, laid out
  by `layout_node` with min widths/ratio 0.1, `src/wayland.rs:359-382,436-449`) or
  `font_size=96` + `padding=64` (`src/config.rs:290,304`) yields 1 col. Insert mode
  `CSI 4 h` is parsed at `src/term.rs:788`.
- Impact: malformed/untrusted PTY output kills the whole terminal (all tabs/panes);
  even off the bottom row it corrupts the next row's cell.
- Fix: clamp insert slice/loop to `row_end`/`cols` (and never emit wide pair when
  `cols < 2`); add a regression test with cols=1, insert mode, `中`/emoji at bottom.

**R2 [Critical][confirmed] Pane closed on child exit before draining PTY; output loss
with `-e` and short-lived children**
- What: on `SIGCHLD`/EINTR `poll` returns negative and the loop skips both timer and
  PTY reads (`src/wayland.rs:3859-3865`) yet always runs `reap_children` and
  `close_pane` for exited pane pids (`src/wayland.rs:3906-3912`). `close_pane` removes
  the `Pane`, dropping `Pty` and closing the master (`src/pty.rs:183-187`) while
  `read_pane` (`src/wayland.rs:2593-2627`) never ran. Even on the normal path a pane
  is closed as soon as waitpid reports exit, regardless of unread PTY bytes.
- Impact: `wisp -e 'echo hi'` and final output before shell exit can disappear; last
  pane exit closes window instantly with no exit status/error view.
- Fix: decouple child-exit from pane-close; keep reading PTY until EOF/EIO plus a
  drain grace loop before closing; consider keeping pane with "process exited (code)"
  state or at least closing only after PTY drain.

**R3 [High][confirmed] DEC 2026 synchronized output freezes rendering globally, with no
timeout and across tabs**
- What: `sync_block = any pane.term.sync_output` (`src/wayland.rs:3802-3808`); while
  true, `draw()` is skipped for every pane/tab and all UI overlays/title updates.
  `sync_output` is set by `CSI ?2026h` and only cleared by `?2026l`/pane close
  (`src/term.rs:154,829`).
- Impact: any app (including one in a hidden background tab) that sets 2026h and hangs
  or forgets to reset makes the whole window appear frozen indefinitely; input still
  queues to PTY invisibly.
- Fix: gate only the specific pane's content while allowing other panes/UI to draw;
  reset on pane focus/tab switch/close; add a safety timeout (e.g. 1-2 s).

**R4 [High][confirmed] Blocking clipboard/primary paste read can hang entire UI**
- What: paste allocates a pipe, calls `offer.receive`, flushes Wayland, then does a
  blocking `read_to_end` capped at 1 MB+1 (`src/wayland.rs:2526-2548`, primary
  duplicate `src/wayland.rs:2934-2957`). No timeout/nonblocking handling; if the
  clipboard owner never writes or never closes its fd, read blocks forever inside the
  single-threaded event loop.
- Impact: a slow/malicious clipboard owner freezes wisp (no redraw/input) when user
  pastes; compositor sees unresponsive client.
- Fix: nonblocking pipe + poll/deadline (~500 ms-2 s), bounded total bytes, retry/
  cancel; never block the event loop.

**R5 [High][unclear] D-Bus header `NO_REPLY_EXPECTED` set on calls whose replies are
awaited**
- What: `build_call` sets header flags byte `v[3] = 1` (`src/syscolor.rs:388-390`),
  which is `DBUS_MESSAGE_FLAG_NO_REPLY_EXPECTED`. `open_bus` awaits reply to `Hello`
  (`src/syscolor.rs:283`) and `connect` awaits reply to portal `Read`
  (`src/syscolor.rs:74,181-217`). Unit tests hand-build replies with the same helper
  (`src/syscolor.rs:629-695`), so they don't exercise real bus/service behavior.
- Impact if honored by dbus-daemon/xdg-desktop-portal (GDBus): Hello or Read times out;
  `Portal::connect` fails or `Read` is suppressed and theme auto starts dark / misses
  initial light scheme. Live-bus verification needed.
- Fix: set flags to 0 for method calls expecting replies (or drop waiting for Read and
  rely on signals); add a real-session-bus integration test.

**R6 [High][confirmed] Relative path smart actions resolve against wisp's cwd, not the
pane's cwd (OSC 7 cwd is tracked but unused)**
- What: `open_url` spawns `xdg-open` with no `current_dir` (`src/wayland.rs:855-862`);
  action-menu Open only `expand_tilde`s (`src/wayland.rs:2448-2454`), Ctrl+click same
  (`src/wayland.rs:3168-3178`), editor spawn does not set cwd (`src/wayland.rs:2471-2492`).
  Pane cwd from OSC 7 is stored (`src/wayland.rs:2568-2570`, `src/wayland.rs:89,108`)
  and used only for new panes (`src/wayland.rs:1170-1172`).
- Impact: Ctrl+click/Open on `src/main.rs:42` or relative paths fails unless wisp itself
  was launched from that directory; desktop launch means cwd is typically HOME. Initial
  shell cwd is forced HOME anyway (`src/pty.rs:72-84`, `src/wayland.rs:3658`).
- Fix: resolve relative Path/FilePos targets against `Pane.cwd` (or tab cwd) and pass
  `Command::current_dir(...)`; fall back to `HOME` only if unknown.

**R7 [High][confirmed] "Open in editor" spawns terminal editors with null stdio**
- What: `open_in_editor` runs `$VISUAL`/`$EDITOR` with stdin/stdout/stderr set to
  `/dev/null` (`src/wayland.rs:2471-2493`). Most `$EDITOR` defaults (`vim`, `nano`,
  `helix`, `emacs -nw`) require a TTY and exit/fail silently. `Command::split_whitespace`
  cannot handle quoted args; line argument is always `+N` (wrong for VS Code `--goto`).
- Impact: "Open in editor" smart action effectively broken for typical setups; no error
  feedback because stderr is discarded and spawn result ignored.
- Fix: spawn terminal editors inside a new pane/window (with working dir) or detect GUI
  editors; preserve stderr/notify failure; document expected editor command forms.

**R8 [High][confirmed] Font discovery is hardcoded and can fail startup silently from
desktop; bad custom font is silent**
- What: default search only checks `/usr/share/fonts/TTF`, `/usr/share/fonts`,
  `/usr/share/fonts/truetype` with exact filenames `CaskaydiaCoveNerdFontMono-*.ttf`,
  `AdwaitaMono-*.ttf`, `LiberationMono-*.ttf` (`src/font.rs:364-384`). It ignores
  `~/.local/share/fonts`, `/usr/share/fonts/truetype/liberation/` etc. When none match,
  `Renderer::new` fails (`src/wayland.rs:3573-3574`) and main only prints to stderr
  (`src/main.rs:69-71`). A configured `font` path that does not exist silently falls
  through to default search (`src/font.rs:347-363`), as do missing bold/italic faces
  (`src/font.rs:138-159`).
- Impact: on Debian/Ubuntu/other layouts without those exact paths, wisp refuses to
  start when launched from a desktop with no visible error; typo in config silently
  changes font.
- Fix: recursive scan of XDG font dirs + `~/.local/share/fonts`, or optional
  fontconfig lookup; report missing configured font and missing family on stderr/UI;
  never silently substitute a bad custom path.

**R9 [Medium][confirmed] Wide-character grid corruption when overwriting/erasing/deleting
cells**
- What: writing a cell over a wide lead/continuation does not clear the partner
  (`src/term.rs:596-606`); ICH (`@`), DCH (`P`), ECH (`X`) copy/erase cells without
  normalizing wide pairs (`src/term.rs:1049-1093`). A stale `A_WIDECONT` cell remains
  and is skipped by extraction (`src/term.rs:1447-1454`) and URL/smart row scans
  (`src/url.rs:97-103`, `src/smart.rs:31-34`).
- Impact: editing lines with CJK/emoji in shell/vim leaves orphaned halves, overlapping
  glyphs, shifted copied text, wrong selection/physical cursor mapping.
- Fix: row mutation helper that fixes/clears wide partner whenever a cell is overwritten,
  erased, inserted, deleted, or scrolled; add fuzz invariant that wide lead/cont pair.

**R10 [Medium][confirmed] Combining marks are dropped at line end, after wide chars,
and for all but 10 hardcoded marks**
- What: `attach_mark` ignores marks when `wrap_pending` or `cx==0`, and `compose_mark`
  returns None for unknown pairs (`src/term.rs:517-528,1463-1480`); a mark after a wide
  character attaches to the continuation cell whose `ch()` is space, so it is dropped.
  README describes combining marks as approximated (`README.md:181-183`) but silent
  loss on the last column/wide base is a concrete bug.
- Impact: Vietnamese/Indic/decomposed Unicode input displays without diacritics; no
  feedback.
- Fix: keep base+mark fallback (store mark or zero-width fallback) and attach to wide
  lead; prefer XKB compose for dead keys too.

**R11 [Medium][confirmed] Misc terminal protocol errors: modifyOtherKeys leaks into
SGR; DSR/DA wrong; LNM disables autowrap; DECSTBM resets origin**
- What: `csi` calls `self.sgr(params)` for action `m` regardless of intermediates
  (`src/term.rs:1111`), so `CSI > 4;2 m` (modifyOtherKeys) sets underline+dim.
  DSR `6` ignores private `?` and answers `CSI row;col R` instead of `?row;colR`
  (`src/term.rs:1114-1124`). DA1 claims capabilities not implemented: 132 cols,
  printer, DRCS, NRCS, technical chars, windowing, horizontal scroll, color
  (`src/term.rs:1125-1131`; params `1;2;6;7;9;15;18;21;22`). Non-private mode 20 sets
  autowrap=false regardless of enable value (`src/term.rs:784-794`). DECSTBM sets
  `origin=false` (`src/term.rs:1096-1107`) although DECSTBM should not reset DECOM.
- Impact: apps probing terminal capabilities or enabling modifyOtherKeys get wrong
  behavior; origin mode silently breaks after apps set scroll margins.
- Fix: ignore unhandled intermediates; reply `?` for private DSR; advertise only
  implemented DA features; keep origin mode; implement LNM or ignore mode 20.

**R12 [Medium][confirmed] Cursor shape protocol request sent with serial 0 before
pointer enter / without pointer focus**
- What: `update_cursor_shape` sends `set_shape(pointer_enter_serial, ...)`
  (`src/wayland.rs:2982-3036,3033`). It is called from `set_scale` (preferred scale /
  output scale events, `src/wayland.rs:1441-1442`, `src/wayland.rs:3952-3966`) and from
  keyboard modifier events (`src/wayland.rs:4207-4209`) even if pointer never entered;
  `pointer_enter_serial` starts 0 (`src/wayland.rs:3726`) and `cursor_dev` can already
  exist from seat capabilities (`src/wayland.rs:4161-4166`).
- Impact: protocol misuse; compositor may ignore or disconnect client depending on
  strictness; cursor shape state can be set before surface focus.
- Fix: track pointer focus and valid enter serial (`Option<u32>`), clear on Leave, only
  call `set_shape` when focused with that serial.

**R13 [Medium][confirmed] Unbounded compositor configure size / multiply overflow in shm
buffer allocation**
- What: `on_configure` accepts arbitrary positive width/height from xdg_toplevel with
  only a lower clamp 200x100 (`src/wayland.rs:1147-1160`); `make_buffer` computes
  `(w as usize)*(h as usize)*4` unchecked (`src/wayland.rs:1009-1027`), `buf_size`
  rounds/casts f32 to i32 (`src/wayland.rs:1038-1040`). A degenerate/buggy compositor
  sending huge extents can overflow/wrap the allocation size or panic in slice fills.
- Impact: low-likelihood trusted-compositor robustness issue; malformed configure can
  crash/allocate absurd memory instead of graceful failure.
- Fix: sanity cap dimensions (e.g. 32768 or checked_mul/fit), return/log allocation
  errors, ignore insane configures.

**R14 [Low][confirmed] Minor PTY issues: 25-byte write from 24-byte literal; silent cwd
fallback**
- What: `libc::write(2, b"wisp: exec shell failed\n".as_ptr(), 25)`: literal is 24
  bytes (verified), so one byte past static is read on exec failure (`src/pty.rs:94`).
  Invalid `--cwd`/configured cwd silently falls back to HOME, no error
  (`src/pty.rs:72-84`).
- Impact: garbage byte on exec failure; user typo in `--cwd` silently ignored.
- Fix: use `msg.len()`, report chdir failure via child stderr (and/or validate parent).

### B. UI/UX: rendering, fonts, themes, cursor, layout

**U1 [High][confirmed] Pane zoom + focus cycling breaks view/input mapping; zoom is
window-global, not per-tab**
- What: `cycle_focus` changes `tab.focus` without calling `relayout`
  (`src/wayland.rs:1395-1409`); when `zoomed`, `relayout` maps only the old focused
  pane (`src/wayland.rs:1104-1110`). Result: input goes to the new focus pane while the
  old pane remains drawn (no cursor on either). `zoomed` is an App field
  (`src/wayland.rs:720`) not reset by `select_tab`/`cycle_tab` (`src/wayland.rs:805-819`)
  and applied to whichever tab is active in `relayout`, so switching tabs while zoomed
  unexpectedly hides all but one pane of the new tab.
- Impact: visible terminal freezes/disappears from user's perspective; keyboard input
  appears dead; zoom leaks across tabs.
- Fix: call `relayout()` in `cycle_focus`; store zoom per-tab or reset on tab switch;
  test focus cycle under zoom.

**U2 [High][confirmed] Advertised pane keybindings broken/missing**
- What: `Ctrl+Shift+Arrows` focus is absent (README.md:99, wisp.1:44;
  `src/wayland.rs:2138-2183`). `Alt+Shift+Arrows` always changes
  `Axis::LeftRight` (`src/wayland.rs:2160-2168`), so Up/Down and vertical splits do
  nothing. Direction for Up/Down should apply `Axis::TopBottom` (and Up decrease,
  Down increase ratio).
- Impact: keybindings users read in README/man do not work; keyboard-only pane
  management is limited to cycling and splits, and vertical resize is impossible via
  keys.
- Fix: wire Ctrl+Shift+arrows to prev/next pane (or bind default chords); map Up/Down
  to TopBottom in Alt+Shift handler; add binding tests.

**U3 [Medium][confirmed] Steady cursor still triggers full-frame redraw every 530 ms;
blink fixed, no disable**
- What: `tick` always sets `blink_at = now + 530` and `needs_render = true` when
  focused, even when `cursor_blink()` is false (`src/wayland.rs:2631-2640`);
  `next_deadline` always includes `blink_at` while focused (`src/wayland.rs:2702-2717`);
  draw always damages the entire buffer (`src/wayland.rs:1767-1772`). No config/CLI
  option to stop blink or redraw only cursor cell.
- Impact: constant CPU wakeups and full 1080p software redraw every half second while
  focused (battery/CPU), even for DECSCUSR steady cursor; no accessibility option to
  disable blinking.
- Fix: only schedule tick while blinking; skip redraw when cursor state unchanged;
  cursor-only dirty rect when scrolling offset==0; add `cursor_blink = false` config.

**U4 [Medium][confirmed] UI text assumes 1 cell per char; CJK/emoji titles/menus overlap;
tab strip overflows offscreen with no scrolling**
- What: `draw_ui_text` advances `pen += cell_w` per `char` regardless of glyph width
  (`src/render.rs:602-625`); tab width/count uses `chars().count().min(20)`
  (`src/wayland.rs:1482-1485`) and truncation uses chars (`src/wayland.rs:1684-1687`).
  Tabs are laid out linearly with no clamp/scroll (`src/wayland.rs:1473-1493`); plus
  button can move past window right edge.
- Impact: non-ASCII (Cyrillic/CJK/emoji) tab titles/menu labels overlap or clip; with
  many tabs narrow window, `+`/tabs become unclickable.
- Fix: use display width (`unicode-width`) and actual glyph advances in UI text; clamp/
  scroll tab strip or shrink tabs; add ellipsis.

**U5 [Medium][confirmed] CSD window has no close/minimize/maximize buttons, no
fullscreen/maximize commands, drag only from empty strip**
- What: tab/title strip drawing only tabs + close-x + plus (`src/wayland.rs:1659-1694`);
  click empty strip starts `toplevel._move` (`src/wayland.rs:3125-3150`), but if tabs
  fill strip there is no empty area. xdg_toplevel Configure `states` ignored
  (`src/wayland.rs:4129-4140`); no fullscreen/maximize/minimize commands in `CMD_TABLE`
  (`src/wayland.rs:259-290`) and no `set_min_size` (only local clamp `src/wayland.rs:1154-1156`).
  README admits no double-click maximize/snap (`README.md:188`).
- Impact: on compositors that choose CSD (or don't provide decoration manager), closing
  requires keyboard shortcut; no maximize/fullscreen; many tabs can block window move.
- Fix: draw CSD window buttons (hit-tested) or rely on compositor SSD fallback; add
  fullscreen/maximize commands/keybindings and track states; support title drag via
  active tab if not dragging.

**U6 [Medium][confirmed] Tab/window title stays "wisp" unless apps set OSC 0/2; empty
title ignored; no cwd fallback**
- What: Pane.title starts `"wisp"` (`src/wayland.rs:109`); `tab_title` returns focused
  pane title only (`src/wayland.rs:1467-1471`); updates require non-empty OSC title
  (`src/wayland.rs:2563-2567`); window title set from active pane title only inside
  draw (`src/wayland.rs:1637-1641`). Cwd tracked via OSC 7 but unused for title.
- Impact: multiple tabs from shells without title setting are indistinguishable; shell
  cannot reset title; desktop task switcher always shows "wisp".
- Fix: fallback to cwd basename (/ short command) when no OSC title; allow empty title
  reset; include pane count/tab index if wanted.

**U7 [Medium][confirmed/not implemented] Theming limited to 4 fixed presets; OSC 10/11
set has no visual effect and query replies get overwritten every draw**
- What: `Scheme` enum has only Default/Flexoki/Vscode/Kanso (`src/config.rs:12-18`);
  Theme palette hardcoded (`src/render.rs:99-173`); no color keys in config settings
  (`src/config.rs:49-62`). OSC 10/11 non-`?` only updates `term.query_fg/query_bg`
  (`src/term.rs:1218-1220`) not cells; every draw overwrites those fields from current
  theme (`src/wayland.rs:1647-1651`), so apps cannot set/query custom colors reliably.
  No OSC 4/104 palette support at all (`src/term.rs:1165-1224`).
- Impact: users cannot configure colors to taste/accessibility/high contrast; apps
  (neovim, shell themes) that set colors via OSC 10/11 see no change and receive
  unexpected query values.
- Fix: add config colors (16/256/override fg/bg/cursor/selection) and apply OSC
  4/10/11 changes to actual theme (per-pane override or global); don't overwrite app
  values each draw.

**U8 [Medium][confirmed] Font styles silently fall back to regular; no synthetic
bold/italic; underline thickness fixed 1 px unscaled; fallback glyphs not cell-fitted**
- What: missing bold/italic faces resolve to regular (`src/font.rs:138-160`); all
  fallback faces are regular-only (`src/font.rs:162-175,180-199`). Underline/strike
  rectangles use fixed 1 px height (`src/render.rs:486-490,509-514,578-584`); cursor
  underline fixed 2 px (`src/render.rs:590-596`); fallback glyphs drawn at intrinsic
  size without checking 2-cell width (`src/render.rs:480-494`). UI text per-cell
  advance issue is U4.
- Impact: bold/italic visually disappear for fonts lacking variants (common for CJK/
  custom fonts); hairline underlines on HiDPI; CJK/emoji fallback can overflow cells
  and overlap neighbors.
- Fix: synthesize bold (double-strike/embolden) and oblique for missing faces; scale
  decoration thickness with `px(1).max(1)`; fit fallback glyphs to cell box or choose
  metrics from fallback font.

**U9 [Medium][confirmed] Font-size clamp mismatch makes zoom-in shrink large fonts
(and zoom-out grow small fonts)**
- What: config allows 6..96 px (`src/config.rs:290`; `src/font.rs:107`) but zoom clamps
  to 8..48 (`src/wayland.rs:1420-1425`). With `font_size=60`, Ctrl+Shift+= sets
  61 then clamps to 48 (shrinks); with 6, zoom-out clamps to 8 (grows).
- Impact: surprising UI behavior; user-configured large/small fonts jump immediately.
- Fix: share one clamp range (e.g. 6..96 or configurable min/max) and tests.

**U10 [Medium][confirmed/not implemented] Bell is silent; SGR blink attribute not
rendered; no visual bell/urgency/notifications**
- What: BEL only sets `Terminal.bell = true` (`src/term.rs:1345`); field is never read
  anywhere (grep only definition/assignment). SGR 5/6 sets `A_BLINK`
  (`src/term.rs:13,745`) but renderer never checks `A_BLINK` (`src/render.rs:332-599`);
  no visual bell/urgency or OSC 9/777 (`src/term.rs:1165-1224`; roadmap `ROADMAP.md:49`).
- Impact: terminal bell is completely ignored (build failures/beeps invisible);
  blinking text SGR is ignored; no notification/urgency for background tabs.
- Fix: implement visual bell/urgency hint/window title flag, optional sound, and
  render blink (or map to bold/ignore consistently); add config toggle.

**U11 [Medium][confirmed] Status bar/palette/menu overlay terminal content; IME preedit
only in bottom overlay; scrollbar overlays last cell column**
- What: status bar draws an opaque strip over the bottom rows of buffer after panes
  (`src/wayland.rs:1585-1607,1760-1762`); palette/action menu are overlays
  (`src/wayland.rs:1495-1535,2423-2439`); IME preedit renders through status bar
  (`src/wayland.rs:1590-1591`). Scrollbar thumb/track is drawn at `inner.x+inner.w-sw`
  inside content rect (`src/wayland.rs:1707-1725`), overlapping the last text column
  when pane width is not a whole number of cells.
- Impact: search/paste/IME hides bottom output lines; preedit not inline (known
  limitation); scrollbar can cover rightmost cell glyphs.
- Fix: reserve status-bar height by shrinking pane/content rect while active (or use
  top strip), draw scrollbar in padding/outside grid or reserve gutter.

**U12 [Medium][confirmed] Scrollback view drifts under new output; selection/search/url
coordinates go stale when scrollback evicts**
- What: when scrolled, `Pane::feed` only clamps `scroll_offset` downward on shrink
  (`src/wayland.rs:113-119`); when `scrollback` grows (line pushed/evicted at front,
  `src/term.rs:432-436`), same offset points to different text -> view shifts. Selected
  history coordinates, `search_pos`, `copy_pos`, URL targets are not updated when
  scrollback evicts old rows (`src/term.rs:422-436`, `src/wayland.rs:805-845,1859-1887`).
- Impact: reading scrollback while a build logs output scrolls away from what user is
  reading; selection/highlights can jump to unrelated lines after enough output.
- Fix: anchor scroll view to absolute line/offset-from-top (or adjust offset on push);
  invalidate/clamp selection/search/url state on scrollback eviction (or track row IDs).

**U13 [Low][confirmed] Selection/copy-mode edge cases and stale modal state**
- What: linear `selection_text` copies trailing spaces on last line
  (`src/term.rs:1420-1444` push_cells no trim), copy-mode `$`/End go to physical
  `cols-1` not logical line end (`src/wayland.rs:1959-1962,1981-1984`), copy-mode
  movement pins match to top row (`src/wayland.rs:1904-1921`). `action_menu`/`url_mode`/
  `search_pos` not cleared on `select_tab`, `cycle_tab`, `close_tab`
  (`src/wayland.rs:805-819,1372-1393`; cleared only in close_pane `src/wayland.rs:1289`
  and exits `src/wayland.rs:847-853`).
- Impact: minor copy surprises; context menu/URL hints can linger into wrong tab/pane
  or act on stale pane ids.
- Fix: trim trailing spaces in linear selections; logical-end for `$`; clear per-pane
  modal overlays on tab switch/close/detach; keep copy cursor row visible.

**U14 [Low][confirmed] Transparency/opaque region: no opaque region set when alpha=1,
no blur**
- What: surface never calls `set_opaque_region`; full-buffer alpha is used always
  (`src/wayland.rs:1767-1772`, `src/render.rs:187-196`); default alpha 0.92
  (`src/config.rs:291`). Blur explicitly not used (`DESIGN.md:102`) and roadmap later
  (`ROADMAP.md:52`).
- Impact: compositors must blend whole window even at alpha 1.0 (extra compositing
  cost); default semi-transparency with no blur can reduce text contrast.
- Fix: set opaque region when alpha==255; consider default alpha 1.0 or document; add
  optional blur later.

### C. Input, keybindings, IME

**I1 [High][confirmed] IME commits bypass modal UI and DeleteSurroundingText is emulated
as backspace/delete keys**
- What: `CommitString` writes directly to focused pane PTY regardless of
  palette/search/copy/action/url modes (`src/wayland.rs:4081-4090`), while key input is
  routed to those modes first (`src/wayland.rs:2073-2102`). `DeleteSurroundingText`
  sends up to 256 `0x7f` then 256 `CSI 3~` to the PTY (`src/wayland.rs:4092-4101`)
  instead of editing text context; preedit only shown in bottom status bar
  (`src/wayland.rs:1585-1607`).
- Impact: with IME active, opening palette/search and confirming preedit types into the
  shell instead of UI; surrounding-text deletion can corrupt shell/readline/app input;
  preedit covers bottom line and is not inline.
- Fix: route IME commit to active modal when open; disable/re-enable text-input with
  modal state; implement surrounding text or refuse delete-surrounding; optionally
  inline preedit at cursor.

**I2 [Medium][confirmed] Modifier/dead-key presses leave previous key auto-repeating;
Alt+Ctrl drops Alt; Caps Lock breaks Alt+1..9 shortcuts**
- What: `encode_key` only prefixes Alt when `!ev.ctrl` (`src/input.rs:453-468`).
  In `handle_key_pressed`, if encoded bytes are empty (Shift/Ctrl/dead key), function
  returns before clearing/replacing `self.held` (`src/wayland.rs:2118-2121`), while
  `tick` keeps repeating the old `HeldKey` to the PTY (`src/wayland.rs:2641-2671`);
  release clears held only if evdev matches (`src/wayland.rs:2232-2237`). `ev.shift`
  includes Lock (`src/input.rs:147-154`); Alt+1..9 shortcut requires `!ev.shift`
  (`src/wayland.rs:2145`), so Caps Lock disables tab jump.
- Impact: holding a key while pressing Shift/Modifier/Dead key can keep emitting the
  old character; Ctrl+Alt shortcuts can't reach apps; Caps Lock breaks shortcuts.
- Fix: clear/replace held key on any key press/release; treat Alt+Ctrl as ESC prefix or
  documented; distinguish Lock from Shift for shortcut matching (keep it for keymap).

**I3 [Medium][confirmed] Kitty keyboard protocol support is only partial and never sends
key releases**
- What: flags bits handled only 1 (disambiguate), 8 (all keys), 16 (associated text)
  in encoding (`src/input.rs:285-332`); bits 2 (event types), 4 (alternate keys),
  modifier-only/associated text for all keys are not implemented; `handle_key_released`
  only updates xkb state, never writes release events (`src/wayland.rs:2232-2237`);
  stack/push/pop/set flags parsed (`src/term.rs:873-905`).
- Impact: apps enabling kitty protocol expecting report-event-types/alternate keys get
  partial/inconsistent input; README only promises stack/push/pop/set flags plus CSI-u
  (`README.md:80-81`), so it's a compatibility gap, not a doc lie.
- Fix: implement flags 2/4 or mask advertised flags; add release-event path when
  flag 2 set; tests for each flag bit.

**I4 [Medium][confirmed] Dead keys only cover 10 hardcoded marks/pairs; unsupported dead
sequences silently drop; compose table only via Multi_key**
- What: `compose_dead` table handles grave/acute/circumflex/tilde/diaeresis/cedilla/
  caron/ring/macron/breve with limited base letters (`src/input.rs:204-238`); unknown
  base returns None after `self.dead.take()` (`src/input.rs:163-170`), losing dead key
  with no beep/feedback. XKB Compose is only consulted when `ks == KEY_Multi_key` or
  already loaded (`src/input.rs:62-76,171-194`); other dead keys don't use Compose.
  No compose/preedit status during dead-key composition.
- Impact: users of less common Latin/Vietnamese/other dead-key layouts lose characters
  silently; no indication a dead key is pending.
- Fix: feed all dead keys through XKB compose table; fallback emit spacing accent;
  show pending composition in status bar.

**I5 [Medium][confirmed] Application keypad mode parsed but ignored**
- What: `Terminal.app_keypad` set by ESC `=`/`>` (`src/term.rs:160,1378-1379`) but
  never read; keypad arrows/enter/operators encode through generic paths
  (`src/input.rs:335-469`); `TERM` is `xterm-256color` (`src/pty.rs:63`), whose terminfo
  emits `smkx`/`rmkx` (application keypad mode).
- Impact: apps enabling keypad transmit mode (ncurses/vim) receive wrong sequences for
  numeric keypad (digits instead of ESC O p..y / operators); keypad may misbehave.
- Fix: encode KP_* differently when `KeyModes.app_keypad` true (ESC O p-y, ESC O M etc)
  and plumb `term.app_keypad` into `KeyModes`.

**I6 [Medium][confirmed] Configurable keybindings cannot bind F-keys/Insert/Delete etc;
docs omit several command IDs**
- What: `parse_key_token` handles only return/tab/esc/space/page_up/page_down/home/end/
  arrows/backspace/minus/minus-symbol/equal/comma/period/slash/backslash/semicolon and
  single ASCII chars (`src/wayland.rs:3377-3406`); no `f1..f12`, insert/delete/print/
  pause/menu/kp_*. `README.md:130-137` lists IDs but omits `scheme-default`,
  `scheme-vscode`, `scheme-kanso` present in CMD_TABLE (`src/wayland.rs:274-277`);
  config.example has only examples (`config.example:30-32`).
- Impact: users cannot remap F11 etc; palette/config doc discovery incomplete.
- Fix: add key name table symmetric with encode_key; validate unknown key names with
  warnings; generate/docs all command ids.

**I7 [Low][confirmed] Search/palette input limitations**
- What: both take only `ev.utf8.chars().next()` (`src/wayland.rs:1845-1854,2055-2067`)
  so multi-char/composed input truncated; no paste, no backspace-repeat, no match count/
  "no matches", search only focused pane and recomputes only on Enter/Down/Up
  (`src/wayland.rs:1822-1887`), not live.
- Impact: awkward modal editing esp. non-Latin/IME; user has no feedback when search
  misses; search silently ignores other panes/tabs.
- Fix: full UTF-8 append, clipboard paste, live match count, search scope option (all
  panes/tabs), "no matches" status.

**I8 [Medium][confirmed] Mouse wheel reporting in mouse-tracking apps sends one report
per fractional axis event (trackpad floods apps)**
- What: `handle_wheel` checks `if tracking && !shift` before the fractional accumulator
  and sends one report per `wl_pointer.axis` event (`src/wayland.rs:2826-2843`); only
  local scrollback accumulates (`src/wayland.rs:2844-2867`). Horizontal wheel also
  sends immediately with no accumulation (`src/wayland.rs:2870-2883`). README claims
  fractional trackpad deltas accumulate into smooth scrolling (`README.md:29-30`).
- Impact: in vim/htop/htop-like apps with mouse on, a two-finger trackpad scroll fires
  many wheel notches per gesture -> hyper-fast scrolling; local scrollback appears
  smooth but reported wheel is not.
- Fix: accumulate axis deltas for both reporting and local scroll; emit one wheel
  report per notch unit; handle `axis_value120` if pointer version allows.

**I9 [Medium][confirmed] No multiline paste confirmation; OSC 52 writes system
clipboard from any PTY output without policy**
- What: `write_paste` sends pasted text straight to PTY (bracketed if enabled)
  (`src/wayland.rs:153-163,2513-2549`); OSC 52 decoded base64 up to 1 MB sets
  `clipboard_set` -> `set_clipboard` with no query/allow/deny
  (`src/term.rs:1181-1196`, `src/wayland.rs:2573-2575`).
- Impact: pasting multi-line text into a shell can execute unintended commands;
  untrusted remote output (SSH/tmux/cat) can silently overwrite user's clipboard
  (clipboard poisoning).
- Fix: confirm multi-line paste (configurable); add OSC 52 policy (`allow`, `deny`,
  `ask`/read-only); never write clipboard silently by default if security-focused.

### D. Search, selection, smart actions

**S1 [Medium][confirmed] Search is ASCII-case-insensitive only, mis-indexes columns on
wide chars, and never matches across soft wraps**
- What: `find_matches` lowercases query with Unicode `to_lowercase()` but each cell
  with `to_ascii_lowercase()` (`src/smart.rs:139-147`) -> Cyrillic/accented uppercase
  don't match; wide continuation cells are filtered before matching, then match columns
  `m.1,m.2` are used as cell columns in `Selection::ordered` (`src/smart.rs:147-153`,
  `src/wayland.rs:1879-1881`) -> selection highlights wrong cells after any wide char;
  each line is scanned independently, no wrapped-line join (`src/smart.rs:145-157`).
- Impact: search misses past wrap/newlines; broken highlighting/copy on CJK/emoji
  lines; non-English search unreliable.
- Fix: map filtered char indices back to cell columns; Unicode case folding on cells;
  join soft-wrapped rows like `find_urls`; tests with wide chars and non-ASCII.

**S2 [Medium][confirmed] Smart tokens are single-row only; wrapped URLs/paths fail
double-click/Ctrl+click/action menu; `www.` inconsistent**
- What: `smart::token_at` scans one `line` only (`src/smart.rs:161-187`); URL hints
  join wrapped rows (`src/url.rs:84-115`) but selection/Ctrl+click/action menu use
  single-row token (`src/wayland.rs:3168-3177,2336-2354,2322-2333`); URL scanner
  prefixes exclude `www.` (`src/url.rs:12`) while `smart::classify` accepts it
  (`src/smart.rs:103-105`).
- Impact: wrapped URLs can be opened via URL hints but not Ctrl+click/action menu;
  `www.` links open via Ctrl+click but not URL hints.
- Fix: unify token/URL scanning across logical wrapped lines; share prefix list.

**S3 [Low][confirmed] URL hints capped at 36 silently; modal overlays persist across tab
changes**
- What: HINTS is 36 chars and loop breaks after 36 (`src/wayland.rs:822,835-837`);
  URL hint mode/action menu not cleared on tab switch/close_tab
  (`src/wayland.rs:805-819,1372-1393`).
- Impact: >36 visible URLs silently unhinted; hint overlays/menus can point at old tab.
- Fix: page/scroll hints or show "more"; clear `url_mode/action_menu/search_pos` on
  tab switch/close/detach.

### E. Configuration, defaults, docs discoverability

**C1 [Medium][confirmed] Config errors/warnings are stderr-only; env bad values silent;
missing config/font silent; no reload/validation command**
- What: file parse warnings go `eprintln!` (`src/config.rs:104-106,204-206`); env
  parser returns false with no output (`src/config.rs:224-225,229-275`); missing config
  file ignored (`src/config.rs:70`); missing font path silent fallback
  (`src/font.rs:347-363`); startup errors printed in `main` then process exits
  (`src/main.rs:69-71`). No reload signal/handler (`src/pty.rs:213-228`) or palette
  command (`src/wayland.rs:259-290`).
- Impact: desktop-launched wisp has no terminal to show stderr; typos in config/env/
  font are invisible and user sees default behavior or an unexplained non-start.
- Fix: log config diagnostics into an in-window status/command palette "Show config
  errors"; add `--check-config`; make env validation warn too; add reload command
  (SIGHUP or palette) and `key_` validation at load.

**C2 [Medium][confirmed] `config.example` path expansion claim wrong**
- What: `config.example:2` says "Relative / ~ paths expand"; code expands only `~/`
  (`src/config.rs:277-286`, used at 298/308; wayland `expand_tilde` also only `~`/`~/`
  for smart actions `src/wayland.rs:3482-3492`). Relative font/shell paths stay
  relative to process cwd (not config file directory).
- Impact: user writes `font = fonts/My.ttf` expecting config-relative; app silently
  falls back elsewhere; README:126 only promises `~/` (doc disagreement between docs).
- Fix: either resolve relative to config file directory (and update code) or fix
  config.example text; report missing path.

**C3 [Low][confirmed] Custom font without "Regular" gives no bold/italic; missing
faces silently regular**
- What: `resolve_paths` derives Bold/Italic/BoldItalic only by replacing `"Regular"`
  in filename; otherwise all four map to same file (`src/font.rs:347-363`);
  `ensure_face` falls back to regular if files absent (`src/font.rs:138-160`).
- Impact: custom fonts lose style distinction; no feedback about missing variants.
- Fix: accept explicit `font_bold`/etc or detect style via font metadata; warn when
  style faces missing.

**C4 [Low][confirmed] Docs drift: man page missing ENV/mouse/keys, inaccuracies;
ROADMAP/DESIGN stale**
- What: `wisp.1` has no ENVIRONMENT section (all `WISP_*`/`SHELL` docs only in
  README.md:140-154), omits Ctrl+Shift+Z, Alt+Shift+Arrows, PageUp/Down tab cycling,
  mouse/smart actions/copy search modes; calls schemes customizable (`wisp.1:12`);
  `SEE ALSO xdg(1)` is not a standard man page (`wisp.1:80-82`). DESIGN stale fallback
  and mock-test claims (`DESIGN.md:114-115,175-177,225-231`); ROADMAP stale items
  (`ROADMAP.md:26,39,54,75`).
- Impact: man page users miss most navigation/config; generated docs/roadmap mislead
  maintainers about coverage.
- Fix: regenerate man page from README feature/config/env sections; prune/update
  ROADMAP and DESIGN claims; commit verification harness if claimed.

**C5 [Low][not implemented] Missing config/CLI knobs for common terminal UX**
- What: no keys for colors/palette, cursor blink, bell, initial window size/geometry,
  key repeat, font fallback dirs, scrollbar visibility, paste confirm, close
  confirmation; no `--geometry`/`--fullscreen`/`--title`/`--class` (usage only 5 flags,
  `src/main.rs:14-24`); init size hardcoded (`src/config.rs:302-303`).
- Impact: users cannot tailor high-contrast/accessibility, window size, or safety
  behaviors without editing code; scripts cannot set window identity.
- Fix: extend `Settings`/CLI conservatively; document in config.example/man.

### F. Wayland, scaling, window management

**W1 [Medium][confirmed] Background/hidden tab panes are not resized with the window**
- What: `relayout` builds `pane_rects` only for active tab (or only focused pane if
  zoomed) (`src/wayland.rs:1099-1114`); `sync_pane_sizes` iterates `pane_rects` only
  (`src/wayland.rs:1116-1145`). Panes in inactive tabs keep old grid cols/rows/PTY
  winsize until their tab is activated (relayout called on tab switch).
- Impact: resize/maximize window with background tab running SSH/vim/build: PTY gets
  SIGWINCH late; output in background tab wraps at old width, alt screen is clipped on
  activation (`src/term.rs:256-271,1271-1292`).
- Fix: retain geometry per tab or compute layout for all tabs on resize and resize all
  panes' terminals/PTYs; don't clear selection in background panes unnecessarily.

**W2 [Medium][confirmed/known] Single output scale for all outputs; per-output scale,
transforms, hotplug missing**
- What: `output_scale` is one global updated by any `wl_output::Scale`
  (`src/wayland.rs:694-696,3952-3958`); `entered_outputs` tracked but unused
  (`src/wayland.rs:696,3935-3946`; `update_scale_from_outputs` uses global,
  `src/wayland.rs:1446-1451`); no output remove/transform handling.
- Impact: moving window between outputs with different scale mis-sizes; documented
  limitation (`README.md:179-180`, `DESIGN.md:238`).
- Fix: map output id -> scale, pick entered output on enter/leave/scale events; handle
  `wl_surface.preferred_buffer_transform`/wl_output done.

**W3 [Medium][confirmed] Forced fractional scale without fractional/viewporter support
produces wrong buffer scale**
- What: `use_viewport_scale = frac_scale_obj.is_some()` (`src/wayland.rs:3636-3639`);
  `rebuild_buffer` uses `surface.set_buffer_scale(self.scale.round())` when false
  (`src/wayland.rs:1073-1080`); but buffer pixel size is `width*scale` with fractional
  `scale` from `WISP_SCALE`/config (`src/wayland.rs:3576-3579,1038-1040`). If
  `WISP_SCALE=1.5` on compositor lacking fractional protocol (or fractional manager but
  no viewporter), buffer width=1.5W with buffer_scale=2 => compositor treats logical
  size 0.75W.
- Impact: documented "WISP_SCALE=1.5 forces a scale" (`README.md:26,151`) shrinks/
  misrenders window on older compositors.
- Fix: when no viewporter allowed, reject/round forced scale to integer (and log), or
  require viewporter for fractional; check both globals for `use_viewport_scale`.

**W4 [Low][confirmed/not implemented] Full-buffer damage and no opaque region/damage
rects**
- What: `surface.damage_buffer(0,0,buf.width,buf.height)` every draw
  (`src/wayland.rs:1767-1772`); no dirty-row/damage tracking, acknowledged
  `DESIGN.md:162-164`, `ROADMAP.md:51,78`.
- Impact: software renderer redraws/damages full 8-32 MB buffer on every keystroke/
  cursor blink/output; compositor uploads full frame; CPU/battery cost especially at
  HiDPI.
- Fix: per-row dirty bits or bounding damage rect; cursor-only blink damage when no
  other changes; set opaque region when alpha=255.

**W5 [Low][confirmed] Window state/decorations incomplete**
- What: `xdg_toplevel::Configure` ignores `states` (maximized/fullscreen/tiled/
  activated/suspended) (`src/wayland.rs:4129-4140`); no `set_min_size`; CSD buttons/
  fullscreen absent (see U5); pending_size not cleared after on_configure
  (`src/wayland.rs:4132-4134,1147-1161`).
- Impact: no fullscreen/maximize control; compositor-driven state not tracked; possible
  stale size reuse on later configure.
- Fix: store/clear pending_size on consume; track states; add fullscreen/maximize
  commands; set min size.

### G. Performance / memory

**P1 [High][confirmed] Every event-loop iteration calls `malloc_trim`, reads
`/proc/self/maps`, and `madvise(MADV_DONTNEED)`s all loaded font + library code pages**
- What: before every `poll`, unconditionally: `malloc_trim(0)`
  (`src/wayland.rs:3816-3819`), `renderer.drop_font_pages()` -> madvise every mmap'd
  font face (`src/wayland.rs:3820`, `src/font.rs:263-269`), and `drop_library_pages()`
  reading `/proc/self/maps` + madvise libxkbcommon/libgcc/ld.so/ld.so.cache
  (`src/wayland.rs:3517-3544,3821`).
- Impact: on every key/PTY chunk/tick, font pages and library text are evicted from RSS,
  then immediately refaulted on next draw/key handling; `/proc` parse + madvise syscalls
  overhead, latency, CPU, and SSD/page-cache churn. This defeats the intended idle-only
  trim and likely makes typing heavier.
- Fix: run trim/madvise only after sustained idle (e.g. buffer_trim timer after 250 ms
  with no dirty/input), cache `/proc/self/maps` scan, never madvise libxkbcommon/ld.so
  while actively used; keep font mmap resident when rendering.

**P2 [Medium][confirmed] Full scrollback reflow on every grid-size change (including font
zoom) allocates/copies entire 1 MB scrollback**
- What: `Terminal::reflow_main` clones all scrollback+screen rows into `logicals`, then
  into `out_rows`, then into new scrollback/screen (`src/term.rs:274-405`); font zoom
  changes cols/rows (`src/wayland.rs:1420-1425,1116-1145`). Scrollback cap default 1 MB
  (`src/config.rs:292`), max 1 GB.
- Impact: Ctrl+Shift+=/-/resize with full scrollback causes O(scrollback) allocations/
  copies and transient 3x memory spike, hitch during interactive resize/zoom.
- Fix: reflow incrementally/bounded visible region, or defer reflow until idle; cap cap
  lower; reuse buffers.

**P3 [Low][confirmed] Search scans all scrollback with per-line Vec allocations on each
step; URL scan per pane on hint enter**
- What: `find_matches` collects `Vec<char>` per line for every scrollback+screen row
  (`src/smart.rs:139-157`) each Enter/Up/Down; `find_urls` allocates maps per pane on
  entering URL mode (`src/url.rs:84-115`).
- Impact: noticeable latency with 1 MB scrollback/large terminal; acceptable today
  due default cap, but scales poorly.
- Fix: precompute lowercase/rope; incremental search; cache URL scan until output/scroll
  changes.

### H. Build, tests, tooling, packaging

**B1 [Medium][confirmed] Packaging/tooling gaps: no license file, no CI/lint config,
PKGBUILD runtime deps questionable, no icon, unused terminfo**
- What: no `LICENSE`/`COPYING` or `.github`/CI/rustfmt/clippy config in repo root
  (listing + `PKGBUILD:14 license=('custom')`); `PKGBUILD:15` depends on `wayland`,
  `ncurses`, `gcc-libs`, `glibc`, `libxkbcommon`, but existing binary links only
  `libxkbcommon`, `libgcc_s`, `libc`, `ld-linux` (wayland-client is pure Rust; no
  libwayland). `PKGBUILD` has no `check()` tests, installs generic `Icon=utilities-
  terminal` (`wisp.desktop:7`), no icon file; installs compiled `wisp.ti`
  (`PKGBUILD:39`) though `TERM` is hardcoded `xterm-256color` (`src/pty.rs:63`) and
  no code references `TERM=wisp`.
- Impact: license/package policy violation and unnecessary runtime deps; terminfo
  installation is dead weight/misleading; packaged build not test-gated; no automated
  lint/format gates.
- Fix: add LICENSE matching PKGBUILD, CI (fmt/clippy/test), `check()`; trim runtime
  deps (keep ncurses only if relying on xterm-256color terminfo; drop wayland if pure
  Rust); either set TERM=wisp when wisp.ti installed or remove it; ship icon or use
  intended generic.

**B2 [Medium][confirmed] Test suite: 62 tests counted but only unit/pure-helper level; no
committed Wayland/event-loop/UI tests; not hermetic**
- What: 62 `#[test]`s in source (matches `README.md:15-16`, `DESIGN.md:208-222`,
  `ROADMAP.md:21`). Wayland tests cover only drop/dock/swap/split/bindings/palette
  (`src/wayland.rs:4377-4476`); DESIGN's mock-Wayland/PPM claims (`DESIGN.md:225-231`)
  have no committed code. Tests depend on system `/bin/sh` (`src/pty.rs:265`), system
  XKB `us` keymap (`src/input.rs:508-510`), and installed fonts; several skip silently
  (`src/font.rs:329-344`, `src/render.rs:739-741`). Signal test installs process-wide
  handlers and raises SIGTERM (`src/pty.rs:289-299`), risky under parallel test runner.
  No tests for event loop, PTY exit race, sync_output, clipboard, config reload,
  wide-char insert/overwrite, IME, scale, or D-Bus flags.
- Impact: regressions in critical UI/event-loop/protocol paths slip through; CI
  portability issues due system dependencies; "62 tests" overstates coverage of UI/IO.
- Fix: add a Wayland mock/headless harness (wayland-backend test server or trait
  abstraction), integration tests for PTY exit/drain, paste timeout, sync_output;
  make font/XKB fixtures hermetic; mark skip vs fail explicitly; serialize signal test.

**B3 [Low][confirmed] Build flags linker-sensitive and duplicated**
- What: `.cargo/config.toml:4-7` adds `-C force-frame-pointers=yes` and
  `-C link-arg=-Wl,--icf=all`; `PKGBUILD:30` appends the same ICF linker arg when
  building. ICF (`--icf=all`) is an lld/gold option, not bfd GNU ld; comment assumes
  rust-lld (`Wl,` form via driver). No MSRV/`rust-version` in `Cargo.toml:1-5`.
- Impact: builds on toolchains/distributions where linker differs (or duplicated
  flag) can fail or silently not fold; hard to reproduce packaging builds.
- Fix: document required linker/MSRV; avoid duplicate flag in PKGBUILD (respect
  existing config via RUSTFLAGS or remove from one); add rust-version in Cargo.toml.

**B4 [Low][confirmed] `wisp.ti` is a 2-line alias and effectively unused/incomplete**
- What: `wisp.ti:1-2` only `use=xterm-256color`; `PKGBUILD:39` compiles it; pty sets
  `TERM=xterm-256color` hardcoded (`src/pty.rs:62-70`), so wisp entry never used. It
  also doesn't advertise truecolor (`RGB`/`Tc`) or OSC 52 (`Ms`), and inherits
  xterm-256color's `smkx`/keypad capabilities that wisp doesn't honor (`src/term.rs:160`,
  `src/input.rs:335-469`).
- Impact: packaging/docs promise a terminfo entry that nothing uses; manual TERM=wisp
  still gets mismatched capabilities.
- Fix: either set TERM=wisp and maintain proper capabilities (RGB/Ms, remove smkx if
  keypad unsupported), or drop wisp.ti and document TERM=xterm-256color + COLORTERM.

### I. Positives / verified claims worth keeping

- Binary size target met: `target/release/wisp` is 1,496,528 bytes, matching
  `README.md:161` and `DESIGN.md:48-49`; ldd has no libm/freetype/fontconfig/libwayland.
- 62 unit tests counted, matching `DESIGN.md:210` (`ROADMAP.md:21`); PTY spawn/EOF and
  SIGTERM flag tests exist (`src/pty.rs:259-300`); parser/reflow fuzz invariant exists
  (`src/term.rs:1737-1777`) though it misses R1.
- Config precedence/env/file parsing, clamping, scheme/theme tests exist
  (`src/config.rs:316-434`); portal D-Bus message/variant decode tests exist
  (`src/syscolor.rs:625-695`) but don't cover header flags.
- Clean shutdown path sends SIGHUP to remaining panes and reaps (`src/wayland.rs:3914-
  3922`, `src/pty.rs:246-257`); activation token handling exists (`src/wayland.rs:3547-
  3550,1777-1796`).
- No obvious panic on arbitrary PTY bytes outside R1: alt-screen unwraps are guarded by
  `alt_active` invariant (`src/term.rs:215-229,460-472,1147-1163`); fuzz covers bytes.
