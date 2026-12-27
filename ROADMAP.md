# vesper roadmap

Possible / QoL / nice-to-have work. Effort: `S` < 1 day, `M` 1-4 days,
`L` > 1 week. Nothing scheduled; order is a suggestion.

## Shipped in 0.2.x

- **Trust & tooling** — PTY error watcher; isolated headless-sway live interaction
  tests for pointer drags, splits, palettes, themes and window state.
- **Daily workflow** — editable scrollback copy mode (word/paragraph/linewise/block
  motions, edit-before-copy modal); two-pass streaming reflow with per-chunk buffer
  reuse (no full logical-line or output-row buffers); `--restore` saves/loads tabs,
  split trees and per-pane cwds on clean exit; pane drag docking (edge split zones,
  center swap) and selection-drag precedence; keybindings cheat sheet overlay and
  scrollback export command.
- **Scrollback & search** — Unicode-aware search across all panes/tabs with
  case-sensitive, whole-word and POSIX ERE regex toggles.
- **Layout & appearance** — configurable `tab_bar` visibility, `inactive_dim`,
  `focus_follow_mouse`, `line_height`; foreground process name in tab titles;
  `--restore` layout persistence.
- **Input polish** — IME inline preedit at cursor; touchpad swipe gestures
  (horizontal switches tabs, vertical scrolls scrollback) and pinch-to-zoom font.
- **Packaging** — Arch `PKGBUILD`, RPM spec, Debian packaging recipe, man page,
  terminfo, desktop file and icon.
- **Footprint** — memory trimming only after idle; reflow buffer reuse.
- **Cheap blink** — blink flips reuse the previous frame and repaint only
  cursor/blink rows; background blur via `ext-background-effect-v1` when
  the compositor offers it and alpha < 255; fish OSC 133 prompt marks.
- **Dirty-row repaint** — per-pane row signatures (cells, theme/palette,
  cursor, blink) repaint only changed rows on plain frames; damage from
  known bands (no full-frame pixel hash on partials), last-committed
  buffer reused when free, scratch vectors recycled; `ligatures =
  false` fast path; minimal-resource profile in `config.example`.
- **Next phase delivered** — extended grapheme clustering (spacing marks,
  Indic conjuncts across virama/nukta/ZWJ with ZWNJ breaks, variation selectors,
  emoji keycaps/tag sequences, regional-indicator pairs); horizontal wheel local
  actions (tabs, Shift+scrollback) beyond mouse reporting; OSC 133 `D;exit`
  status tracking with `prompt-prev-failed`/`prompt-next-failed` navigation.
- **Kitty graphics extensions** — chunked APC transmissions, raw RGB/RGBA
  (`f=24`/`f=32`), transmit-only and place-existing actions with image/placement ids,
  source crops (`x/y/w/h`), placements in z-order and delete selectors
  (placements/data/cursor); animation frames (`a=f`) with alpha/replace composition,
  frame edit (`r`), gaps/loops/start-stop/client frame selection (`a=a`), terminal
  animation ticking, transient hints (`N=1`) with eviction priority, `U+10EEEE` unicode
  placeholders with row/column/MSB diacritics, inherited values, virtual placements
  (`p,U=1`) and underline-color placement ids, 24-bit sixel palettes, file/POSIX-shm
  transmission (`t=f`/`t=s`, size/offset, regular-file checks), and feature-query
  replies (`a=q`).
- **Unicode, accessibility & shell phase** — semantic accessibility tree with
  screen-reader announcements, preferences UI, full Unicode 15.1 property tables,
  grapheme-aware UI width/truncation, richer OSC 133 metadata plus Bash/Zsh/Fish/Dash/
  PowerShell hooks, and narrower kitty edge features (indexed formats, image numbers,
  relative placements, temporary-file medium).
- **Session daemon & multiplexer phase** — persistent `vesper --daemon` sessions over
  Unix control/data sockets; attach/detach/reattach with raw log replay, resize,
  list/kill, open-in-cwd creation, multiple concurrent clients with shared input and
  broadcast output, and palette `detach-session`.
- **Performance & footprint phase** — 8 MiB/32-entry image decode cache budget with
  8 MiB/4096-entry glyph raster cache budget and idle/unfocus trimming; ASCII fast
  paths for grapheme splitting/width and cell printing.
- **Wide-cluster & session-UI phase** — in-place wide-cluster upgrade preserving
  neighbors for VS16 emoji, keycaps, flags, Hangul and pictographic ZWJ clusters;
  palette `new-session-window` (spawn fresh daemon session window in focused cwd) and
  `list-sessions` (daemon session overview panel).
- **Session picker & output phase** — filterable `attach-session` palette picker that
  attaches a window to an existing daemon session; OSC 133 command output ranges with
  `prompt-copy-output`, `prompt-prev-output` and `prompt-next-output` copy/jump actions
  and prompt output block tests.
- **Protocol & input polish phase** — custom tab stops, rectangular
  `DECERA`/`DECFRA`/`DECCRA`, `DECRQCRA` checksums, SGR 53/55 overline, DECSCA cell
  protection and selective erase, DECBKM/LNM/DECNKM modes wired to the keyboard encoder,
  OSC 22 pointer shapes via Wayland cursor-shape, title stack, XTSAVE/XTRESTORE, and
  palette `toggle-broadcast-input` for broadcasting keys to all panes.
- **Terminal integration & UI polish phase** — G0-G3 character sets with DEC special
  graphics/UK and SO/SI/SS2/SS3, DECSERA selective rectangular erase, OSC 633 shell
  integration aliases, XTQMODKEYS query, iTerm2 SetUserVar/SetBadgeFormat (tab badges
  and palette `copy-user-vars`), dracula/nord schemes, pane resize palette commands,
  search scope toggle, and clear-all notifications.
- **Margins, modes & workspace polish phase** — DECLRMM (?69)/DECSLRM left/right
  margins, reverse video (?5), reverse wraparound (?45), alternate-screen wheel
  mode (?1007), xterm window/title reports (CSI 15/16/19/20/21 t), search match
  counter and search-clear command, swap-pane-prev/next, last-tab toggle,
  rename-tab palette command, and Catppuccin Mocha/Tokyo Night schemes.
- **App-UX polish phase** — close-tab/pick-tab/cycle-scheme/toggle-tab-bar/
  toggle-dnd/dismiss-toasts commands, tab context menu move-left/right/close-others,
  invalid regex search error feedback, palette footer hints and empty state,
  Home/End/PgUp/PgDn navigation in menus/notifications, DND modal toggle.
- **Usability hardening phase** — confirm_close guards bulk close-other-panes/tabs,
  contextual palette footer hints, modal mouse-wheel routing, keyboard navigation with
  highlighted rows in action/tab menus, notification modal footer hint, copy/paste/
  copy-mode/zoom status feedback, startup config diagnostic summary, CLI session
  validation and daemon-unavailable errors, native font family fallback,
  color-editor chip/button spacing, popup-menu tooltip suppression, toast placement
  below pane toolbar, and contextual prefs capture hint.

## Later (months)

- Optional polish and renderer-width edge cases.

## Maybe (someday)

- Optional GPU backend (EGL/dmabuf) for 4K/8K windows

## Not planned

Native X11, Windows/macOS, GPU as default, tabs-with-tearoff IDE features,
config scripting language.

## Suggested order

1. Optional GPU backend only if it stays compatible with the footprint budget.
2. Later polish items if they remain within the footprint budget.

## Rough sizing snapshot

- Quick wins (S): polish and edge cases.
- Medium (M): GPU experiment.
- Large (L): GPU backend. Core grapheme, daemon/session, kitty and packaging phases
  are delivered.
