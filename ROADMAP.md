# wisp roadmap

Drawn overview of possible / QoL / nice-to-have work. Effort tags: `S` < 1 day,
`M` 1-4 days, `L` > 1 week. Nothing here is scheduled; order is a suggestion.

```
                    wisp ── lightweight Wayland terminal
 ───────────────────────────────────────────────────────────────────────────────
  SHIPPED (v0.1 + updates)
  PTY+VT ─ truecolor ─ ligatures ─ 4 font faces ─ outline fallback
  themes auto/manual + flexoki/vscode/kanso ─ command palette ─ configurable keys
  tabs + panes (auto-split, DnD dock/swap, divider drag, tab reorder/detach)
  smart selection/actions ─ URL hints ─ search/copy mode/scrollbar
  OSC 7 cwd ─ CLI (--config/--cwd/--command/--help/--version)
  dead keys ─ DECSCUSR ─ OSC 10/11 ─ clipboard/primary ─ fractional HiDPI
  mouse reporting (1000/1002/1003/1005/1006/1015/1016, smooth scroll) ─ CSD resize
  reflow ─ fuzz + golden tests ─ signal cleanup
  XKB Compose ─ kitty keyboard/CSI-u ─ IME text-input-v3 ─ combining marks
  DEC 2026 sync output ─ pane zoom ─ true tab detach (fork, live PTYs)
  man page + terminfo + PKGBUILD ─ PTY/signal tests ─ CJK outline fallback
  [~1.43 MiB binary] [62 tests] [no libm.so; lazy keymap/compose; cache caps]
 ───────────────────────────────────────────────────────────────────────────────
  NEXT ── quality of life                                            (weeks)
  ┌───────────────────────────────┐   ┌───────────────────────────────┐
  │ A. Trust & tooling            │   │ B. Daily workflow             │
  │  watcher for PTY errors   (S) │   │  true detach preserving      │
  │  PTY/signal integration(M)    │   │  running panes (fork)  done   │
  └───────────────────────────────┘   └───────────────────────────────┘
   (config file shipped — see README.md / config.example)
  ┌───────────────────────────────┐   ┌───────────────────────────────┐
  │ C. Scrollback & search        │   │ D. Input polish               │
  │  Ctrl+Shift+F search      (M) │   │  xkb compose/dead keys (S)    │
  │  keyboard copy mode       (M) │   │  DECSCUSR cursor shapes(M)    │
  │  scrollbar indicator      (S) │   │  OSC 10/11 color query (S)    │
  │  scrollback line numbers  (S) │   │  configurable keybindings (M) │
  └───────────────────────────────┘   └───────────────────────────────┘
  ┌───────────────────────────────┐   ┌───────────────────────────────┐
  │ E. Packaging                  │   │ F. Footprint                  │
  │  .desktop + icon          (S) │   │  own sincosf/tanf, drop (M)   │
  │  --help / --version       (S) │   │  libm (~0.4 MiB)              │
  │  man page                 (S) │   │  idle cache trim + hard   (S) │
  │  terminfo entry / AUR     (S) │   │  caps on glyph/shape cache    │
  └───────────────────────────────┘   └───────────────────────────────┘
 ───────────────────────────────────────────────────────────────────────────────
  LATER ── nice to have                                             (months)
   ├─ Text: full grapheme cluster storage (ZWJ emoji), color bitmap emoji
   ├─ Links: OSC 8 hyperlinks (click already works via smart URL detection)
   ├─ Shell: OSC 133 prompt marks (jump to prompt, exit status gutter)
   ├─ Alerts: visual bell, urgency hint, OSC 9/777 desktop notifications
   ├─ DnD: wl_data_device drag-and-drop (text/uri-list, paste path quoting)
   ├─ Rendering: damage rects, cursor-only blink redraw, dirty row cache
   ├─ Visual: background blur via ext-background-effect-v1 when compositor offers
   ├─ Multi-output: per-surface scale tracking, transforms, output hotplug
   ├─ Tabs: swap panes, divider drag (pane zoom + per-tab cwd done)
   └─ Mouse: horizontal axis reporting done (gesture scroll still line-based)
 ───────────────────────────────────────────────────────────────────────────────
  MAYBE ── big bets                                                 (someday)
   ├─ Server/daemon mode: shared font/shm cache, multiple windows, open-in-cwd CLI
   ├─ Sixel / kitty graphics protocol
   ├─ Built-in multiplexer (detach/reattach sessions, no tmux needed)
   └─ Optional GPU backend (EGL/dmabuf) for 4K/8K windows
 ───────────────────────────────────────────────────────────────────────────────
  NOT PLANNED
   native X11, Windows/macOS, GPU as default, tabs-with-tearoff IDE features,
   config scripting language
 ───────────────────────────────────────────────────────────────────────────────
  MEMORY BUDGET
   binary 1.43 MiB        [ok <=1.5]
   tile 1080p ~11.3 MiB   [ok <=12]
   fullscreen 1080p ~11.7 MiB trimmed [ok <=12; blink peak ~20]
```

## Suggested order

1. **A. Trust & tooling** — PTY/signal integration tests and PTY error watcher (done).
2. Pull from **LATER** by daily use: OSC 8 hyperlinks, full grapheme clusters/ZWJ,
   color emoji fallback, shell integration (OSC 133), damage-rect/dirty-row rendering
   (DEC 2026 sync output and true detach are done; per-cell row damage remains).

## Rough sizing snapshot

- Quick wins (`S`, mostly half-days): scrollbar indicator, OSC 7 cwd, compose table,
  OSC 10/11 queries, `.desktop`/man/help/version, signal cleanup, cache caps.
- Medium (`M`, days): fuzzing + golden tests, CLI flags + `--command`/`--cwd`, search/copy
  mode, tab drag/detach, configurable keys, libm removal, damage-rect rendering.
- Large (`L`): IME, font fallback chain, server/daemon mode, kitty exclusives,
  built-in multiplexer, GPU backend.
