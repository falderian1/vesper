# wisp roadmap

Possible / QoL / nice-to-have work. Effort: `S` < 1 day, `M` 1-4 days,
`L` > 1 week. Nothing scheduled; order is a suggestion.

## Next (weeks)

- **Trust & tooling** — PTY error watcher (S), mock Wayland harness (M)
- **Daily workflow** — editable scrollback/copy (M), incremental reflow opt (M)
- **Scrollback & search** — search all panes/tabs done
- **Input polish** — IME inline preedit (M), mouse gestures (S)
- **Packaging** — CI workflows (out of scope), AUR/distro recipes (S)
- **Footprint** — idle trim only after idle, reflow buffer reuse (M)

## Later (months)

- Text: full grapheme cluster storage (ZWJ emoji), color bitmap emoji
- Rendering: cursor-only blink redraw, dirty row cache across frames
- Visual: background blur via ext-background-effect-v1 when compositor offers
- Mouse: horizontal wheel gestures beyond line/axis reporting

## Maybe (someday)

- Server/daemon mode: shared font/shm cache, multiple windows, open-in-cwd CLI
- Full kitty graphics protocol (animation/cropping)
- Built-in multiplexer (detach/reattach sessions, no tmux needed)
- Optional GPU backend (EGL/dmabuf) for 4K/8K windows

## Not planned

Native X11, Windows/macOS, GPU as default, tabs-with-tearoff IDE features,
config scripting language.

## Suggested order

1. Trust & tooling — mock Wayland event loop harness, PTY error watcher.
2. Daily workflow — incremental reflow buffer reuse, editable scrollback/copy.
3. Later — Unicode segmentation edge cases, inline IME improvements.

## Rough sizing snapshot

- Quick wins (S): mouse gestures, packaging recipes.
- Medium (M): editable scrollback, mock Wayland tests, reflow reuse, kitty graphics.
- Large (L): full grapheme storage, daemon/server mode, kitty exclusives, GPU backend.
