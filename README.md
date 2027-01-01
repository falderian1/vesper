# vesper

Lightweight Wayland-native terminal emulator in Rust. Single window per process,
software-rendered via `wl_shm`, no GPU, no toolkit.

## Build & run

```sh
cargo build --release
./target/release/vesper
```

CLI options: `--help`, `--version`, `--config PATH`, `--cwd PATH`, `--command CMD`
(`-d`, `-e` short forms; `--command` runs via `shell -c` in the initial pane),
`--geometry WxH`, `--fullscreen`, `--title TITLE`, `--class CLASS` / `--app-id ID`,
`--restore` (reload tabs/panes layout saved on clean exit), `--session NAME`/`-s`
(attach or create a persistent daemon session, open-in-cwd when creating),
`--daemon`, `--list-sessions`, `--kill-session NAME`, `--rename-session OLD=NEW`,
`--new-session`, and `--check-config`
(validate config, report diagnostics, exit non-zero on issues).
Run `cargo test` for the unit test suite (VT grid, reflow, fuzz/golden checks,
selection, key encoding, renderer, config, URL/smart tokens, bindings, themes,
protocol replies).

## Features

- PTY + `$SHELL`, resize with soft-wrap reflow, 256-color + truecolor,
  bold/dim/italic/underline/reverse/strike, wide chars, cursor blink, alternate screen,
  scrollback (1 MB default, wheel to scroll).
- Ligatures via rustybuzz shaping (`->`, `=>`, `!=`, `===`, ...).
- Font variants: regular / bold / italic / bold-italic files, mmap'd and lazily loaded.
- HiDPI: `wp_fractional_scale_v1` + `wp_viewporter` (fractional scales crisp, e.g. 1.5),
  per-output integer `wl_output` scale tracking and output hotplug; without viewporter
  fractional requests fall back to integer buffer scale. `VESPER_SCALE=1.5` forces a scale.
- Mouse reporting: DEC modes 1000 / 1002 / 1003 with SGR (1006), legacy X10, UTF-8 (1005),
  urxvt (1015) and SGR-Pixels (1016) encoding; horizontal wheel reporting; local
  horizontal wheel switches tabs (Shift+horizontal wheel scrolls scrollback); Shift+drag
  keeps local selection; wheel sends arrow keys in alternate screen; fractional trackpad
  deltas accumulate into smooth scrolling. Optional `pointer-gestures-v1`: two-finger
  swipe left/right cycles tabs, vertical swipe scrolls scrollback, pinch zooms font size.
- Cursor shapes via `wp_cursor_shape_v1` (I-beam over text, hand on tab controls, resize
  cursors on CSD edges); CSD edge drag starts `xdg_toplevel.resize`.
- Primary selection (`zwp_primary_selection_device_manager_v1`) + middle-click paste.
- Transparency: premultiplied ARGB buffer with configurable background alpha.
- Dark and light themes, plus 40 premade color schemes (`default`, `flexoki`,
  `gruvbox`, `dracula`, `nord`, `tokyo-night`, and 30 popular community themes
  like `everforest`, `monokai`, `ayu`, `nightfox`, `github`, `modus`; full
  list: run `vesper --theme-preview`). Each has dark and light palettes.
  Default `theme = auto` follows the desktop
  color scheme through the XDG portal and updates live; `Ctrl+Shift+L` toggles manual
  dark/light, `Ctrl+Shift+A` returns to auto. Schemes switch via config `scheme`,
  `VESPER_SCHEME`, or command palette.
- Command palette (`Ctrl+Shift+P`): filter commands with typing, Up/Down/PgUp/PgDn
  select, Enter runs; shows a footer key hint and an empty-state message, and includes
  tabs/panes, theme modes, schemes, search, copy mode, URL hints, etc.
  Also lists runtime-configurable settings (`Setting: key = value`): Enter cycles
  enums/booleans or opens an inline validated editor for numbers, colors, shell, title.
  Changes are written back to the active config file (comments/other lines preserved;
  `reload-config` re-reads the file). Keybinding entries
  (`Keybinding: key_<command> = chord`) let you rebind or disable hotkeys from the
  palette (`none` disables) and are saved to `key_<command>` as well. Saved changes
  report `saved <key> -> <path>`; env-overridden settings show `[env]`; `Ctrl+R` on a
  setting removes its config key to reset it to default. Palette settings include
  `tab_bar`, `inactive_dim`, `focus_follow_mouse`, and `line_height`.
  Preferences (`Ctrl+Shift+,` or main menu): centered settings UI with category sidebar
  (Appearance/Terminal/Layout/Input/Colors/Keybindings), toggles, sliders, color
  swatches/presets, theme preview, editable values (font variants, ligatures, osc52,
  scale, geometry, app_id), keybinding capture and reset, keyboard focus ring and
  clickable controls. Tab strip exposes a `≡` main menu (split/zoom/close pane actions
  live there) and `»` overflow menu; search shows a panel with toggle
  buttons and clickable results; copy mode has a toolbar; confirmation/error dialogs and
  notification history are centered modals (`c` or palette `clear-notifications` clears
  all, `d` toggles do-not-disturb); OSC notifications show dismissible toasts. Do not
  disturb (`toggle-dnd` or main menu) suppresses desktop `notify-send` popups and toasts
  while still recording notification history, and marks tab titles with `☾`.
  Hover tooltips (after a 3s delay) cover chrome/dialogs and selected rows use
  accent focus borders.
- Search (`Ctrl+Shift+F`): type query, live match count and highlight (Unicode
  case-insensitive by default, joins soft wraps, maps wide cells), Enter/Down next,
  Up previous, Esc close; palette commands toggle regex (`search-regex`), case
  sensitivity (`search-case`), and whole-word matching (`search-word`), shown as
  flags in the status bar. The `All` search-panel toggle or palette `search-scope`
  switches between focused-pane and all tabs/panes scope (`search_scope = all`);
  the panel shows `[current/total]` matches and palette `search-clear` resets the query.
  Invalid regular expressions show `[invalid regex]` in the panel and the error in the
  status bar instead of silently returning no matches. Paste with Ctrl+V;
  `Alt+Up`/`Alt+Down` cycle recent search queries.
- Keyboard copy mode (`Ctrl+Shift+G`): vi-style h/j/k/l/arrows move, w/b/e word motion,
  `^` first non-blank, `{`/`}` paragraph, g/G top/bottom, 0/$ logical line ends across soft
  wraps, PgUp/PgDn page, v/space set anchor, V linewise selection, Ctrl+V block selection,
  y/Enter copy and exit; `i` opens an Edit copy modal to tweak the selection before
  copying (Enter copies, Alt+Enter inserts newline, Esc returns). View scrolls to keep
  the cursor visible.
- Scrollbar indicator in a reserved gutter (no overlap of the last column); XKB Compose
  table (Multi_key sequences) plus dead-key composition (XKB + expanded table incl.
  Vietnamese accents, spacing-accent fallback, pending dead key shown in status bar) and
  combining-mark attachment (e + U+0301 -> é, attached to wide lead/wrap-pending cell);
  DECSCUSR cursor shapes (block/underline/bar, blink/steady); OSC 4 palette overrides,
  OSC 10/11/12 color set/query/reset; OSC 7 cwd tracking for new tabs/splits; per-tab
  cwd; configurable keybindings (`key_<command>`).
- Configurable inner padding around the grid (`VESPER_PADDING`, default 8 px) and
  gap between split panes (`VESPER_PANE_GAP`, default 1 px).
- Persistent daemon sessions / built-in multiplexer: `--session NAME` auto-starts a
  background `vesper --daemon`, attaches the initial pane over a Unix socket, and keeps
  the shell alive when the window closes (detach); reattaching replays the session log
  to reconstruct terminal state. `--list-sessions`, `--kill-session NAME`,
  `-s NAME -d PATH` open-in-cwd, palette command `Detach session`
  (`key_detach-session` / `detach-session`), control-socket resize, and a 16 MiB
  in-memory output log cap (multiple clients attach concurrently with shared input and
  broadcast output; splits/new tabs remain local).
- Tabs and split panes (binary split tree, per-pane PTY, active-pane border);
  `tab_bar = auto|always|never`, `inactive_dim` dims unfocused pane text,
  `focus_follow_mouse` focuses panes on pointer hover, `line_height` scales row
  height. Tab titles prefer pane title → foreground process name → cwd basename → `vesper`.
  `--restore` saves tabs/splits/focus/zoomed state and per-pane cwds on clean exit
  to `$XDG_STATE_HOME/vesper/layout` and reloads them at startup.
- Server-side decorations via `xdg-decoration` when the compositor provides them;
  falls back to a built-in tab/title strip (CSD) with minimize/maximize/close buttons
  (opaque region set when alpha=255); title falls back to pane title → foreground
  process name → cwd basename → `vesper`.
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
  emoji with outline glyphs and CKD/bitmap color emoji via `Noto Color Emoji` (PNG
  decoding in-process).
- URL hints: `Ctrl+Shift+O` underlines all visible URLs in the active pane and overlays
  one-key hints; press the displayed key to open with `xdg-open` (Esc cancels). Wrapped
  URLs and `www.` links are joined/detected, trailing punctuation trimmed; when more than
  36 URLs are visible a status note reports how many are shown (scroll to reveal more).
- OSC 0/2 window title (including `?` query replies), OSC 7 working-directory
  reporting preferred over process cwd, OSC 10/11/110/111/112 colors, OSC 52 clipboard set/query (writes clipboard/primary, replies to
  `?` queries), OSC 8 hyperlinks (underlined, Ctrl+click/right-click/URL hints, relative
  URI open), OSC 9/777 desktop notifications (`notify-send`), OSC 133 shell prompt marks
  with grouped prompt/command entries (aid, extracted/explicit cmdline, exit code,
  duration, cwd/user/host context; automatic Bash/Zsh/Fish/Dash/PowerShell hooks)
  (including `D;exit` status tracking and failed-command jump commands),
  bracketed paste, DEC private
  modes (alt screen, cursor, autowrap, origin, focus reporting `?1004`, blink `?12`),
  xterm `modifyOtherKeys` (`>4;2m`, CSI 27 encoding), DSR/DA1/DA2 replies (only advertised
  capabilities), DEC 2026 synchronized output (per-pane gating with a 1.5 s timeout, reset on
  focus/tab switch), kitty keyboard protocol (CSI-u, event types, alternate keys,
  stack/push/pop/set flags), application keypad mode (DECKPAM), IME via optional
  `text-input-v3` (inline preedit drawn at cursor, commit routed to modals/PTY,
  delete-surrounding bounded in modals, UTF-8 safe), grapheme-cluster storage (combining
  marks, spacing marks, ZWJ sequences, emoji modifiers/regional indicators/keycaps/tag
  sequences, variation selectors, Hangul jamo/syllable composition, prepend characters,
  Extended_Pictographic ZWJ boundaries, and Indic conjuncts across virama/nukta/ZWJ with
  ZWNJ breaks; classification uses exact embedded Unicode 15.1 GCB/InCB/
  Extended_Pictographic property tables; wide-cluster upgrade widens narrow cells and
  shifts neighbors when VS16 emoji, keycap, regional-indicator, ZWJ-pictographic or
  Hangul clusters become double-width), sixel and kitty/vesper graphics placements (chunked APC uploads, PNG + raw
  RGB/RGBA, transmit-only/place-existing via image/placement ids, source crops, z-order,
  delete selectors, animation frames with composition and controls (`a=f`/`a=a`, gaps,
  loops, client/terminal-driven playback, transient hints `N=1` with transient
  eviction), `U+10EEEE` unicode placeholder rendering with diacritic row/column/MSB
  metadata, virtual placements (`p,U=1`), underline-color placement ids and inherited
  placeholder values, 24-bit sixel palettes, file and POSIX shared-memory transmission
  (`t=f`/`t=s`/`t=t` with regular-file safety checks, temp-file unlink and offset/size),
  indexed palette formats (`f=8`/`f=16`), image numbers (`I=` with creation replies),
  relative placements (`P`/`Q` + `H`/`V` offsets and cascade cleanup), feature-query
  replies (`a=q` `e=f/a/c/T`), and vesper W commands), Wayland drag-and-drop of text/uri-list and
  plain text (paths shell-quoted into the target pane; copy action negotiated for
  version-3 data offers; target pane previewed while dragging).
- Split panes can be equalized via palette `Equalize split panes` (`equalize-splits`).
- iTerm2 integration: `OSC 1337 ;SetMark` scrollback marks with
  `mark-prev`/`mark-next` navigation, `OSC 1337 ;Notify=title;body`
  notifications, and inline PNG images (`OSC 1337 ;File=inline=1;...`).
- OSC 9;4 progress state renders percentage/error/paused/indeterminate suffixes in tab
  titles; DCS DECRQSS subset replies cover SGR (`m`), scroll region (`r`), cursor style
  (` q`), DECSCA (`"q`) and DECSCL (`"p`); SGR `4:x` underline styles (single/double/
  curly/dotted/dashed), `58`/`59` underline colors and SGR `53`/`55` overline render
  per cell.
- Protocol coverage also includes custom tab stops (`HTS`, `TBC`, `CHT`/`CBT`),
  rectangular `DECERA`/`DECFRA`/`DECCRA` and selective `DECSERA` (`$ {`) operations,
  `DECRQCRA` checksums, `DECSCA` protected cells with selective erase, `DECBKM` (?67),
  `LNM` (mode 20), `DECNKM` (?66), `XTSAVE`/`XTRESTORE` saved private modes, G0-G3
  character sets with DEC special graphics/UK and `SO`/`SI`/`SS2`/`SS3`, `OSC 633`
  shell-integration aliases, `XTQMODKEYS` (`CSI ? 4 m`), iTerm2 `SetUserVar`/
  `SetBadgeFormat` (tab badges and palette `copy-user-vars`), `OSC 22` pointer shapes
  mapped to Wayland cursor-shape, and a 10-entry title stack (`CSI 22/23 t`).
  Terminal modes include left/right margins (`DECLRMM ?69`/`DECSLRM`), reverse video
  (`?5`), reverse wraparound (`?45`) and alternate-screen wheel arrows (`?1007`);
  XTWINOPS reports cover `CSI 15/16/19/20/21 t` (pixel size, cell size,
  text area, icon label and window title).
- Session daemon `--rename-session OLD=NEW` and `--new-session` CLI; desktop actions
  `New Session` / `New Fullscreen Window`, AppStream metainfo, tab custom titles persist
  in `--restore` layout, command palette floats recent commands first.
- UX polish: palette commands `close-tab`, `pick-tab` (menu tab switcher),
  `cycle-scheme`, `toggle-tab-bar`, `toggle-dnd`, and `dismiss-toasts`; tab context menu
  gains move-left/right and close-other-tabs; nav/notifications support Home/End (and
  PgUp/PgDn in notifications); main menu exposes tab picker, close tab, scheme cycle,
  tab-bar toggle and DND.
- Usability hardening: close-other-panes/tabs honor `confirm_close`; context and tab
  menus support arrows/j/k/Home/End/Enter with selected-row highlight; mouse wheel moves
  modal selections or scrolls preferences/cheatsheet/notifications; palette footer hints
  adapt to setting and keybinding rows; copy, paste, copy-mode and zoom report status
  feedback; `--list-sessions` reports daemon errors and session/rename flags validate
  names; startup shows config diagnostic count briefly.
- Scrollbar is interactive (click/drag track and thumb); `Shift+PageUp/PageDown` scrolls
  the scrollback; `F3`/`Shift+F3` repeats last search; palette commands for select-all,
  clear-scrollback, reset-terminal, prompt-prev/next, prompt-prev-failed/next-failed,
  prompt-first/last, prompt-copy-command, prompt-copy-output,
  prompt-prev-output/prompt-next-output, detach-session, new-session-window,
  list-sessions, attach-session, equalize-splits, mark-prev, mark-next,
  move-tab-left/right, copy-line, prompt-copy-cwd, close-other-panes,
  close-other-tabs, toggle-broadcast-input (send keys to every pane),
  resize-pane-left/right/up/down, copy-user-vars, search-scope, search-clear,
  swap-pane-prev/next, last-tab, rename-tab, clear-notifications,
  search option toggles,
  show key bindings overlay (`Ctrl+Shift+?`), and export focused pane scrollback to
  `$XDG_STATE_HOME/vesper/scrollback-<timestamp>.txt`; generic right-click menu on
  empty cells (Paste/Select all/Clear scrollback/Reset terminal); `copy_on_select`
  copies non-empty selections to clipboard automatically.
- `wl_output.transform` is applied to the surface via `set_buffer_transform`; double-click
  empty CSD titlebar maximizes the window.
- Accessibility: semantic accessibility tree (roles/names/values/selected/focused
  states) for all custom-drawn modals, palette, preferences, search, notifications,
  copy mode, menus, tabs, panes and toolbar; `screen_reader = true` (or
  `VESPER_SCREEN_READER=1`) announces focused controls, status messages and
  notifications through `spd-say` (fallback `espeak-ng`/`espeak`, custom command via
  `VESPER_SCREEN_READER_CMD` where `{}` is substituted or text appended); palette command
  `Copy accessibility tree` (`a11y-tree`) copies the current semantic tree as text.
- Packaging: `vesper.1` man page, `vesper.ti` terminfo source, `vesper.desktop`, shell
  completions for Bash/Zsh/Fish (`packaging/completions/`), Arch `PKGBUILD`, RPM spec
  (`packaging/vesper.spec`) and Debian packaging recipe (`packaging/debian/`).

## Keybindings

- `Ctrl+Shift+C` / `Ctrl+Shift+V` — copy selection / paste clipboard.
- `Ctrl+Shift+L` — toggle manual dark / light theme (disables system auto-follow).
- `Ctrl+Shift+A` — return to auto theme mode (follow desktop portal color-scheme).
- `F11` — toggle fullscreen. `Ctrl+Shift+P` palette also exposes maximize, minimize,
  reload config, show config diagnostics, and quit. `Ctrl+Shift+,` opens Preferences;
  `notifications` command opens notification history.
- `Ctrl+Shift+?` — show key bindings overlay (Up/Down/j/k and PgUp/PgDn scroll when
  the list overflows; Esc/q or any other key closes). Also available in palette
  as `Show key bindings` (`keybindings`).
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
  `Ctrl`+click opens URL/path/email; drag selects text, and dragging a pane (without
  extending a text selection first) into another pane swaps them without holding a
  modifier; `Ctrl+Shift`+drag a pane previews a drop zone — center swaps, left/right/
  top/bottom edges dock the dragged pane beside the target on release; `Ctrl+Shift`+drag
  a divider resizes panes (divider shows resize
  cursor); edge drag auto-scrolls; middle click pastes
  primary; `Shift`+mouse forces local selection while an app grabs the mouse;
  right-click opens the smart action menu.
- Tab strip: click to switch, click `x` or middle-click to close, click `+` to open a tab,
  drag a tab to reorder, drag a tab out of the strip to detach it to a new vesper window
  (forked child inherits the running panes/PTYs, preserving live shell state);
  focused pane can also be detached to a new window via palette `Detach focused pane`
  (`key_detach_pane`); long tab
  lists shrink to fit without overflowing; tab titles and UI text are truncated by cell
  display width (wide chars count 2). CSD window buttons minimize / maximize / close sit
  at the right; click a tab with Alt held or drag empty strip area to move the window;
  drag window edges to resize (CSD). `--title`/`--class`/`--geometry`/`--fullscreen`
  override config defaults.

## Configuration

Optional config file at `$XDG_CONFIG_HOME/vesper/config` (normally
`~/.config/vesper/config`). Set `VESPER_CONFIG=/path/to/file` to use another path, or set it
empty to disable file loading. Format is `key = value`, `#` starts a comment (a leading
`#rrggbb` color value is recognized), quotes are optional, `~/` expands in paths and
relative `font`/`shell` paths resolve against the config file's directory. Unknown keys
and invalid values are collected as diagnostics (printed to stderr, summarized in a
startup status message, shown via palette "Show config diagnostics", and returned
non-zero by `--check-config`). See
`config.example` for a documented template.

Keys: `font`, `font_bold`, `font_italic`, `font_bold_italic`, `font_size`, `alpha`,
`padding`, `pane_gap`, `margin`, `theme`, `scheme`, `scale`, `scrollback_kb` (max 65536), `shell`,
`cursor_blink`, `bell`, `scrollbar`, `confirm_close`, `copy_on_select`
(default false), `osc52_write` (default true), `screen_reader` (default false, announce
focused controls/status via `spd-say`),
`search_scope` (`pane`/`all`), `tab_bar` (`auto`/`always`/`never`, default auto),
`inactive_dim` (default false), `focus_follow_mouse` (default false),
`line_height` (0.8..2.0, default 1.0),
`color_fg`, `color_bg`,
`color_cursor`, `color_selection`, `color0`..`color15` (ANSI palette overrides),
`geometry` or `window_width`/`window_height`, `fullscreen`, `title`, `app_id`/`class`,
`key_repeat_rate`, `key_repeat_delay`; plus `key_<command-id> = <combo>` keybinding
overrides (for example `key_new_tab = alt+n`, `key_search = ctrl+shift+f`; value `none`
disables; ids: `new-tab`, `close-pane`, `split-lr`, `split-tb`, `split-auto`,
`next-pane`, `prev-pane`, `pane-zoom`, `next-tab`, `prev-tab`, `toggle-theme`,
`theme-dark`, `theme-light`, `theme-auto`, `url-hints`, `smart-select`, `action-menu`,
`search`, `copy-mode`, `copy`, `paste`, `zoom-in`, `zoom-out`, `zoom-reset`, `palette`,
`scheme-default`, `scheme-flexoki`, `scheme-vscode`, `scheme-kanso`,
`scheme-gruvbox`, `scheme-solarized`, `scheme-dracula`, `scheme-nord`,
`scheme-catppuccin-mocha`, `scheme-tokyo-night`, plus 30 more `scheme-<id>`
community themes (full list: `vesper --theme-preview`), `fullscreen`,
`maximize`, `minimize`, `config-errors`, `reload-config`, `merge-tab`,
`pane-move-tab`, `pane-next-tab`, `pane-prev-tab`, `detach-pane`, `detach-tab`,
`select-all`, `clear-scrollback`, `reset-terminal`, `prompt-prev`, `prompt-next`,
`prompt-prev-failed`, `prompt-next-failed`, `prompt-first`, `prompt-last`,
`prompt-copy-command`, `prompt-copy-output`, `prompt-prev-output`,
`prompt-next-output`, `detach-session`, `new-session-window`, `list-sessions`,
`attach-session`,
`search-regex`, `search-case`, `search-word`, `search-scope`, `resize-pane-left`,
`resize-pane-right`, `resize-pane-up`, `resize-pane-down`, `copy-user-vars`,
`search-clear`, `swap-pane-prev`, `swap-pane-next`, `last-tab`, `rename-tab`,
`close-tab`, `pick-tab`, `cycle-scheme`, `toggle-tab-bar`, `toggle-dnd`,
`dismiss-toasts`, `clear-notifications`, `keybindings`, `export-scrollback`, `quit`).
`--restore` saves the layout on clean exit under `$XDG_STATE_HOME/vesper/layout`
(default `~/.local/state/vesper/layout`) and loads it on the next `--restore` start.
Precedence: `VESPER_*` environment variables > config file > defaults.

- Shortcut matching falls back to the physical US key position (`evdev`), so
  `Ctrl`/`Alt` keybindings and `Alt+1..9` keep working across keyboard layouts
  (e.g. US/Russian dual-layout). Palette/search text fields also accept `Ctrl+V`
  and `Ctrl+U` by physical key. The palette exposes a font picker listing installed
  monospace fonts, plus `font_size` (and font size +/-/reset commands).
  `padding`, `pane_gap`, and `margin` open preset value lists (no text edit field).

## Environment

- `VESPER_CONFIG` — config file path (empty disables the config file).
- `VESPER_FONT` — path to a TTF/OTF; `Regular` in the name is swapped for `Bold`, `Italic`,
  `BoldItalic`; `VESPER_FONT_BOLD`, `VESPER_FONT_ITALIC`, `VESPER_FONT_BOLD_ITALIC` set style
  faces explicitly. Missing files produce a diagnostic and fall back to default search.
- `VESPER_FONT_SIZE` — ab_glyph pixel height 6–96, default `18`.
- `VESPER_ALPHA` — background opacity 0.1–1.0, default `0.92`; `1.0` sets opaque region.
- `VESPER_PADDING` — inner padding in logical pixels, 0–64, default `8`.
- `VESPER_PANE_GAP` — gap between split panes in logical pixels, 0–64, default `1`.
- `VESPER_MARGIN` — outer margin around the pane grid, 0–64, default `0`.
- `VESPER_TAB_BAR` — `auto` (default), `always` or `never`.
- `VESPER_INACTIVE_DIM`, `VESPER_FOCUS_FOLLOW_MOUSE` — booleans, default `false`.
- `VESPER_LINE_HEIGHT` — row line-height multiplier 0.8–2.0, default `1.0`.
- `VESPER_THEME` — `auto` (default), `dark` or `light`. `auto` follows the desktop
  portal color-scheme (`org.freedesktop.appearance/color-scheme`) and falls back to dark.
- `VESPER_SCHEME` — `default`, `flexoki`, `vscode`, `kanso`, `gruvbox`, `solarized`,
  `dracula`, `nord`, `catppuccin-mocha`, or `tokyo-night` color scheme.
- `VESPER_COLOR_FG`, `VESPER_COLOR_BG`, `VESPER_COLOR_CURSOR`, `VESPER_COLOR_SELECTION`,
  `VESPER_COLOR_0`..`VESPER_COLOR_15` — color overrides (same formats as config).
- `VESPER_CURSOR_BLINK`, `VESPER_LIGATURES` (false skips rustybuzz shaping),
  `VESPER_BELL`, `VESPER_SCROLLBAR`, `VESPER_CONFIRM_CLOSE`,
  `VESPER_COPY_ON_SELECT`, `VESPER_OSC52_WRITE`, `VESPER_SCREEN_READER` — booleans (`true`/`false`);
  `VESPER_SEARCH_SCOPE` — `pane`/`all`.
- `VESPER_WINDOW_WIDTH`, `VESPER_WINDOW_HEIGHT`, `VESPER_GEOMETRY` (`WxH`), `VESPER_FULLSCREEN`,
  `VESPER_TITLE`, `VESPER_APP_ID` — initial window properties.
- `VESPER_KEY_REPEAT_RATE`, `VESPER_KEY_REPEAT_DELAY` — override compositor repeat info.
- `VESPER_SCALE` — force output scale factor (0.5–4.0) or `auto`; default follows compositor.
- `VESPER_SCROLLBACK_KB` — scrollback byte cap in KB, default `1024` (1 MB), max `65536`.
- `VESPER_SHELL` — shell override (beats config `shell` and `$SHELL`).
- `SHELL` — shell to spawn when no override is set, default `/bin/sh`.

Default font search scans `~/.local/share/fonts`, `~/.fonts`, `$XDG_DATA_HOME/fonts`,
`/usr/local/share/fonts`, `/usr/share/fonts`, and `/run/host/fonts` recursively for
CaskaydiaCove Nerd Font Mono, Adwaita Mono, Liberation Mono, DejaVu Sans Mono, or Noto
Sans Mono. No fontconfig/freetype link dependency.

## Measured footprint

See `DESIGN.md` § "Budget vs measured" for build size and RSS numbers.

## Known limitations

- `wp_fractional_scale_v1` + `wp_viewporter` are used when present; integer
  `wl_output.scale` and `wl_output.transform` are tracked per output (surface buffer
  transform applied).
- Graphics support covers sixel and kitty/vesper PNG placements (chunked uploads, raw
  RGB/RGBA, indexed palette `f=8`/`f=16`, placement reuse ids, image numbers `I`,
  source crops, z-order, delete selectors, relative placements `P`/`Q` with `H`/`V`,
  animation frames/composition/controls/transient hints, unicode placeholder grids with
  diacritics and virtual placements, 24-bit sixel palettes, direct/file/shm/temp-file
  transmission and feature queries); animation frames with transient hints are tracked
  and preferred for eviction under the 256-image cap. Grapheme clusters store combining marks/ZWJ/emoji modifiers/regional
  indicators, Hangul jamo/syllables, prepend characters and Extended_Pictographic ZWJ
  rules, and Indic linker conjuncts with embedded Unicode 15.1 GCB/InCB/ExtPict property
  tables; rendering/cell width for a few unusual clusters and combining-mark pairs
  remains approximate. Outline fallback covers symbols, CJK
  fonts when installed, Nerd Font PUA icons, and Noto Color Emoji color bitmaps when
  installed; uncovered glyphs still render as tofu.
- IME requires compositor `zwp_text_input_manager_v3`; inline preedit is drawn at the
  cursor.
- CSD has window buttons, edge resize, Alt+drag move, double-click-empty-titlebar
  maximize, and no snap zones.
- Copy/paste supports `text/plain;charset=utf-8`, `text/plain`, `UTF8_STRING`, `TEXT`;
  foreign paste reads time out after 500 ms.
- Capability/mode queries: DECRQM replies are provided for DEC private modes
  advertised by vesper (e.g. 2026, 2004); other private modes reply `0` (not
  recognized). XTWINOPS window queries such as `CSI 14/15/16/18/19/20/21 t` and the
  kitty `CSI ? u` flag query are answered with current values where applicable;
  unsupported Kitty/XTWINOPS extensions are intentionally not implemented.
- Scrollback cap default 1 MB (max 64 MB) adds up to ~1 MiB over idle RSS when full;
  reflow streams source rows through two passes and only holds one output chunk per
  logical line.

## Releasing

Releases are tag-triggered by `.github/workflows/release.yml`:

```sh
scripts/release.sh          # bump patch, test, commit, tag vX.Y.Z, push
scripts/release.sh minor
scripts/release.sh 0.3.0
scripts/release.sh --no-push
```

The script updates `PKGBUILD`, `Cargo.toml`, and `Cargo.lock`, runs
`cargo test --locked`, creates a release commit, tags `vX.Y.Z`, and pushes the
branch and tag atomically. The workflow then builds the package, `.sha256`,
and `pakt.json`.

Enable the local pre-push guard once per clone:

```sh
git config core.hooksPath .githooks
```

It refuses `master` pushes unless the matching `v<pkgver>` tag is included,
so forgotten version bumps cannot silently skip a release.
