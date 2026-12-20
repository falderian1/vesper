# wisp

Lightweight Wayland-native terminal emulator in Rust. Single window per process,
software-rendered via `wl_shm`, no GPU, no toolkit.

## Build & run

```sh
cargo build --release
./target/release/wisp
```

Run `cargo test` for the unit tests (VT grid, selection, key encoding, renderer).

## Features

- PTY + `$SHELL`, resize with soft-wrap reflow, 256-color + truecolor,
  bold/dim/italic/underline/reverse/strike, wide chars, cursor blink, alternate screen,
  scrollback (1 MB default, wheel to scroll).
- Ligatures via rustybuzz shaping (`->`, `=>`, `!=`, `===`, ...).
- Font variants: regular / bold / italic / bold-italic files, mmap'd and lazily loaded.
- HiDPI: `wp_fractional_scale_v1` + `wp_viewporter` (fractional scales crisp, e.g. 1.5),
  integer `wl_output` scale fallback; `WISP_SCALE=1.5` forces a scale.
- Mouse reporting: DEC modes 1000 / 1002 / 1003 with SGR (1006) and legacy X10 encoding;
  Shift+drag keeps local selection; wheel sends arrow keys in alternate screen.
- Cursor shapes via `wp_cursor_shape_v1` (I-beam over text, hand on tab controls, resize
  cursors on CSD edges); CSD edge drag starts `xdg_toplevel.resize`.
- Primary selection (`zwp_primary_selection_device_manager_v1`) + middle-click paste.
- Transparency: premultiplied ARGB buffer with configurable background alpha.
- Dark and light themes (`Ctrl+Shift+L` toggles live; `WISP_THEME=light` starts light).
- Configurable inner padding around the grid (`WISP_PADDING`, default 8 px).
- Tabs and split panes (binary split tree, per-pane PTY, focus border).
- Server-side decorations via `xdg-decoration` when the compositor provides them;
  falls back to a built-in tab/title strip (CSD) otherwise.
- Mouse selection (drag, double-click word, triple-click line), clipboard copy/paste
  (Ctrl+Shift+C / Ctrl+Shift+V), OSC 52 read/write, primary selection + middle-click
  paste.
- OSC 0/2 window title, bracketed paste, DEC private modes (alt screen, cursor, autowrap,
  origin), DSR/DA replies.

## Keybindings

- `Ctrl+Shift+C` / `Ctrl+Shift+V` — copy selection / paste clipboard.
- `Ctrl+Shift+L` — toggle dark / light theme.
- `Ctrl+Shift+T` — new tab. `Ctrl+Shift+W` — close focused pane (tab closes when empty).
- `Ctrl+Shift+D` / `Ctrl+Shift+E` — split focused pane side-by-side / stacked.
- `Ctrl+Shift+Arrows` — move focus between panes (wraps).
- `Alt+Shift+Arrows` — resize the split around the focused pane.
- `Ctrl+Shift+PageUp/PageDown` — previous / next tab.
- `Ctrl+Shift++` / `Ctrl+Shift+-` / `Ctrl+Shift+0` — font size up / down / reset.
- `Ctrl+Shift+Q` — quit.
- Mouse: drag / double-click word / triple-click line selects; middle click pastes
  primary selection; `Shift`+mouse forces local selection while an app grabs the mouse.
- Tab strip: click to switch, click `x` or middle-click to close, click `+` to open a tab,
  drag empty strip area to move the window (CSD). Drag window edges to resize (CSD).

## Configuration

Optional config file at `$XDG_CONFIG_HOME/wisp/config` (normally
`~/.config/wisp/config`). Set `WISP_CONFIG=/path/to/file` to use another path, or set it
empty to disable file loading. Format is `key = value`, `#` starts a comment, quotes are
optional, `~/` expands in paths. See `config.example` for a documented template.

Keys: `font`, `font_size`, `alpha`, `padding`, `theme`, `scale`, `scrollback_kb`,
`shell`. Unknown keys and bad values print a warning and are ignored.
Precedence: `WISP_*` environment variables > config file > defaults.

## Environment

- `WISP_CONFIG` — config file path (empty disables the config file).
- `WISP_FONT` — path to a TTF; `Regular` in the name is swapped for `Bold`, `Italic`,
  `BoldItalic` to find the other faces.
- `WISP_FONT_SIZE` — ab_glyph pixel height, default `18`.
- `WISP_ALPHA` — background opacity 0.1–1.0, default `0.92`.
- `WISP_PADDING` — inner padding in logical pixels, 0–64, default `8`.
- `WISP_THEME` — `dark` (default) or `light`.
- `WISP_SCALE` — force output scale factor (0.5–4.0) or `auto`; default follows compositor.
- `WISP_SCROLLBACK_KB` — scrollback byte cap in KB, default `1024` (1 MB).
- `WISP_SHELL` — shell override (beats config `shell` and `$SHELL`).
- `SHELL` — shell to spawn when no override is set, default `/bin/sh`.

Default font search: CaskaydiaCove Nerd Font Mono, Adwaita Mono, Liberation Mono
(`/usr/share/fonts/...`). No fontconfig/freetype link dependency.

## Measured footprint

On a 1920x1080 output, release build ~1.28 MiB stripped:

- Tile 1896x1022, interactive bash idle: ~11.9 MiB VmRSS (before the HiDPI/mouse
  additions; the shm buffer alone is 7,400 KiB at that size).
- Fullscreen 1920x1080 buffer: ~12.6 MiB; the shm buffer alone is 8,100 KiB (7.9 MiB).
  Idle trims heap (`malloc_trim`) and drops file-backed font pages from RSS
  (`madvise(MADV_DONTNEED)`), leaving libc/libm/xkbcommon, binary pages and the grid.
- Fractional scale multiplies buffer bytes by scale squared: 1.5x at 1080p uses ~18 MiB
  for the buffer, 2x uses ~32 MiB; this is a `wl_shm` floor, not feature overhead.

Fullscreen 1080p is ~0.6 MiB above the original 12 MiB target. The floor is the
4 bytes/pixel `wl_shm` buffer; going lower needs a smaller window, dropping features,
or GPU buffers (worse in practice).

## Known limitations

- No fractional-scale-aware cursor/selection beyond buffer scaling; scale forced via env
  or compositor preference (no per-output scale tracking, no transform/rotation).
- No IME/compose input, no sixel/kitty graphics, no reflow of alt screen, no emoji/CJK
  fallback chain (glyphs missing from the mono font render as tofu).
- Block cursor only; no drag-and-drop.
- CSD has edge resize (6 px border) but no double-click-to-maximize or snap zones.
- Mouse tracking supports 1000/1002/1003/1006 (no 1015 urxvt, 1005 UTF-8, pixel coords).
- Copy/paste supports `text/plain;charset=utf-8`, `text/plain`, `UTF8_STRING`, `TEXT`.
- Scrollback cap 1 MB adds up to ~1 MiB over idle RSS when full.
