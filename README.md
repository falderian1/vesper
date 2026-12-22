# wisp

Lightweight Wayland-native terminal emulator in Rust. Single window per process,
software-rendered via `wl_shm`, no GPU, no toolkit.

## Build & run

```sh
cargo build --release
./target/release/wisp
```

CLI options: `--help`, `--version`, `--config PATH`, `--cwd PATH`, `--command CMD`
(`-d`, `-e` short forms; `--command` runs via `shell -c` in the initial pane),
`--geometry WxH`, `--fullscreen`, `--title TITLE`, `--class CLASS` / `--app-id ID`,
and `--check-config` (validate config, report diagnostics, exit non-zero on issues).
Run `cargo test` for the unit tests (VT grid, reflow, fuzz/golden checks, selection,
key encoding, renderer, config, URL/smart tokens, bindings, themes, protocol replies).

## Features

- PTY + `$SHELL`, resize with soft-wrap reflow, 256-color + truecolor,
  bold/dim/italic/underline/reverse/strike, wide chars, cursor blink, alternate screen,
  scrollback (1 MB default, wheel to scroll).
- Ligatures via rustybuzz shaping (`->`, `=>`, `!=`, `===`, ...).
- Font variants: regular / bold / italic / bold-italic files, mmap'd and lazily loaded.
- HiDPI: `wp_fractional_scale_v1` + `wp_viewporter` (fractional scales crisp, e.g. 1.5),
  per-output integer `wl_output` scale tracking and output hotplug; without viewporter
  fractional requests fall back to integer buffer scale. `WISP_SCALE=1.5` forces a scale.
- Mouse reporting: DEC modes 1000 / 1002 / 1003 with SGR (1006), legacy X10, UTF-8 (1005),
  urxvt (1015) and SGR-Pixels (1016) encoding; horizontal wheel reporting; Shift+drag
  keeps local selection; wheel sends arrow keys in alternate screen; fractional trackpad
  deltas accumulate into smooth scrolling.
- Cursor shapes via `wp_cursor_shape_v1` (I-beam over text, hand on tab controls, resize
  cursors on CSD edges); CSD edge drag starts `xdg_toplevel.resize`.
- Primary selection (`zwp_primary_selection_device_manager_v1`) + middle-click paste.
- Transparency: premultiplied ARGB buffer with configurable background alpha.
- Dark and light themes, plus premade color schemes `default`, `flexoki`, `vscode`, and
  `kanso` (each with dark and light palettes). Default `theme = auto` follows the desktop
  color scheme through the XDG portal and updates live; `Ctrl+Shift+L` toggles manual
  dark/light, `Ctrl+Shift+A` returns to auto. Schemes switch via config `scheme`,
  `WISP_SCHEME`, or command palette.
- Command palette (`Ctrl+Shift+P`): filter commands with typing, Up/Down select, Enter
  runs; includes tabs/panes, theme modes, schemes, search, copy mode, URL hints, etc.
- Search (`Ctrl+Shift+F`): type query, live match count and highlight (Unicode
  case-insensitive, joins soft wraps, maps wide cells), Enter/Down next, Up previous,
  Esc close; optional `search_scope = all` searches every pane/tab. Paste with Ctrl+V.
- Keyboard copy mode (`Ctrl+Shift+G`): vi-style h/j/k/l/arrows move, g/G top/bottom,
  0/$ logical line ends across soft wraps, PgUp/PgDn page, v/space set anchor, y/Enter
  copy and exit; view scrolls to keep the cursor visible.
- Scrollbar indicator in a reserved gutter (no overlap of the last column); XKB Compose
  table (Multi_key sequences) plus dead-key composition (XKB + expanded table incl.
  Vietnamese accents, spacing-accent fallback, pending dead key shown in status bar) and
  combining-mark attachment (e + U+0301 -> é, attached to wide lead/wrap-pending cell);
  DECSCUSR cursor shapes (block/underline/bar, blink/steady); OSC 4 palette overrides,
  OSC 10/11/12 color set/query/reset; OSC 7 cwd tracking for new tabs/splits; per-tab
  cwd; configurable keybindings (`key_<command>`).
- Configurable inner padding around the grid (`WISP_PADDING`, default 8 px).
- Tabs and split panes (binary split tree, per-pane PTY, focus border).
- Server-side decorations via `xdg-decoration` when the compositor provides them;
  falls back to a built-in tab/title strip (CSD) with minimize/maximize/close buttons
  (opaque region set when alpha=255); title falls back to pane title → cwd basename → `wisp`.
  Commands: fullscreen (F11, or palette), maximize, minimize, reload-config, config-errors.
- Mouse selection: drag / double-click smart token (URL, path, `file:line:col`, email,
  git hash, UUID, IP, number, flag) / triple-click logical line across soft wraps /
  quadruple-click paragraph; drag near top/bottom edge auto-scrolls; `Alt`+drag selects a
  rectangular column block; `Alt`+double-click selects URL/path; `Ctrl`+click opens
  URL/path/email; middle click pastes primary selection.
- Smart actions: right-click (or `Ctrl+Shift+M` at cursor) opens a menu for the token or
  selection: Copy, Open URL/path/email via `xdg-open`, Open `file:line` in `$VISUAL`/
  `$EDITOR`, Insert into terminal, Run. Press `1`..`9` / Enter or click; Esc closes.
- Keyboard selection expansion: `Ctrl+Shift+U` cycles token → word → logical line →
  paragraph → clears selection around the cursor; copy with `Ctrl+Shift+C`.
- Clipboard copy/paste (`Ctrl+Shift+C`/`Ctrl+Shift+V`), primary selection +
  middle-click paste; foreign pastes read with a bounded timeout and no confirmation
  prompt. Smart links resolve relative paths against
  the pane's OSC 7 cwd; `$VISUAL`/`$EDITOR` args are parsed with shell quoting, terminal
  editors open in a new pane in that cwd, GUI editors inherit stdio.
- Nerd Font icons: default font search picks CaskaydiaCove Nerd Font Mono, covering
  BMP and supplementary private-use icon codepoints (U+E000..U+F8FF, U+F0000..U+F1AFF).
- Outline glyph fallback for characters missing from the primary font: Noto Sans
  Symbols 2, Noto Sans Symbols, CaskaydiaCove Nerd Font Mono, plus CJK/broad-coverage
  outline fonts discovered recursively under XDG/user/system font dirs (Noto CJK/Mono
  CJK/SC/TC/JP/KR, Droid Sans Fallback, WenQuanYi, Unifont, DejaVu Sans Mono, Liberation
  Mono), lazy mmap'd. Synthetic bold/italic when a configured style face is missing
  (with a warning diagnostic); fallback glyphs clipped to their cell. Covers symbols/
  emoji with outline glyphs such as `📦`; color bitmap emoji (Noto Color Emoji) remain
  unsupported.
- URL hints: `Ctrl+Shift+O` underlines all visible URLs in the active pane and overlays
  one-key hints; press the displayed key to open with `xdg-open` (Esc cancels). Wrapped
  URLs and `www.` links are joined/detected, trailing punctuation trimmed; when more than
  36 URLs are visible a status note reports how many are shown (scroll to reveal more).
- OSC 0/2 window title, bracketed paste, DEC private modes (alt screen, cursor, autowrap,
  origin), DSR/DA1/DA2 replies (only advertised capabilities), DEC 2026 synchronized
  output (per-pane gating with a 1.5 s timeout, reset on focus/tab switch), kitty keyboard
  protocol (CSI-u, event types, alternate keys, stack/push/pop/set flags), application
  keypad mode (DECKPAM), IME via optional `text-input-v3` (preedit shown in status bar,
  commit routed to modals/PTY, delete-surrounding bounded in modals, UTF-8 safe).
- Packaging: `wisp.1` man page, `wisp.ti` terminfo source, `wisp.desktop`, `PKGBUILD`.

## Keybindings

- `Ctrl+Shift+C` / `Ctrl+Shift+V` — copy selection / paste clipboard.
- `Ctrl+Shift+L` — toggle manual dark / light theme (disables system auto-follow).
- `Ctrl+Shift+A` — return to auto theme mode (follow desktop portal color-scheme).
- `F11` — toggle fullscreen. `Ctrl+Shift+P` palette also exposes maximize, minimize,
  reload config, show config diagnostics, and quit.
- `Ctrl+Shift+P` — command palette (type to filter, Up/Down, Enter, Esc; Ctrl+V pastes).
- `Ctrl+Shift+F` — search scrollback/screen (live count; `Ctrl+V` paste; scope configurable);
  `Ctrl+Shift+G` — keyboard copy mode.
- `Ctrl+Shift+O` — URL hint mode: highlight URLs and press the shown hint key to open.
- `Ctrl+Shift+U` — cycle smart selection around cursor: token → word → line → paragraph → clear.
- `Ctrl+Shift+M` — smart action menu at cursor (Copy / Open / Edit / Insert / Run).
- `Ctrl+Shift+T` — new tab. `Ctrl+Shift+W` — close focused pane (tab closes when empty).
- `Ctrl+Shift+D` / `Ctrl+Shift+E` — split focused pane side-by-side / stacked.
- `Ctrl+Shift+Enter` — auto-split focused pane alternating side-by-side → stacked →
  side-by-side (new pane gets focus each time).
- `Ctrl+Shift+Arrows` — move focus to the pane in that direction (wraps/cycles when
  zoomed or no directional neighbour).
- `Ctrl+Shift+N` — cycle focus to the next pane (wraps).
- `Ctrl+Shift+Z` — toggle pane zoom (maximize the focused pane).
- `Alt+Shift+Arrows` — resize the split around the focused pane.
- `Ctrl+Tab` / `Ctrl+Shift+Tab` — next / previous tab (wraps).
- `Alt+1` … `Alt+9` — jump to tab N.
- `Ctrl+Shift+PageUp/PageDown` — previous / next tab.
- `Ctrl+Shift++` / `Ctrl+Shift+-` / `Ctrl+Shift+0` — font size up / down / reset.
- `Ctrl+Shift+Q` — quit.
- Mouse: drag selects; double-click smart token; triple-click logical line (soft wraps);
  quadruple-click paragraph; `Alt`+drag rectangular block; `Alt`+double-click URL/path;
  `Ctrl`+click opens URL/path/email; `Ctrl+Shift`+drag a pane: drop in center swaps,
  drop on left/right/top/bottom edge docks it there and splits the target pane in two
  (half-pane preview); `Ctrl+Shift`+drag a split divider resizes
  panes (divider shows resize cursor); edge drag auto-scrolls; middle click pastes
  primary; `Shift`+mouse forces local selection while an app grabs the mouse;
  right-click opens the smart action menu.
- Tab strip: click to switch, click `x` or middle-click to close, click `+` to open a tab,
  drag a tab to reorder, drag a tab out of the strip to detach it to a new wisp window
  (forked child inherits the running panes/PTYs, preserving live shell state); long tab
  lists shrink to fit without overflowing; tab titles and UI text are truncated by cell
  display width (wide chars count 2). CSD window buttons minimize / maximize / close sit
  at the right; click a tab with Alt held or drag empty strip area to move the window;
  drag window edges to resize (CSD). `--title`/`--class`/`--geometry`/`--fullscreen`
  override config defaults.

## Configuration

Optional config file at `$XDG_CONFIG_HOME/wisp/config` (normally
`~/.config/wisp/config`). Set `WISP_CONFIG=/path/to/file` to use another path, or set it
empty to disable file loading. Format is `key = value`, `#` starts a comment (a leading
`#rrggbb` color value is recognized), quotes are optional, `~/` expands in paths and
relative `font`/`shell` paths resolve against the config file's directory. Unknown keys
and invalid values are collected as diagnostics (printed to stderr, shown via palette
"Show config diagnostics", and returned non-zero by `--check-config`). See
`config.example` for a documented template.

Keys: `font`, `font_bold`, `font_italic`, `font_bold_italic`, `font_size`, `alpha`,
`padding`, `theme`, `scheme`, `scale`, `scrollback_kb` (max 65536), `shell`,
`cursor_blink`, `bell`, `scrollbar`, `confirm_close`,
`search_scope` (`pane`/`all`), `color_fg`, `color_bg`,
`color_cursor`, `color_selection`, `color0`..`color15` (ANSI palette overrides),
`geometry` or `window_width`/`window_height`, `fullscreen`, `title`, `app_id`/`class`,
`key_repeat_rate`, `key_repeat_delay`; plus `key_<command-id> = <combo>` keybinding
overrides (for example `key_new_tab = alt+n`, `key_search = ctrl+shift+f`; value `none`
disables; ids: `new-tab`, `close-pane`, `split-lr`, `split-tb`, `split-auto`,
`next-pane`, `prev-pane`, `pane-zoom`, `next-tab`, `prev-tab`, `toggle-theme`,
`theme-dark`, `theme-light`, `theme-auto`, `url-hints`, `smart-select`, `action-menu`,
`search`, `copy-mode`, `copy`, `paste`, `zoom-in`, `zoom-out`, `zoom-reset`, `palette`,
`scheme-default`, `scheme-flexoki`, `scheme-vscode`, `scheme-kanso`, `fullscreen`,
`maximize`, `minimize`, `config-errors`, `reload-config`, `quit`).
Precedence: `WISP_*` environment variables > config file > defaults.

## Environment

- `WISP_CONFIG` — config file path (empty disables the config file).
- `WISP_FONT` — path to a TTF/OTF; `Regular` in the name is swapped for `Bold`, `Italic`,
  `BoldItalic`; `WISP_FONT_BOLD`, `WISP_FONT_ITALIC`, `WISP_FONT_BOLD_ITALIC` set style
  faces explicitly. Missing files produce a diagnostic and fall back to default search.
- `WISP_FONT_SIZE` — ab_glyph pixel height 6–96, default `18`.
- `WISP_ALPHA` — background opacity 0.1–1.0, default `0.92`; `1.0` sets opaque region.
- `WISP_PADDING` — inner padding in logical pixels, 0–64, default `8`.
- `WISP_THEME` — `auto` (default), `dark` or `light`. `auto` follows the desktop
  portal color-scheme (`org.freedesktop.appearance/color-scheme`) and falls back to dark.
- `WISP_SCHEME` — `default`, `flexoki`, `vscode`, or `kanso` color scheme.
- `WISP_COLOR_FG`, `WISP_COLOR_BG`, `WISP_COLOR_CURSOR`, `WISP_COLOR_SELECTION`,
  `WISP_COLOR_0`..`WISP_COLOR_15` — color overrides (same formats as config).
- `WISP_CURSOR_BLINK`, `WISP_BELL`, `WISP_SCROLLBAR`, `WISP_CONFIRM_CLOSE` —
  booleans (`true`/`false`); `WISP_SEARCH_SCOPE` — `pane`/`all`.
- `WISP_WINDOW_WIDTH`, `WISP_WINDOW_HEIGHT`, `WISP_GEOMETRY` (`WxH`), `WISP_FULLSCREEN`,
  `WISP_TITLE`, `WISP_APP_ID` — initial window properties.
- `WISP_KEY_REPEAT_RATE`, `WISP_KEY_REPEAT_DELAY` — override compositor repeat info.
- `WISP_SCALE` — force output scale factor (0.5–4.0) or `auto`; default follows compositor.
- `WISP_SCROLLBACK_KB` — scrollback byte cap in KB, default `1024` (1 MB), max `65536`.
- `WISP_SHELL` — shell override (beats config `shell` and `$SHELL`).
- `SHELL` — shell to spawn when no override is set, default `/bin/sh`.

Default font search scans `~/.local/share/fonts`, `~/.fonts`, `$XDG_DATA_HOME/fonts`,
`/usr/local/share/fonts`, `/usr/share/fonts`, and `/run/host/fonts` recursively for
CaskaydiaCove Nerd Font Mono, Adwaita Mono, Liberation Mono, DejaVu Sans Mono, or Noto
Sans Mono. No fontconfig/freetype link dependency.

## Measured footprint

Current release build (this checkout): 1,588,576 bytes (~1.52 MiB, stripped, no libm.so).
It grew ~92 KiB over the earlier 1,496,528-byte (1.43 MiB) footprint pass because of
the hardening fixes (input/IME/paste/config/docs features); memory numbers below are
from that earlier pass on a 1920x1080 output (not re-measured after the fixes):

- Tile 1896x1022 idle (prompt rendered, after first key): ~11.3 MiB VmRSS (11,572 kB);
  the shm buffer alone is 7,400 KiB at that size.
- Fullscreen 1920x1080 buffer idle: ~11.4 MiB (11,712 kB) fresh and ~11.7 MiB
  (12,020 kB) after first key, trimmed one-buffer phase; buffer alone is 8,100 KiB.
- Idle trimming: extra shm buffer dropped after ~250 ms; `malloc_trim`; file-backed font
  pages and clean library text/loader-cache pages dropped via `madvise(MADV_DONTNEED)`;
  XKB Compose table and keymap parsed lazily (keymap on first key). Cursor blink/active
  frames transiently rotate a second shm buffer (~+7.9 MiB, HWM ~24 MiB).
- Fractional scale still multiplies buffer bytes squared: 1.5x at 1080p ~18 MiB,
  2x ~32 MiB (wl_shm floor, not feature overhead).

Trimmed fullscreen idle is under the 12 MiB target. The floor is the 4 bytes/pixel
`wl_shm` buffer; going lower needs a smaller window, dropping features, or GPU buffers.

## Known limitations

- `wp_fractional_scale_v1` + `wp_viewporter` are used when present; integer
  `wl_output.scale` is tracked per output for surface enter/leave and hotplug, but
  `wl_output.transform` rotation metadata is not applied (normal desktop surfaces).
- No sixel/kitty graphics, no color/bitmap emoji fallback (Noto Color Emoji unsupported),
  and grapheme clusters are approximated by composing combining marks into single
  codepoints (no full ZWJ emoji sequences); unknown combining-mark pairs keep the base
  character. Outline fallback covers symbols, CJK fonts when installed, and Nerd Font PUA
  icons; uncovered glyphs still render as tofu.
- IME requires compositor `zwp_text_input_manager_v3`; preedit is shown in the status
  bar rather than inline. No drag-and-drop of external files.
- CSD has window buttons, edge resize, Alt+drag move, and no double-click-to-maximize
  or snap zones. OSC 8 hyperlinks are not implemented (smart URL detection handles links).
- Copy/paste supports `text/plain;charset=utf-8`, `text/plain`, `UTF8_STRING`, `TEXT`;
  foreign paste reads time out after 500 ms.
- Scrollback cap default 1 MB (max 64 MB) adds up to ~1 MiB over idle RSS when full;
  reflow of large scrollback allocates a temporary logical-line buffer.
