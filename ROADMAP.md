# wisp roadmap

Drawn overview of possible / QoL / nice-to-have work. Effort tags: `S` < 1 day,
`M` 1-4 days, `L` > 1 week. Nothing here is scheduled; order is a suggestion.

```
                    wisp ── lightweight Wayland terminal
 ───────────────────────────────────────────────────────────────────────────────
  SHIPPED (v0.1)
  PTY+VT ─ truecolor ─ ligatures ─ 4 font faces ─ themes ─ padding ─ transparency
  tabs + split panes ─ clipboard + OSC52 + primary ─ middle-click paste
  fractional HiDPI ─ mouse reporting 1000/1002/1003/1006 ─ cursor shapes
  CSD edge resize ─ reflow on resize
  [1.28 MiB binary] [18 tests] [~11.9 MiB tile / ~12.6 MiB 1080p fullscreen RSS]
 ───────────────────────────────────────────────────────────────────────────────
  NEXT ── quality of life                                            (weeks)
  ┌───────────────────────────────┐   ┌───────────────────────────────┐
  │ A. Trust & tooling            │   │ B. Daily workflow             │
  │  fuzz VT parser + reflow  (M) │   │  CLI flags (--help, --config) │
  │  golden-frame render tests(M) │   │  + --command / --cwd      (S) │
  │  SIGTERM/SIGHUP cleanup   (S) │   │  OSC 7 cwd, new tab    (S)    │
  │  watcher for PTY errors   (S) │   │  tab drag reorder /    (M)    │
  └───────────────────────────────┘   │  detach to window             │
                                      └───────────────────────────────┘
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
   ├─ Text: grapheme clusters (combining marks, ZWJ emoji) + font fallback chain
   ├─ Input: IME via text-input-v3; kitty keyboard protocol / CSI-u
   ├─ Links: OSC 8 hyperlinks + Ctrl+click URL detection → xdg-open
   ├─ Shell: OSC 133 prompt marks (jump to prompt, exit status gutter)
   ├─ Alerts: visual bell, urgency hint, OSC 9/777 desktop notifications
   ├─ DnD: wl_data_device drag-and-drop (text/uri-list, paste path quoting)
   ├─ Rendering: damage rects, cursor-only blink redraw, dirty row cache
   ├─ Visual: background blur via ext-background-effect-v1 when compositor offers
   ├─ Multi-output: per-surface scale tracking, transforms, output hotplug
   ├─ Tabs: pane zoom, swap panes, divider drag, per-tab cwd/title
   └─ Mouse: modes 1015/1016/1005, smooth scroll, horizontal axis reporting
 ───────────────────────────────────────────────────────────────────────────────
  MAYBE ── big bets                                                 (someday)
   ├─ Server/daemon mode: shared font/shm cache, multiple windows, open-in-cwd CLI
   ├─ Synchronized output (DEC 2026) to remove redraw flicker
   ├─ Sixel / kitty graphics protocol
   ├─ Built-in multiplexer (detach/reattach sessions, no tmux needed)
   └─ Optional GPU backend (EGL/dmabuf) for 4K/8K windows
 ───────────────────────────────────────────────────────────────────────────────
  NOT PLANNED
   native X11, Windows/macOS, GPU as default, tabs-with-tearoff IDE features,
   config scripting language
 ───────────────────────────────────────────────────────────────────────────────
  MEMORY BUDGET
   binary 1.28 MiB        [ok <=1.5]
   tile 1080p ~11.9 MiB   [ok <=12]
   fullscreen 1080p ~12.6 MiB [over 0.6; shm buffer alone 7.9]
```

## Suggested order

1. **A. Trust & tooling** — fuzz `term.rs` (OSC/DCS floods, resize storms, reflow with
   wide chars), golden-frame tests for `render.rs`. Cheap insurance before touching more
   state.
2. **F. Footprint** — own `sincosf`/`tanf` drops libm RSS (~0.4 MiB) and alone nearly
   closes the 1080p 12 MiB gap; cache hard caps keep memory predictable with long sessions.
3. **B. Daily workflow** — config file is done; add CLI flags, OSC 7 cwd for new tabs,
   tab reorder.
4. **C. Scrollback & search** — search + copy mode removes the biggest remaining gap
   versus foot/alacritty; scrollbar dot is trivial.
5. **D. Input polish** — compose/dead keys, DECSCUSR shapes, OSC 10/11 reply, then
   configurable keybindings.

Then pull from **LATER** by what you hit daily: likely OSC 8 links, clusters/fallback,
shell integration, damage-rect rendering.

## Rough sizing snapshot

- Quick wins (`S`, mostly half-days): scrollbar indicator, OSC 7 cwd, compose table,
  OSC 10/11 queries, `.desktop`/man/help/version, signal cleanup, cache caps.
- Medium (`M`, days): fuzzing + golden tests, CLI flags + `--command`/`--cwd`, search/copy
  mode, tab drag/detach, configurable keys, libm removal, damage-rect rendering.
- Large (`L`): IME, font fallback chain, server/daemon mode, kitty exclusives,
  built-in multiplexer, GPU backend.
