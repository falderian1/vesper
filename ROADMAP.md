# wisp roadmap

Drawn overview of possible / QoL / nice-to-have work. Effort tags: `S` < 1 day,
`M` 1-4 days, `L` > 1 week. Nothing here is scheduled; order is a suggestion.

```
                    wisp ── lightweight Wayland terminal
 ───────────────────────────────────────────────────────────────────────────────
  SHIPPED (v0.1 + updates)
  PTY+VT ─ truecolor ─ ligatures ─ 4 font faces ─ synthetic bold/italic
  outline fallback ─ Nerd Font icons ─ recursive font search ─ config diagnostics
  themes auto/manual + flexoki/vscode/kanso ─ per-color/ANSI palette overrides
  command palette ─ configurable keys ─ reload-config / --check-config
  tabs + panes (auto-split, DnD dock/swap, divider drag, tab reorder/detach)
  per-tab zoom ─ background-tab resize ─ CSD title buttons ─ tab overflow shrink
  smart selection/actions ─ URL hints (36 cap + status) ─ search (Unicode/wrap/all)
  copy mode (logical $) ─ scrollbar gutter ─ selection/scroll eviction anchoring
  OSC 4/7/10/11/12/104/112 ─ close confirm ─ plain clipboard (no ask layer)
  dead keys (XKB + expanded fallback) ─ DECSCUSR ─ clipboard/primary
  fractional HiDPI (viewporter required) ─ per-output scale ─ output hotplug
  mouse reporting (1000/1002/1003/1005/1006/1015/1016, smooth scroll) ─ CSD resize
  reflow ─ row damage/dirty rows ─ opaque region ─ visual bell/urgency
  DEC 2026 sync (per-pane timeout) ─ app keypad ─ kitty keyboard flags 1/2/4/8/16
  XKB Compose ─ IME text-input-v3 (commit/delete routed) ─ combining marks
  man page + terminfo + PKGBUILD + LICENSE ─ PTY/signal tests ─ CJK fallback
  [~1.52 MiB release binary] [76 tests] [no libm.so; lazy keymap/compose; cache caps]
 ───────────────────────────────────────────────────────────────────────────────
  NEXT ── quality of life                                            (weeks)
  ┌───────────────────────────────┐   ┌───────────────────────────────┐
  │ A. Trust & tooling            │   │ B. Daily workflow             │
  │  PTY error watcher        (S) │   │  OSC 8 hyperlinks        (M)  │
  │  mock Wayland harness     (M) │   │  editable scrollback/copy(M)  │
  └───────────────────────────────┘   └───────────────────────────────┘
  ┌───────────────────────────────┐   ┌───────────────────────────────┐
  │ C. Scrollback & search        │   │ D. Input polish               │
  │  search all panes/tabs done   │   │  IME inline preedit      (M)  │
  │  incremental reflow opt   (M) │   │  mouse gestures          (S)  │
  └───────────────────────────────┘   └───────────────────────────────┘
  ┌───────────────────────────────┐   ┌───────────────────────────────┐
  │ E. Packaging                  │   │ F. Footprint                  │
  │  CI workflows (out of scope)  │   │  idle trim only after idle    │
  │  AUR / distro recipes     (S) │   │  reflow buffer reuse     (M)  │
  └───────────────────────────────┘   └───────────────────────────────┘
 ───────────────────────────────────────────────────────────────────────────────
  LATER ── nice to have                                             (months)
   ├─ Text: full grapheme cluster storage (ZWJ emoji), color bitmap emoji
   ├─ Shell: OSC 133 prompt marks (jump to prompt, exit status gutter)
   ├─ Alerts: OSC 9/777 desktop notifications
   ├─ DnD: wl_data_device drag-and-drop (text/uri-list, paste path quoting)
   ├─ Rendering: cursor-only blink redraw, dirty row cache across frames
   ├─ Visual: background blur via ext-background-effect-v1 when compositor offers
   ├─ Multi-output: wl_output transform application for fullscreen surfaces
   └─ Mouse: horizontal wheel gestures beyond line/axis reporting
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
  MEMORY BUDGET (baseline measurement before hardening pass)
   binary 1.43 MiB        [ok <=1.5]
   tile 1080p ~11.3 MiB   [ok <=12]
   fullscreen 1080p ~11.7 MiB trimmed [ok <=12; blink peak ~20]
```

## Suggested order

1. **A. Trust & tooling** — a mock Wayland event loop harness for PTY/output,
   configure, sync, and modal interactions; PTY error watcher.
2. **B/C. Daily workflow** — OSC 8 hyperlinks, incremental reflow buffer reuse for
   large scrollback.
3. **LATER** — full grapheme/ZWJ clusters and color emoji remain the largest gaps;
   shell integration (OSC 133) and alerts are next.

## Rough sizing snapshot

- Quick wins (`S`, mostly half-days): mouse gestures, packaging recipes.
- Medium (`M`, days): OSC 8, editable scrollback, mock Wayland tests, reflow reuse,
  inline IME preedit.
- Large (`L`): full grapheme storage, daemon/server mode, kitty exclusives, GPU backend.
