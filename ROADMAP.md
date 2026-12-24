# vesper roadmap

Possible / QoL / nice-to-have work. Effort: `S` < 1 day, `M` 1-4 days,
`L` > 1 week. Nothing scheduled; order is a suggestion.

## Shipped in 0.2.x

- **Trust & tooling** — PTY error watcher; headless mock Wayland harness
  (`tests/mock_wayland.rs`: real socket, xdg configure, shm buffer rotation under
  release pressure, PTY-output redraws, close handling).
- **Daily workflow** — editable scrollback copy mode (word/paragraph/linewise/block
  motions, edit-before-copy modal); two-pass streaming reflow with per-chunk buffer
  reuse (no full logical-line or output-row buffers).
- **Scrollback & search** — Unicode-aware search across all panes/tabs.
- **Input polish** — IME inline preedit at cursor; touchpad swipe gestures
  (horizontal switches tabs, vertical scrolls scrollback) and pinch-to-zoom font.
- **Packaging** — Arch `PKGBUILD`, RPM spec, Debian packaging recipe, man page,
  terminfo, desktop file and icon.
- **Footprint** — memory trimming only after idle; reflow buffer reuse.

## Later (months)

- Text: full grapheme cluster storage (ZWJ emoji), color bitmap emoji
- Rendering: cursor-only blink redraw, dirty row cache across frames
- Visual: background blur via ext-background-effect-v1 when compositor offers
- Mouse: horizontal wheel gestures beyond line/axis reporting
- Shell: OSC 133 prompt marks, exits and remote prompt navigation refinements

## Maybe (someday)

- Server/daemon mode: shared font/shm cache, multiple windows, open-in-cwd CLI
- Full kitty graphics protocol (animation/cropping)
- Built-in multiplexer (detach/reattach sessions, no tmux needed)
- Optional GPU backend (EGL/dmabuf) for 4K/8K windows

## Not planned

Native X11, Windows/macOS, GPU as default, tabs-with-tearoff IDE features,
config scripting language.

## Suggested order

1. Later text/rendering items — Unicode segmentation edge cases and cheaper
   incremental rendering.
2. Shell integration and notifications polish.
3. Optional large bets from Maybe only if they stay compatible with the footprint
   budget.

## Rough sizing snapshot

- Quick wins (S): packaging polish, mouse gesture refinements.
- Medium (M): dirty-row cache, kitty graphics extensions.
- Large (L): full grapheme storage, daemon/server mode, kitty exclusives, GPU backend.
