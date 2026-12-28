//! Software renderer: terminal grid -> premultiplied ARGB8888 pixels.

use crate::config::{Config, Scheme};
use crate::font::{self, FontSet};
use crate::term::{A_BLINK, A_BOLD, A_DIM, A_HIDDEN, A_ITALIC, A_REVERSE, A_STRIKE, A_UNDERLINE, C_DEFAULT, C_INDEXED, C_KIND_MASK, C_RGB, Terminal, UL_FLAG_MASK, UL_OVERLINE, UL_STYLE_MASK, UL_STYLE_SHIFT};
use std::collections::HashMap;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x as f64 && py >= self.y as f64 && px < (self.x + self.w) as f64 && py < (self.y + self.h) as f64
    }
    pub fn intersect(&self, o: &Rect) -> Rect {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = (self.x + self.w).min(o.x + o.w);
        let y1 = (self.y + self.h).min(o.y + o.h);
        Rect { x: x0, y: y0, w: (x1 - x0).max(0), h: (y1 - y0).max(0) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub start: (usize, usize),
    pub end: (usize, usize),
    pub block: bool,
}

impl Selection {
    pub fn ordered(a: (usize, usize), b: (usize, usize)) -> Selection {
        if a <= b {
            Selection { start: a, end: b, block: false }
        } else {
            Selection { start: b, end: a, block: false }
        }
    }
    pub fn block(a: (usize, usize), b: (usize, usize)) -> Selection {
        if a.0 <= b.0 {
            Selection { start: a, end: b, block: true }
        } else {
            Selection { start: b, end: a, block: true }
        }
    }
    pub fn contains(&self, line: usize, col: usize) -> bool {
        if self.block {
            if line < self.start.0 || line > self.end.0 {
                return false;
            }
            let c0 = self.start.1.min(self.end.1);
            let c1 = self.start.1.max(self.end.1);
            col >= c0 && col <= c1
        } else {
            let p = (line, col);
            p >= self.start && p <= self.end
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct View {
    pub cursor_on: bool,
    pub scroll_offset: usize,
    pub selection: Option<Selection>,
    pub cursor_style: u8,
    pub dim: bool,
    pub blink_on: bool,
}

#[derive(Clone, Copy, Default)]
pub struct Overrides {
    pub fg: Option<u32>,
    pub bg: Option<u32>,
    pub cursor: Option<u32>,
    pub selection: Option<u32>,
    pub ansi: [Option<u32>; 16],
}

pub struct Theme {
    pub dark: bool,
    pub fg: u32,
    pub bg: u32,
    pub cursor: u32,
    pub selection: u32,
    pub alpha: u8,
    pub palette: [u32; 256],
    pub ui_bg: u32,
    pub ui_fg: u32,
    pub ui_active_bg: u32,
    pub ui_active_fg: u32,
    pub border: u32,
    pub split: u32,
    pub surface: u32,
    pub surface2: u32,
    pub hairline: u32,
    pub text_dim: u32,
    pub accent: u32,
}

impl Theme {
    #[cfg(test)]
    pub fn new(alpha: u8, dark: bool) -> Theme {
        Theme::new_with_scheme(alpha, dark, Scheme::Default)
    }

    pub fn new_with_scheme(alpha: u8, dark: bool, scheme: Scheme) -> Theme {
        let base16: [u32; 16] = match (scheme, dark) {
            (Scheme::Default, true) => [
                0x1e2127, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xabb2bf,
                0x5c6370, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xffffff,
            ],
            (Scheme::Default, false) => [
                0x383a42, 0xe45649, 0x50a14f, 0xc18401, 0x4078f2, 0xa626a4, 0x0184bc, 0x62656f,
                0xa0a1a7, 0xca4a42, 0x3f8f3e, 0xa87300, 0x2f6ae0, 0x8f1f8d, 0x08709f, 0x1e2127,
            ],
            (Scheme::Flexoki, true) => [
                0x100f0f, 0xd14d41, 0x879a39, 0xd0a215, 0x4385be, 0x8b7ec8, 0x3aa99f, 0xcecdc3,
                0x6f6e69, 0xe8705f, 0xa0af54, 0xe8b84a, 0x5c9ce6, 0xa78bfa, 0x4fc1b7, 0xfffcf0,
            ],
            (Scheme::Flexoki, false) => [
                0x100f0f, 0xaf3029, 0x66800b, 0xad8301, 0x205ea6, 0xa02f6f, 0x24837b, 0x6f6e69,
                0xb7b5ac, 0xd14d41, 0x879a39, 0xd0a215, 0x4385be, 0xce5d97, 0x3aa99f, 0x100f0f,
            ],
            (Scheme::Vscode, true) => [
                0x000000, 0xcd3131, 0x0dbc79, 0xe5e510, 0x2472c8, 0xbc3fbc, 0x11a8cd, 0xe5e5e5,
                0x666666, 0xf14c4c, 0x23d18b, 0xf5f543, 0x3b8eea, 0xd670d6, 0x29b8db, 0xffffff,
            ],
            (Scheme::Vscode, false) => [
                0x000000, 0xcd3131, 0x00bc00, 0x949800, 0x0451a5, 0xbc05bc, 0x0598bc, 0x555555,
                0x666666, 0xcd3131, 0x14ce14, 0xb5ba00, 0x0451a5, 0xbc05bc, 0x0598bc, 0xa5a5a5,
            ],
            (Scheme::Kanso, true) => [
                0x16161d, 0xc34043, 0x76946a, 0xc0a36e, 0x7e9cd8, 0x957fb8, 0x6a9589, 0xc8c093,
                0x727169, 0xe82424, 0x98bb6c, 0xe6c384, 0x7fb4ca, 0x938aa9, 0x7aa89f, 0xdcd7ba,
            ],
            (Scheme::Kanso, false) => [
                0x1f1f28, 0xc84053, 0x6f894e, 0x77713f, 0x4d699b, 0xb35b79, 0x597b75, 0x545464,
                0x8a8980, 0xd7474b, 0x6e915f, 0x836f4a, 0x6693bf, 0x624c83, 0x5e857a, 0x43436c,
            ],
            (Scheme::Gruvbox, true) => [
                0x282828, 0xcc241d, 0x98971a, 0xd79921, 0x458588, 0xb16286, 0x689d6a, 0xa89984,
                0x928374, 0xfb4934, 0xb8bb26, 0xfabd2f, 0x83a598, 0xd3869b, 0x8ec07c, 0xebdbb2,
            ],
            (Scheme::Gruvbox, false) => [
                0xfbf1c7, 0xcc241d, 0x98971a, 0xd79921, 0x458588, 0xb16286, 0x689d6a, 0x7c6f64,
                0x928374, 0x9d0006, 0x79740e, 0xb57614, 0x076678, 0x8f3f71, 0x427b58, 0x3c3836,
            ],
            (Scheme::Solarized, true) | (Scheme::Solarized, false) => [
                0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xeee8d5,
                0x002b36, 0xcb4b16, 0x586e75, 0x657b83, 0x839496, 0x6c71c4, 0x93a1a1, 0xfdf6e3,
            ],
            (Scheme::Dracula, true) => [
                0x21222c, 0xff5555, 0x50fa7b, 0xf1fa8c, 0xbd93f9, 0xff79c6, 0x8be9fd, 0xf8f8f2,
                0x6272a4, 0xff6e6e, 0x69ff94, 0xffffa5, 0xd6acff, 0xff92d0, 0xa4ffff, 0xffffff,
            ],
            (Scheme::Dracula, false) => [
                0x1f1f1f, 0xcb3a2a, 0x14710a, 0x846e15, 0x036a96, 0xa3144d, 0x036a96, 0xfffbeb,
                0x6c664b, 0xcb3a2a, 0x14710a, 0x846e15, 0x036a96, 0xa3144d, 0x036a96, 0x1f1f1f,
            ],
            (Scheme::Nord, true) => [
                0x3b4252, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x88c0d0, 0xe5e9f0,
                0x4c566a, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x8fbcbb, 0xeceff4,
            ],
            (Scheme::Nord, false) => [
                0x2e3440, 0xbf616a, 0x4c7a4f, 0x9a7a1c, 0x5e81ac, 0xa3547f, 0x2e7a85, 0x4c566a,
                0x6b7485, 0xbf616a, 0x4c7a4f, 0x9a7a1c, 0x5e81ac, 0xa3547f, 0x2e7a85, 0x2e3440,
            ],
            (Scheme::CatppuccinMocha, true) => [
                0x45475a, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xbac2de,
                0x585b70, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xa6adc8,
            ],
            (Scheme::CatppuccinMocha, false) => [
                0x5c5f77, 0xd20f39, 0x40a02b, 0xdf8e1d, 0x1e66f5, 0xea76cb, 0x179299, 0xacb0be,
                0x6c6f85, 0xd20f39, 0x40a02b, 0xdf8e1d, 0x1e66f5, 0xea76cb, 0x179299, 0x4c4f69,
            ],
            (Scheme::TokyoNight, true) => [
                0x15161e, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xa9b1d6,
                0x414868, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xc0caf5,
            ],
            (Scheme::TokyoNight, false) => [
                0x1a1b26, 0xf52a65, 0x587539, 0x8c6c3e, 0x2e7de9, 0x9854f1, 0x007197, 0xa8aecb,
                0x4c505e, 0xf52a65, 0x587539, 0x8c6c3e, 0x2e7de9, 0x9854f1, 0x007197, 0x3760bf,
            ],
        };
        let mut palette = [0u32; 256];
        palette[..16].copy_from_slice(&base16);
        let levels = [0u8, 95, 135, 175, 215, 255];
        for (i, slot) in palette.iter_mut().enumerate().take(232).skip(16) {
            let n = i - 16;
            let r = levels[n / 36] as u32;
            let g = levels[(n / 6) % 6] as u32;
            let b = levels[n % 6] as u32;
            *slot = (r << 16) | (g << 8) | b;
        }
        for (i, slot) in palette.iter_mut().enumerate().skip(232) {
            let v = (8 + (i - 232) * 10) as u32;
            *slot = (v << 16) | (v << 8) | v;
        }
        let (fg, bg, cursor, selection, ui_bg, ui_fg, ui_active_bg, ui_active_fg, border, split) = match (scheme, dark) {
            (Scheme::Flexoki, true) => (0xcecdc3, 0x100f0f, 0x3aa99f, 0x403e3b, 0x1c1b1a, 0x878580, 0x282726, 0xfffcf0, 0x4385be, 0x282726),
            (Scheme::Flexoki, false) => (0x100f0f, 0xfffcf0, 0x205ea6, 0xe6e4d9, 0xf2f0e5, 0x6f6e69, 0xe6e4d9, 0x100f0f, 0x205ea6, 0xdad8ce),
            (Scheme::Vscode, true) => (0xd4d4d4, 0x1e1e1e, 0xaeafad, 0x264f78, 0x181818, 0x9da0a4, 0x2d2d2d, 0xffffff, 0x007acc, 0x333333),
            (Scheme::Vscode, false) => (0x000000, 0xffffff, 0x000000, 0xadd6ff, 0xf3f3f3, 0x6f6f6f, 0xe8e8e8, 0x000000, 0x007acc, 0xd4d4d4),
            (Scheme::Kanso, true) => (0xdcd7ba, 0x1f1f28, 0xc8c093, 0x2d4f67, 0x16161d, 0x727169, 0x2a2a37, 0xdcd7ba, 0x7e9cd8, 0x363646),
            (Scheme::Kanso, false) => (0x545464, 0xf2ecbc, 0x545464, 0xc9d5e0, 0xe5deae, 0x77713f, 0xdcd5ac, 0x1f1f28, 0x4d699b, 0xd5cea3),
            (Scheme::Gruvbox, true) => (0xebdbb2, 0x282828, 0xfe8019, 0x504945, 0x1d2021, 0xa89984, 0x3c3836, 0xfbf1c7, 0x83a598, 0x3c3836),
            (Scheme::Gruvbox, false) => (0x3c3836, 0xfbf1c7, 0xaf3a03, 0xd5c4a1, 0xf2e5bc, 0x7c6f64, 0xebdbb2, 0x282828, 0x076678, 0xd5c4a1),
            (Scheme::Solarized, true) => (0x839496, 0x002b36, 0x93a1a1, 0x073642, 0x001f27, 0x586e75, 0x073642, 0xfdf6e3, 0x268bd2, 0x073642),
            (Scheme::Solarized, false) => (0x657b83, 0xfdf6e3, 0x586e75, 0xeee8d5, 0xf5efdc, 0x93a1a1, 0xeee8d5, 0x002b36, 0x268bd2, 0xeee8d5),
            (Scheme::Dracula, true) => (0xf8f8f2, 0x282a36, 0xff79c6, 0x44475a, 0x21222c, 0x6272a4, 0x343746, 0xffffff, 0xbd93f9, 0x44475a),
            (Scheme::Dracula, false) => (0x1f1f1f, 0xfffbeb, 0x644ac9, 0xcfcfde, 0xf1eddc, 0x6c664b, 0xe6dfc9, 0x1f1f1f, 0x036a96, 0xd9d2bd),
            (Scheme::Nord, true) => (0xd8dee9, 0x2e3440, 0x88c0d0, 0x434c5e, 0x242933, 0x8fbcbb, 0x3b4252, 0xeceff4, 0x81a1c1, 0x3b4252),
            (Scheme::Nord, false) => (0x2e3440, 0xeceff4, 0x5e81ac, 0xd8dee9, 0xe5e9f0, 0x4c566a, 0xdce1e8, 0x2e3440, 0x5e81ac, 0xc8d0dc),
            (Scheme::CatppuccinMocha, true) => (0xcdd6f4, 0x1e1e2e, 0xf5e0dc, 0x45475a, 0x181825, 0x9399b2, 0x313244, 0xcdd6f4, 0xcba6f7, 0x313244),
            (Scheme::CatppuccinMocha, false) => (0x4c4f69, 0xeff1f5, 0xdc8a78, 0xbcc0cc, 0xe6e9ef, 0x6c6f85, 0xccd0da, 0x4c4f69, 0x8839ef, 0xccd0da),
            (Scheme::TokyoNight, true) => (0xc0caf5, 0x1a1b26, 0x7aa2f7, 0x33467c, 0x15161e, 0x565f89, 0x292e42, 0xc0caf5, 0x7aa2f7, 0x292e42),
            (Scheme::TokyoNight, false) => (0x3760bf, 0xe1e2e7, 0x2e7de9, 0xb7c5e7, 0xd0d5e3, 0x6172b0, 0xc4c8da, 0x3760bf, 0x9854f1, 0xc4c8da),
            (_, true) => (0xd7dae0, 0x1b1e24, 0x61afef, 0x3e4b5e, 0x15171c, 0x8b93a1, 0x252a33, 0xe6e9ef, 0x61afef, 0x2c313c),
            (_, false) => (0x383a42, 0xfafafa, 0x4078f2, 0xc9d9fb, 0xe9eaef, 0x6b6f7b, 0xffffff, 0x1e2127, 0x4078f2, 0xd4d6dc),
        };
        Theme {
            dark,
            fg,
            bg,
            cursor,
            selection,
            alpha,
            palette,
            ui_bg,
            ui_fg,
            ui_active_bg,
            ui_active_fg,
            border,
            split,
            surface: ui_bg,
            surface2: ui_active_bg,
            hairline: split,
            text_dim: ui_fg,
            accent: border,
        }
    }

    #[inline]
    pub fn resolve(&self, packed: u32, default_rgb: u32) -> u32 {
        match packed & C_KIND_MASK {
            C_INDEXED => self.palette[(packed & 0xff) as usize],
            C_RGB => packed & 0x00ff_ffff,
            C_DEFAULT => default_rgb,
            _ => default_rgb,
        }
    }
}

#[inline]
pub fn premult(rgb: u32, a: u8) -> u32 {
    let r = (rgb >> 16) & 0xff;
    let g = (rgb >> 8) & 0xff;
    let b = rgb & 0xff;
    let a32 = a as u32;
    let pr = (r * a32 + 127) / 255;
    let pg = (g * a32 + 127) / 255;
    let pb = (b * a32 + 127) / 255;
    (a32 << 24) | (pr << 16) | (pg << 8) | pb
}

#[inline]
fn blend_px(dst: u32, rgb: u32, cov: u32) -> u32 {
    if cov == 0 {
        return dst;
    }
    if cov >= 255 {
        let a = (dst >> 24) & 0xff;
        return (a << 24) | (premult(rgb, a as u8) & 0x00ff_ffff);
    }
    let inv = 255 - cov;
    let r = (((rgb >> 16) & 0xff) * cov + ((dst >> 16) & 0xff) * inv + 127) / 255;
    let g = (((rgb >> 8) & 0xff) * cov + ((dst >> 8) & 0xff) * inv + 127) / 255;
    let b = ((rgb & 0xff) * cov + (dst & 0xff) * inv + 127) / 255;
    let a = (255 * cov + ((dst >> 24) & 0xff) * inv + 127) / 255;
    (a << 24) | (r << 16) | (g << 8) | b
}

/// Fill rect with a solid premultiplied color (replaces pixels). Clipped to clip.
pub fn fill_rect(buf: &mut [u32], bw: usize, bh: usize, clip: Rect, r: Rect, rgb: u32, alpha: u8) {
    let c = clip.intersect(&r).intersect(&Rect::new(0, 0, bw as i32, bh as i32));
    if c.w <= 0 || c.h <= 0 {
        return;
    }
    let px = premult(rgb, alpha);
    for y in c.y..c.y + c.h {
        let start = y as usize * bw + c.x as usize;
        let end = start + c.w as usize;
        buf[start..end].fill(px);
    }
}

/// Fill rect with fully opaque rgb.
pub fn fill_rect_opaque(buf: &mut [u32], bw: usize, bh: usize, clip: Rect, r: Rect, rgb: u32) {
    fill_rect(buf, bw, bh, clip, r, rgb, 255);
}

/// Alpha-composite a translucent overlay over existing pixels (keeps underlying
/// content and container alpha instead of replacing pixels).
pub fn blend_rect(buf: &mut [u32], bw: usize, bh: usize, clip: Rect, r: Rect, rgb: u32, alpha: u8) {
    let c = clip.intersect(&r).intersect(&Rect::new(0, 0, bw as i32, bh as i32));
    if c.w <= 0 || c.h <= 0 {
        return;
    }
    let cov = alpha as u32;
    for y in c.y..c.y + c.h {
        let row = y as usize * bw;
        for x in c.x..c.x + c.w {
            let i = row + x as usize;
            buf[i] = blend_px(buf[i], rgb, cov);
        }
    }
}

pub fn draw_border(buf: &mut [u32], bw: usize, bh: usize, clip: Rect, r: Rect, rgb: u32, thickness: i32) {
    let t = thickness.max(1);
    fill_rect_opaque(buf, bw, bh, clip, Rect::new(r.x, r.y, r.w, t), rgb);
    fill_rect_opaque(buf, bw, bh, clip, Rect::new(r.x, r.y + r.h - t, r.w, t), rgb);
    fill_rect_opaque(buf, bw, bh, clip, Rect::new(r.x, r.y, t, r.h), rgb);
    fill_rect_opaque(buf, bw, bh, clip, Rect::new(r.x + r.w - t, r.y, t, r.h), rgb);
}

#[derive(Clone)]
struct ShapedGlyph {
    gid: u16,
    cell: u16,   // cell offset from run start (keeps mono grid exact)
    x_off: f32,  // px offset within the cluster/cell
    y: f32,      // px offset above baseline (hb y-up)
}

struct Shaped {
    glyphs: Vec<ShapedGlyph>,
}

type ShapeKey = (u8, u8, String);

pub struct Renderer {
    pub fonts: FontSet,
    pub theme: Theme,
    pub scheme: Scheme,
    pub overrides: Overrides,
    pub ligatures: bool,
    shapes: HashMap<ShapeKey, Rc<Shaped>>,
    image_cache: HashMap<(usize, usize), Rc<DecodedImage>>,
    image_cache_bytes: usize,
}

const IMAGE_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
const IMAGE_CACHE_MAX_ENTRIES: usize = 32;

struct DecodedImage {
    w: usize,
    h: usize,
    rgba: Vec<u8>,
}

fn decode_png_rgba(data: &[u8]) -> Option<DecodedImage> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let w = info.width as usize;
    let h = info.height as usize;
    if w == 0 || h == 0 || w > 4096 || h > 4096 || w * h > 16_000_000 {
        return None;
    }
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut v = Vec::with_capacity(w * h * 4);
            for c in bytes.chunks_exact(3) {
                v.extend_from_slice(&[c[0], c[1], c[2], 255]);
            }
            v
        }
        png::ColorType::GrayscaleAlpha => {
            let mut v = Vec::with_capacity(w * h * 4);
            for c in bytes.chunks_exact(2) {
                v.extend_from_slice(&[c[0], c[0], c[0], c[1]]);
            }
            v
        }
        png::ColorType::Grayscale => {
            let mut v = Vec::with_capacity(w * h * 4);
            for &c in bytes {
                v.extend_from_slice(&[c, c, c, 255]);
            }
            v
        }
        _ => return None,
    };
    if rgba.len() != w * h * 4 {
        return None;
    }
    Some(DecodedImage { w, h, rgba })
}

#[cfg(test)]
impl Renderer {
    pub fn with_test_font(cell_w: usize, cell_h: usize, baseline: i32, alpha: u8, dark: bool) -> Renderer {
        Renderer {
            fonts: font::FontSet::test_fixture(cell_w, cell_h, baseline),
            theme: Theme::new(alpha, dark),
            scheme: Scheme::Default,
            overrides: Overrides::default(),
            ligatures: true,
            shapes: HashMap::new(),
            image_cache: HashMap::new(),
            image_cache_bytes: 0,
        }
    }
}

impl Renderer {
    #[cfg(test)]
    pub fn new(px: f32, alpha: u8, dark: bool, font: Option<&str>) -> Option<Renderer> {
        let fonts = FontSet::new(px, 1.0, font)?;
        Some(Renderer { fonts, theme: Theme::new(alpha, dark), scheme: Scheme::Default, overrides: Overrides::default(), ligatures: true, shapes: HashMap::new(), image_cache: HashMap::new(), image_cache_bytes: 0 })
    }

    pub fn new_with_config(cfg: &Config, dark: bool) -> Option<Renderer> {
        let fonts = FontSet::new_styled(
            cfg.font_px,
            1.0,
            cfg.font.as_deref(),
            cfg.font_bold.as_deref(),
            cfg.font_italic.as_deref(),
            cfg.font_bold_italic.as_deref(),
        )?;
        let mut fonts = fonts;
        let lh = cfg.line_height.clamp(0.8, 2.0);
        if (fonts.line_height - lh).abs() > f32::EPSILON {
            fonts.line_height = lh;
            fonts.set_size(fonts.px, fonts.dpi);
        }
        let fonts = fonts;
        let mut r = Renderer {
            fonts,
            theme: Theme::new_with_scheme(cfg.alpha, dark, cfg.scheme),
            scheme: cfg.scheme,
            overrides: Overrides {
                fg: cfg.color_fg,
                bg: cfg.color_bg,
                cursor: cfg.color_cursor,
                selection: cfg.color_selection,
                ansi: cfg.color_ansi,
            },
            ligatures: cfg.ligatures,
            shapes: HashMap::new(),
            image_cache: HashMap::new(),
            image_cache_bytes: 0,
        };
        r.apply_overrides();
        Some(r)
    }

    fn apply_overrides(&mut self) {
        if let Some(v) = self.overrides.fg {
            self.theme.fg = v;
        }
        if let Some(v) = self.overrides.bg {
            self.theme.bg = v;
        }
        if let Some(v) = self.overrides.cursor {
            self.theme.cursor = v;
        }
        if let Some(v) = self.overrides.selection {
            self.theme.selection = v;
        }
        for (i, v) in self.overrides.ansi.iter().enumerate() {
            if let Some(rgb) = v {
                self.theme.palette[i] = *rgb;
            }
        }
    }

    pub fn toggle_theme(&mut self) {
        let dark = !self.theme.dark;
        self.set_dark(dark);
    }

    pub fn set_dark(&mut self, dark: bool) {
        if self.theme.dark != dark {
            self.theme.dark = dark;
            self.refresh_theme();
        }
    }

    pub fn set_scheme(&mut self, scheme: Scheme) {
        self.scheme = scheme;
        self.refresh_theme();
    }

    pub fn refresh_theme(&mut self) {
        let (alpha, dark) = (self.theme.alpha, self.theme.dark);
        self.theme = Theme::new_with_scheme(alpha, dark, self.scheme);
        self.apply_overrides();
    }

    pub fn cell_w(&self) -> usize {
        self.fonts.cell_w
    }

    pub fn cell_h(&self) -> usize {
        self.fonts.cell_h
    }

    pub fn set_px(&mut self, px: f32, dpi: f32) {
        self.fonts.set_size(px, dpi);
        self.shapes.clear();
    }

    pub fn drop_font_pages(&self) {
        self.fonts.drop_pages();
    }

    /// Drop shaping/glyph caches (long unfocused idle only; they
    /// rebuild lazily on the next frame).
    pub fn trim_caches(&mut self) {
        self.shapes.clear();
        self.image_cache.clear();
        self.image_cache_bytes = 0;
        self.fonts.clear_glyph_cache();
    }

    fn style_of(attrs: u32) -> u8 {
        let bold = attrs & A_BOLD != 0;
        let italic = attrs & A_ITALIC != 0;
        match (bold, italic) {
            (false, false) => font::STYLE_REGULAR,
            (true, false) => font::STYLE_BOLD,
            (false, true) => font::STYLE_ITALIC,
            (true, true) => font::STYLE_BOLD_ITALIC,
        }
    }

    fn shape(&mut self, style: u8, text: &str) -> Rc<Shaped> {
        self.shape_fk(style, style, text)
    }

    fn shape_fk(&mut self, style: u8, fk: u8, text: &str) -> Rc<Shaped> {
        let key = (style, fk, text.to_string());
        if let Some(s) = self.shapes.get(&key) {
            return s.clone();
        }
        let mut glyphs = Vec::new();
        if let Some((bytes, scale)) = self.fonts.shape_data_for(fk) {
            if let Some(face) = rustybuzz::Face::from_slice(bytes, 0) {
                let mut buffer = rustybuzz::UnicodeBuffer::new();
                buffer.push_str(text);
                buffer.guess_segment_properties();
                let output = rustybuzz::shape(&face, &[], buffer);
                let infos = output.glyph_infos();
                let positions = output.glyph_positions();
                let mut last_cluster = u32::MAX;
                let mut cluster_pen = 0.0f32;
                for (info, pos) in infos.iter().zip(positions.iter()) {
                    if info.cluster != last_cluster {
                        last_cluster = info.cluster;
                        cluster_pen = 0.0;
                    }
                    let cluster = (info.cluster as usize).min(text.len());
                    let cell = text
                        .char_indices()
                        .take_while(|(i, _)| *i < cluster)
                        .count() as u16;
                    let x_off = cluster_pen + pos.x_offset as f32 * scale;
                    cluster_pen += pos.x_advance as f32 * scale;
                    let gy = pos.y_offset as f32 * scale;
                    glyphs.push(ShapedGlyph {
                        gid: info.glyph_id as u16,
                        cell,
                        x_off,
                        y: gy,
                    });
                }
            }
        }
        let shaped = Rc::new(Shaped { glyphs });
        if self.shapes.len() >= 256 {
            self.shapes.clear();
        }
        self.shapes.insert(key, shaped.clone());
        shaped
    }

#[inline]
fn resolve_term(theme: &Theme, term: &Terminal, packed: u32, default_rgb: u32) -> u32 {
    if packed & C_KIND_MASK == C_DEFAULT {
        return default_rgb;
    }
    let mut rgb = theme.resolve(packed, default_rgb);
    if packed & C_KIND_MASK == C_INDEXED {
        let idx = (packed & 0xff) as usize;
        if let Some(over) = term.palette_override[idx] {
            rgb = over;
        }
    }
    if term.reverse_video {
        rgb ^= 0x00ff_ffff;
    }
    rgb
}

    #[allow(clippy::too_many_arguments)]
    fn draw_cell_cluster(&mut self, buf: &mut [u32], bw: usize, bh: usize, clip: Rect, cell_x: i32, row_y: i32, baseline_y: i32, text: &str, style: u8, rgb: u32, wide: bool, dpi: f32) {
        let cw = self.fonts.cell_w as i32;
        let chh = self.fonts.cell_h as i32;
        let mut chars = text.chars();
        let first = chars.next().unwrap_or(' ');
        if chars.next().is_none() {
            if first.is_whitespace() {
                return;
            }
            let (fk, gid) = self.fonts.resolve(style, first);
            let synth = if fk < 4 { self.fonts.synthetic(style) } else { (false, false) };
            let g = self.fonts.glyph(fk, gid);
            if let Some(color) = g.color.as_ref() {
                let box_w = cw * if wide { 2 } else { 1 };
                blend_color_glyph(buf, bw, bh, clip, cell_x + (box_w - g.w as i32) / 2, row_y + (chh - g.h as i32) / 2, g.w, g.h, color);
                return;
            }
            let cell_clip = if fk >= 4 { clip.intersect(&Rect::new(cell_x, row_y, cw * if wide { 2 } else { 1 }, chh)) } else { clip };
            blend_glyph_ex(buf, bw, bh, cell_clip, cell_x + g.left, baseline_y + g.top, g, rgb, synth, dpi);
            return;
        }
        // Multi-codepoint grapheme cluster (combining/ZWJ): shape as one run,
        // using a fallback face when the cluster needs one.
        let mut fk = self.fonts.resolve(style, first).0;
        for c in chars {
            let (k, _) = self.fonts.resolve(style, c);
            if k >= 4 {
                fk = k;
                break;
            }
        }
        let shaped = self.shape_fk(style, fk, text);
        let synth = if fk < 4 { self.fonts.synthetic(style) } else { (false, false) };
        for sg in &shaped.glyphs {
            let g = self.fonts.glyph(fk, sg.gid);
            if g.w == 0 || g.h == 0 {
                continue;
            }
            if let Some(color) = g.color.as_ref() {
                let box_w = cw * if wide { 2 } else { 1 };
                blend_color_glyph(buf, bw, bh, clip, cell_x + (box_w - g.w as i32) / 2, row_y + (chh - g.h as i32) / 2, g.w, g.h, color);
                continue;
            }
            let pen_x = cell_x + sg.cell as i32 * cw + sg.x_off.round() as i32;
            let pen_y = (baseline_y as f32 - sg.y).round() as i32;
            let cell_clip = clip.intersect(&Rect::new(cell_x, row_y, cw * if wide { 2 } else { 1 }, chh));
            blend_glyph_ex(buf, bw, bh, cell_clip, pen_x + g.left, pen_y + g.top, g, rgb, synth, dpi);
        }
    }

/// Render one pane's terminal into the buffer. `pane` is the pixel rect of the pane.
    #[allow(clippy::too_many_arguments, clippy::needless_range_loop)]
    fn underline_style_color(theme: &Theme, term: &Terminal, cell: &crate::term::Cell, fg_rgb: u32) -> (u8, u32) {
        let style = ((cell.ul_color >> UL_STYLE_SHIFT) & 0xF).max(1) as u8;
        let raw = cell.ul_color & !(UL_STYLE_MASK | UL_FLAG_MASK);
        let color = if (raw & C_KIND_MASK) != C_DEFAULT {
            Self::resolve_term(theme, term, raw, fg_rgb)
        } else {
            fg_rgb
        };
        (style, color)
    }

    pub fn render_pane(
        &mut self,
        buf: &mut [u32],
        bw: usize,
        bh: usize,
        pane: Rect,
        term: &Terminal,
        view: &View,
        only_rows: Option<&[usize]>,
    ) {
        let (cw, chh) = (self.fonts.cell_w as i32, self.fonts.cell_h as i32);
        if pane.w <= 0 || pane.h <= 0 || cw <= 0 || chh <= 0 {
            return;
        }
        let cols = ((pane.w / cw) as usize).min(term.cols());
        let rows = ((pane.h / chh) as usize).min(term.rows());
        if cols == 0 || rows == 0 {
            return;
        }
        let clip = pane.intersect(&Rect::new(0, 0, bw as i32, bh as i32));
        let inv = |c: u32| if term.reverse_video { c ^ 0x00ff_ffff } else { c };
        let fg_default = inv(if term.fg_explicit { term.query_fg } else { self.theme.fg });
        let bg_default = inv(if term.bg_explicit { term.query_bg } else { self.theme.bg });
        let cursor_color = inv(term.cursor_override.unwrap_or(self.theme.cursor));
        let selection_color = inv(self.theme.selection);
        let dpi = self.fonts.dpi.max(1.0);
        let thick = dpi.round().max(1.0) as i32;
        // Pane base background with configured alpha. Skipped in partial
        // (blink-only) mode: the caller pre-filled buf from the last frame,
        // and only the listed rows are repainted.
        if only_rows.is_none() {
            fill_rect(buf, bw, bh, clip, pane, bg_default, self.theme.alpha);
        }

        let sb = term.scrollback.len();
        let cursor = term.cursor();
        let cursor_visible = view.cursor_on && view.scroll_offset == 0 && term.cursor_visible;
        let cursor_shape = view.cursor_style;
        let block_cursor = cursor_visible && cursor_shape == 0;
        let base_bg_alpha = self.theme.alpha;

        for y in 0..rows {
            // Partial mode: only_rows is a sorted list of visible row indices.
            if let Some(only) = only_rows {
                if only.binary_search(&y).is_err() {
                    continue;
                }
            }
            let line_idx_signed = sb as isize - view.scroll_offset as isize + y as isize;
            if line_idx_signed < 0 {
                continue;
            }
            let line_idx = line_idx_signed as usize;
            let Some(line) = term.line_cells(line_idx) else { continue };
            let row_y = pane.y + y as i32 * chh;
            let baseline_y = row_y + self.fonts.baseline;

            // Partial repaints reuse the previous frame. Clear the row
            // to the pane base first: base cells skip their bg fill
            // below, so without this glyph alpha-blending compounds
            // over the previous frame's glyphs every blink toggle.
            if only_rows.is_some() {
                fill_rect(
                    buf,
                    bw,
                    bh,
                    clip,
                    Rect::new(pane.x, row_y, cw * cols as i32, chh),
                    bg_default,
                    base_bg_alpha,
                );
            }

            // --- Backgrounds ---
            for x in 0..cols.min(line.len()) {
                let cell = line[x];
                let is_cursor = block_cursor && cursor.1 == y && cursor.0 == x;
                let selected = view.selection.map(|s| s.contains(line_idx, x)).unwrap_or(false);
                let reverse = cell.attrs() & A_REVERSE != 0;
                let (bg_rgb, bg_a) = if is_cursor {
                    (cursor_color, 255u8)
                } else if selected {
                    (selection_color, 255)
                } else if reverse {
                    (Self::resolve_term(&self.theme, term, cell.fg, fg_default), 255)
                } else if (cell.bg & C_KIND_MASK) != C_DEFAULT {
                    (Self::resolve_term(&self.theme, term, cell.bg, bg_default), 255)
                } else {
                    (bg_default, base_bg_alpha)
                };
                let span = if cell.is_wide() { 2 } else { 1 };
                let cell_rect = if cell.is_widecont() {
                    Rect::new(pane.x + x as i32 * cw, row_y, cw, chh)
                } else {
                    Rect::new(pane.x + x as i32 * cw, row_y, cw * span, chh)
                };
                let is_base = !is_cursor && !selected && !reverse && (cell.bg & C_KIND_MASK) == C_DEFAULT;
                if !is_base {
                    fill_rect(buf, bw, bh, clip, cell_rect, bg_rgb, bg_a);
                }
            }

            // --- Foreground text ---
            let mut x = 0usize;
            let ncols = cols.min(line.len());
            while x < ncols {
                let cell = line[x];
                if cell.is_widecont() {
                    x += 1;
                    continue;
                }
                let is_cursor = block_cursor && cursor.1 == y && cursor.0 == x;
                let ch = cell.ch();
                if ch == '\u{10EEEE}' {
                    x += 1;
                    continue;
                }
                let cluster_text = if cell.cluster != 0 { Some(term.cluster_text(&cell)) } else { None };
                let attrs = cell.attrs();
                let blink_off = attrs & A_BLINK != 0 && !view.blink_on;
                let hidden = attrs & A_HIDDEN != 0 || blink_off;
                let reverse = attrs & A_REVERSE != 0;
                let mut fg_rgb = if reverse {
                    Self::resolve_term(&self.theme, term, cell.bg, bg_default)
                } else {
                    Self::resolve_term(&self.theme, term, cell.fg, fg_default)
                };
                if attrs & A_DIM != 0 && !reverse {
                    fg_rgb = dim(fg_rgb);
                }
                if view.dim && !is_cursor {
                    fg_rgb = dim_toward(fg_rgb, bg_default);
                }
                if is_cursor {
                    fg_rgb = bg_default;
                }
                let cell_x = pane.x + x as i32 * cw;

                if cell.is_wide() {
                    if !hidden && !ch.is_whitespace() {
                        let style = Self::style_of(attrs);
                        let text = cluster_text.as_deref().unwrap_or("");
                        if !text.is_empty() {
                            self.draw_cell_cluster(buf, bw, bh, clip, cell_x, row_y, baseline_y, text, style, fg_rgb, true, dpi);
                        } else {
                            self.draw_cell_cluster(buf, bw, bh, clip, cell_x, row_y, baseline_y, &ch.to_string(), style, fg_rgb, true, dpi);
                        }
                    }
                    if attrs & A_UNDERLINE != 0 && !is_cursor {
                        let (ustyle, ucolor) = Self::underline_style_color(&self.theme, term, &cell, fg_rgb);
                        draw_underline(buf, bw, bh, clip, cell_x, row_y, cw * 2, chh, thick, ustyle, ucolor);
                    }
                    if attrs & A_STRIKE != 0 && !is_cursor {
                        fill_rect(buf, bw, bh, clip, Rect::new(cell_x, row_y + chh * 45 / 100, cw * 2, thick), fg_rgb, 255);
                    }
                    if cell.ul_color & UL_OVERLINE != 0 && !is_cursor {
                        fill_rect(buf, bw, bh, clip, Rect::new(cell_x, row_y, cw * 2, thick), fg_rgb, 255);
                    }
                    x += 2;
                    continue;
                }

                let style = Self::style_of(attrs);

                // Single-cell paths: cursor, hidden, reverse.
                if hidden {
                    x += 1;
                    continue;
                }
                if is_cursor || reverse {
                    if !ch.is_whitespace() {
                        let text = cluster_text.as_deref().unwrap_or("");
                        if !text.is_empty() {
                            self.draw_cell_cluster(buf, bw, bh, clip, cell_x, row_y, baseline_y, text, style, fg_rgb, false, dpi);
                        } else {
                            self.draw_cell_cluster(buf, bw, bh, clip, cell_x, row_y, baseline_y, &ch.to_string(), style, fg_rgb, false, dpi);
                        }
                    }
                    if attrs & A_UNDERLINE != 0 && !is_cursor {
                        let (ustyle, ucolor) = Self::underline_style_color(&self.theme, term, &cell, fg_rgb);
                        draw_underline(buf, bw, bh, clip, cell_x, row_y, cw, chh, thick, ustyle, ucolor);
                    }
                    if attrs & A_STRIKE != 0 && !is_cursor {
                        fill_rect(buf, bw, bh, clip, Rect::new(cell_x, row_y + chh * 45 / 100, cw, thick), fg_rgb, 255);
                    }
                    if cell.ul_color & UL_OVERLINE != 0 && !is_cursor {
                        fill_rect(buf, bw, bh, clip, Rect::new(cell_x, row_y, cw, thick), fg_rgb, 255);
                    }
                    x += 1;
                    continue;
                }

                // Gather a same-style run for shaping.
                let run_start = x;
                let mut rx = x;
                let mut run_text = String::new();
                while rx < ncols {
                    let c = line[rx];
                    if rx > run_start {
                        if c.is_widecont() || c.is_wide() {
                            break;
                        }
                        if block_cursor && cursor.1 == y && cursor.0 == rx {
                            break;
                        }
                        let ca = c.attrs();
                        if ca & (A_HIDDEN | A_REVERSE) != 0
                            || (ca & A_BLINK != 0 && !view.blink_on)
                            || Self::style_of(ca) != style
                        {
                            break;
                        }
                        let mut c_fg = Self::resolve_term(&self.theme, term, c.fg, fg_default);
                        if ca & A_DIM != 0 {
                            c_fg = dim(c_fg);
                        }
                        if c_fg != fg_rgb {
                            break;
                        }
                    }
                    if c.cluster != 0 {
                        if rx == run_start {
                            rx += 1;
                        }
                        break;
                    }
                    let rch = c.ch();
                    if !rch.is_ascii() && self.fonts.needs_fallback(style, rch) {
                        if rx == run_start {
                            rx += 1;
                        }
                        break;
                    }
                    run_text.push(if rch.is_whitespace() { ' ' } else { rch });
                    rx += 1;
                    if run_text.len() >= 128 {
                        break;
                    }
                }

                if rx - run_start >= 2 && !self.ligatures {
                    // Fast path: per-cell glyph blits, no rustybuzz shaping.
                    // Run gathering already ensured one style/fg for the run.
                    for cx in run_start..rx {
                        let c = line[cx];
                        let rch = c.ch();
                        if rch.is_whitespace() {
                            continue;
                        }
                        self.draw_cell_cluster(buf, bw, bh, clip, pane.x + cx as i32 * cw, row_y, baseline_y, &rch.to_string(), style, fg_rgb, false, dpi);
                    }
                } else if rx - run_start >= 2 {
                    let shaped = self.shape(style, &run_text);
                    let synth = self.fonts.synthetic(style);
                    let cw_i = cw;
                    for sg in &shaped.glyphs {
                        let g = self.fonts.glyph(style, sg.gid);
                        if g.w == 0 || g.h == 0 {
                            continue;
                        }
                        let pen_x = cell_x + sg.cell as i32 * cw_i + sg.x_off.round() as i32;
                        let pen_y = (baseline_y as f32 - sg.y).round() as i32;
                        blend_glyph_ex(buf, bw, bh, clip, pen_x + g.left, pen_y + g.top, g, fg_rgb, synth, dpi);
                    }
                } else if !ch.is_whitespace() || cluster_text.is_some() {
                    let text = cluster_text.as_deref().unwrap_or("");
                    if !text.is_empty() {
                        self.draw_cell_cluster(buf, bw, bh, clip, cell_x, row_y, baseline_y, text, style, fg_rgb, false, dpi);
                    } else {
                        self.draw_cell_cluster(buf, bw, bh, clip, cell_x, row_y, baseline_y, &ch.to_string(), style, fg_rgb, false, dpi);
                    }
                }

                // Decoration lines across the run.
                let end_x = pane.x + rx as i32 * cw;
                if attrs & A_UNDERLINE != 0 {
                    let (ustyle, ucolor) = Self::underline_style_color(&self.theme, term, &cell, fg_rgb);
                    draw_underline(buf, bw, bh, clip, cell_x, row_y, end_x - cell_x, chh, thick, ustyle, ucolor);
                }
                if attrs & A_STRIKE != 0 {
                    let sy = row_y + chh * 45 / 100;
                    fill_rect(buf, bw, bh, clip, Rect::new(cell_x, sy, end_x - cell_x, thick), fg_rgb, 255);
                }
                for cx in run_start..rx {
                    if line[cx].ul_color & UL_OVERLINE != 0 {
                        let ox = pane.x + cx as i32 * cw;
                        fill_rect(buf, bw, bh, clip, Rect::new(ox, row_y, cw, thick), fg_rgb, 255);
                    }
                }
                x = rx.max(x + 1);
            }
            // OSC 8 hyperlink underline.
            let link_color = inv(self.theme.palette[4]);
            for hx in 0..ncols {
                let c = line[hx];
                if c.link != 0 && !c.is_widecont() {
                    let span = if c.is_wide() { 2 } else { 1 };
                    let lx = pane.x + hx as i32 * cw;
                    fill_rect(buf, bw, bh, clip, Rect::new(lx, row_y + chh - thick - 1, cw * span, thick), link_color, 255);
                }
            }
            if cursor_visible && cursor_shape != 0 && cursor.1 == y && cursor.0 < ncols {
                let cx = pane.x + cursor.0 as i32 * cw;
                let wide = line.get(cursor.0).map(|c| c.is_wide()).unwrap_or(false);
                if cursor_shape == 1 {
                    let w = if wide { cw * 2 } else { cw };
                    let cthick = ((2.0 * dpi).round() as i32).max(2);
                    fill_rect(buf, bw, bh, clip, Rect::new(cx, row_y + chh - cthick, w, cthick), cursor_color, 255);
                } else {
                    let barw = ((cw as f32 / 6.0).round() as i32).max(1);
                    fill_rect(buf, bw, bh, clip, Rect::new(cx, row_y, barw, chh), cursor_color, 255);
                }
            }
        }
        // vesper graphics placements: decode once per frame, draw once in z-order.
        // Skipped in partial mode: placements are multi-row and unchanged
        // since the copied frame.
        if only_rows.is_none() && (!term.images.is_empty() || !term.image_ids.is_empty()) {
            let top_line = sb.saturating_sub(view.scroll_offset.min(sb));
            let mut imgs: Vec<crate::term::ImagePlacement> = term.resolved_images(top_line, rows);
            imgs.sort_by_key(|img| img.z);
            for img in imgs {
                let Some(data) = term.image_frame_bytes(img.data_id) else { continue };
                if data.is_empty() {
                    continue;
                }
                let cache_key = (img.data_id as usize, term.image_revision as usize);
                let decoded = if let Some(d) = self.image_cache.get(&cache_key) {
                    d.clone()
                } else {
                    let Some(d) = decode_png_rgba(data) else { continue };
                    let bytes = d.rgba.len();
                    let rc = Rc::new(d);
                    if self.image_cache.len() >= IMAGE_CACHE_MAX_ENTRIES
                        || self.image_cache_bytes.saturating_add(bytes) > IMAGE_CACHE_MAX_BYTES
                    {
                        self.image_cache.clear();
                        self.image_cache_bytes = 0;
                    }
                    self.image_cache.insert(cache_key, rc.clone());
                    self.image_cache_bytes = self.image_cache_bytes.saturating_add(bytes);
                    rc
                };
                let cell_w = cw * img.cell_w as i32;
                let cell_h = chh * img.cell_h as i32;
                let dx = pane.x + img.col as i32 * cw;
                let dy = pane.y + (img.line as isize - top_line as isize) as i32 * chh;
                let clip_img = clip.intersect(&Rect::new(dx, dy, cell_w, cell_h));
                if clip_img.w <= 0 || clip_img.h <= 0 {
                    continue;
                }
                let sx = img.src_x.min(decoded.w);
                let sy = img.src_y.min(decoded.h);
                let sw = if img.src_w == 0 { decoded.w - sx } else { img.src_w.min(decoded.w - sx) };
                let sh = if img.src_h == 0 { decoded.h - sy } else { img.src_h.min(decoded.h - sy) };
                if sw == 0 || sh == 0 {
                    continue;
                }
                let step_x = cell_w as f32 / sw as f32;
                let step_y = cell_h as f32 / sh as f32;
                for py in 0..sh {
                    let src_y = sy + py;
                    let y0 = dy + (py as f32 * step_y) as i32;
                    let y1 = dy + ((py + 1) as f32 * step_y) as i32;
                    if y1 <= clip_img.y || y0 >= clip_img.y + clip_img.h {
                        continue;
                    }
                    for px_i in 0..sw {
                        let src_x = sx + px_i;
                        let x0 = dx + (px_i as f32 * step_x) as i32;
                        let x1 = dx + ((px_i + 1) as f32 * step_x) as i32;
                        if x1 <= clip_img.x || x0 >= clip_img.x + clip_img.w {
                            continue;
                        }
                        let off = (src_y * decoded.w + src_x) * 4;
                        let r = decoded.rgba[off] as u32;
                        let g = decoded.rgba[off + 1] as u32;
                        let b = decoded.rgba[off + 2] as u32;
                        let a = decoded.rgba[off + 3] as u32;
                        if a == 0 {
                            continue;
                        }
                        let rgb = (r << 16) | (g << 8) | b;
                        if a >= 255 {
                            fill_rect_opaque(buf, bw, bh, clip_img, Rect::new(x0, y0, (x1 - x0).max(1), (y1 - y0).max(1)), rgb);
                        } else {
                            blend_rect(buf, bw, bh, clip_img, Rect::new(x0, y0, (x1 - x0).max(1), (y1 - y0).max(1)), rgb, a as u8);
                        }
                    }
                }
            }
        }
    }

    /// Draw simple UI text (no shaping) at a baseline, clipped. Returns advance width.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_ui_text(
        &mut self,
        buf: &mut [u32],
        bw: usize,
        bh: usize,
        clip: Rect,
        x: i32,
        baseline_y: i32,
        text: &str,
        style: u8,
        rgb: u32,
    ) -> i32 {
        use unicode_width::UnicodeWidthChar;
        let cw = self.fonts.cell_w as i32;
        let chh = self.fonts.cell_h as i32;
        let top = baseline_y - self.fonts.baseline;
        let mut pen = x;
        for c in text.chars() {
            let w = c.width().unwrap_or(0) as i32;
            if w == 0 {
                continue;
            }
            if !c.is_whitespace() {
                let (fk, gid) = self.fonts.resolve(style, c);
                let synth = if fk < 4 { self.fonts.synthetic(style) } else { (false, false) };
                let dpi = self.fonts.dpi.max(1.0);
                let g = self.fonts.glyph(fk, gid);
                let cell_clip = clip.intersect(&Rect::new(pen, top, cw * w, chh));
                if let Some(color) = g.color.as_ref() {
                    let x0 = pen + (cw * w - g.w as i32) / 2;
                    let y0 = top + (chh - g.h as i32) / 2;
                    blend_color_glyph(buf, bw, bh, cell_clip, x0, y0, g.w, g.h, color);
                } else {
                    blend_glyph_ex(buf, bw, bh, cell_clip, pen + g.left, baseline_y + g.top, g, rgb, synth, dpi);
                }
            }
            pen += cw * w;
        }
        pen
    }
}

fn draw_underline(buf: &mut [u32], bw: usize, bh: usize, clip: Rect, x: i32, row_y: i32, w: i32, chh: i32, thick: i32, style: u8, rgb: u32) {
    if w <= 0 {
        return;
    }
    let y1 = row_y + chh - thick - 1;
    match style {
        2 => {
            fill_rect(buf, bw, bh, clip, Rect::new(x, y1 - thick - 1, w, thick), rgb, 255);
            fill_rect(buf, bw, bh, clip, Rect::new(x, y1, w, thick), rgb, 255);
        }
        3 => {
            let step = (thick * 2).max(2);
            let mut dx = 0;
            while dx < w {
                let yy = if (dx / step) % 2 == 0 { y1 - 1 } else { y1 + 1 };
                fill_rect(buf, bw, bh, clip, Rect::new(x + dx, yy, step.min(w - dx), thick), rgb, 255);
                dx += step;
            }
        }
        4 => {
            let dot = thick.max(1);
            let gap = (thick * 2).max(2);
            let mut dx = 0;
            while dx < w {
                fill_rect(buf, bw, bh, clip, Rect::new(x + dx, y1, dot.min(w - dx), thick), rgb, 255);
                dx += gap;
            }
        }
        5 => {
            let dash = (thick * 3).max(3);
            let gap = (thick * 2).max(2);
            let mut dx = 0;
            while dx < w {
                fill_rect(buf, bw, bh, clip, Rect::new(x + dx, y1, dash.min(w - dx), thick), rgb, 255);
                dx += dash + gap;
            }
        }
        _ => {
            fill_rect(buf, bw, bh, clip, Rect::new(x, y1, w, thick), rgb, 255);
        }
    }
}

fn dim(rgb: u32) -> u32 {
    let r = (rgb >> 16) & 0xff;
    let g = (rgb >> 8) & 0xff;
    let b = rgb & 0xff;
    ((r * 2 / 3) << 16) | ((g * 2 / 3) << 8) | (b * 2 / 3)
}

fn dim_toward(rgb: u32, bg: u32) -> u32 {
    let mix = |fg: u32, bg: u32| (fg * 62 + bg * 38) / 100;
    let r = mix((rgb >> 16) & 0xff, (bg >> 16) & 0xff);
    let g = mix((rgb >> 8) & 0xff, (bg >> 8) & 0xff);
    let b = mix(rgb & 0xff, bg & 0xff);
    (r << 16) | (g << 8) | b
}

#[allow(clippy::too_many_arguments)]
fn blend_color_glyph(buf: &mut [u32], bw: usize, bh: usize, clip: Rect, x0: i32, y0: i32, w: usize, h: usize, px: &[u32]) {
    for yy in 0..h {
        let y = y0 + yy as i32;
        if y < clip.y || y >= clip.y + clip.h || y < 0 || y >= bh as i32 {
            continue;
        }
        let row = y as usize * bw;
        for xx in 0..w {
            let x = x0 + xx as i32;
            if x < clip.x || x >= clip.x + clip.w || x < 0 || x >= bw as i32 {
                continue;
            }
            let src = px[yy * w + xx];
            let sa = (src >> 24) & 0xff;
            if sa == 0 {
                continue;
            }
            let i = row + x as usize;
            let dst = buf[i];
            let inv = 255 - sa;
            let sr = (src >> 16) & 0xff;
            let sg = (src >> 8) & 0xff;
            let sb = src & 0xff;
            let dr = (dst >> 16) & 0xff;
            let dg = (dst >> 8) & 0xff;
            let db = dst & 0xff;
            let da = (dst >> 24) & 0xff;
            let r = (sr + (dr * inv + 127) / 255).min(255);
            let g = (sg + (dg * inv + 127) / 255).min(255);
            let b = (sb + (db * inv + 127) / 255).min(255);
            let a = (sa + (da * inv + 127) / 255).min(255);
            buf[i] = (a << 24) | (r << 16) | (g << 8) | b;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blend_glyph_ex(
    buf: &mut [u32],
    bw: usize,
    bh: usize,
    clip: Rect,
    x0: i32,
    y0: i32,
    g: &font::RasterGlyph,
    fg_rgb: u32,
    synth: (bool, bool),
    dpi: f32,
) {
    blend_glyph_inner(buf, bw, bh, clip, x0, y0, g, fg_rgb, synth.1);
    if synth.0 {
        let off = dpi.round().max(1.0) as i32;
        blend_glyph_inner(buf, bw, bh, clip, x0 + off, y0, g, fg_rgb, synth.1);
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::needless_range_loop)]
fn blend_glyph_inner(
    buf: &mut [u32],
    bw: usize,
    bh: usize,
    clip: Rect,
    x0: i32,
    y0: i32,
    g: &font::RasterGlyph,
    fg_rgb: u32,
    italic: bool,
) {
    if g.w == 0 || g.h == 0 || g.cov.len() < g.w * g.h {
        return;
    }
    for gy in 0..g.h {
        let y = y0 + gy as i32;
        if y < clip.y || y >= clip.y + clip.h || y < 0 || y >= bh as i32 {
            continue;
        }
        let row = &g.cov[gy * g.w..(gy + 1) * g.w];
        let dst_row = y as usize * bw;
        let shear = if italic { ((g.h - 1 - gy) as i32) / 5 } else { 0 };
        for gx in 0..g.w {
            let cov = row[gx] as u32;
            if cov == 0 {
                continue;
            }
            let x = x0 + gx as i32 + shear;
            if x < clip.x || x >= clip.x + clip.w || x < 0 || x >= bw as i32 {
                continue;
            }
            let i = dst_row + x as usize;
            buf[i] = blend_px(buf[i], fg_rgb, cov);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premult_and_blend() {
        let p = premult(0xff8000, 128);
        assert_eq!((p >> 24) & 0xff, 128);
        let b = blend_px(p, 0xffffff, 128);
        assert_eq!((b >> 24) & 0xff, 192);
        assert_eq!((b >> 16) & 0xff, 192);
    }

    #[test]
    fn theme_palette() {
        let t = Theme::new(255, true);        assert_eq!(t.resolve(crate::term::color_indexed(1), 0), 0xe06c75);
        assert_eq!(t.resolve(crate::term::color_rgb(1, 2, 3), 0), 0x010203);
        assert_eq!(t.resolve(0, 0x123456), 0x123456);
        // cube color 16 = black, 196 = pure red
        assert_eq!(t.resolve(crate::term::color_indexed(196), 0), 0xff0000);
        let l = Theme::new(255, false);
        assert_eq!(l.bg, 0xfafafa);
        assert_eq!(l.resolve(crate::term::color_indexed(4), 0), 0x4078f2);
    }

    #[test]
    fn blend_rect_preserves_underlying_alpha() {
        let mut buf = vec![0xff204060u32; 4];
        blend_rect(&mut buf, 2, 2, Rect::new(0, 0, 2, 2), Rect::new(0, 0, 1, 1), 0xffffff, 90);
        assert_eq!((buf[0] >> 24) & 0xff, 255);
        assert_ne!(buf[0], 0xff204060);
        assert_eq!(buf[1], 0xff204060);
    }

    #[test]
    fn golden_frame_render_snapshot() {
        let (cw, ch) = (8usize, 16usize);
        let (cols, rows) = (24usize, 6usize);
        let (bw, bh) = (cw * cols, ch * rows);
        let mut r = Renderer::with_test_font(cw, ch, 12, 235, true);
        let mut term = Terminal::new(cols, rows, 4096);
        let mut p = vte::Parser::new();
        let data = concat!(
            "hello \x1b[1mbold\x1b[0m \x1b[31mred\x1b[0m\r\n",
            "\x1b[4munderline\x1b[0m \x1b[7mrev\x1b[0m \x1b[44mbg\x1b[0m\r\n",
            "wide 中文 end\r\n",
            "tab\tsep\r\n",
            "cursor line\x1b[2;5H",
        );
        term.feed(&mut p, data.as_bytes());
        let mut buf = vec![0u32; bw * bh];
        let view = View {
            cursor_on: true,
            scroll_offset: 0,
            selection: Some(Selection::ordered((0, 1), (1, 4))),
            cursor_style: 0,
            blink_on: true,
            dim: false,
        };
        let pane = Rect::new(0, 0, bw as i32, bh as i32);
        r.render_pane(&mut buf, bw, bh, pane, &term, &view, None);
        draw_border(&mut buf, bw, bh, pane, Rect::new(0, 0, bw as i32, bh as i32), 0x61afef, 2);
        let mut hash: u64 = 0xcbf29ce484222325;
        for &px in &buf {
            hash ^= px as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        assert_eq!(hash, 16055529433019686800);
    }

    #[test]
    fn partial_rows_match_full_render_on_blink_toggle() {
        let (cw, ch) = (8usize, 16usize);
        let (cols, rows) = (24usize, 4usize);
        let (bw, bh) = (cw * cols, ch * rows);
        let mut r = Renderer::with_test_font(cw, ch, 12, 235, true);
        r.ligatures = false;
        let mut term = Terminal::new(cols, rows, 4096);
        let mut p = vte::Parser::new();
        term.feed(&mut p, b"ab\x1b[5mX\x1b[0m\r\ncd");
        let pane = Rect::new(0, 0, bw as i32, bh as i32);
        let view_on = View {
            cursor_on: true,
            scroll_offset: 0,
            selection: None,
            cursor_style: 0,
            blink_on: true,
            dim: false,
        };
        let mut buf_on = vec![0u32; bw * bh];
        r.render_pane(&mut buf_on, bw, bh, pane, &term, &view_on, None);

        let view_off = View { blink_on: false, ..view_on };
        let mut buf_full = vec![0u32; bw * bh];
        r.render_pane(&mut buf_full, bw, bh, pane, &term, &view_off, None);

        // Blink-only redraw: start from the previous frame, repaint only
        // the blink row (0) and the cursor row (1).
        let mut buf_part = buf_on.clone();
        r.render_pane(&mut buf_part, bw, bh, pane, &term, &view_off, Some(&[0, 1]));
        assert_eq!(buf_part, buf_full);
    }

    #[test]
    fn ligatures_off_fast_path_still_draws_runs() {
        let (cw, ch) = (8usize, 16usize);
        let (cols, rows) = (24usize, 4usize);
        let (bw, bh) = (cw * cols, ch * rows);
        let mut r = Renderer::with_test_font(cw, ch, 12, 255, true);
        r.ligatures = false;
        let mut term = Terminal::new(cols, rows, 4096);
        let mut p = vte::Parser::new();
        term.feed(&mut p, b"abcdefghij");
        let pane = Rect::new(0, 0, bw as i32, bh as i32);
        let view = View { cursor_on: false, ..Default::default() };
        let mut buf = vec![0u32; bw * bh];
        r.render_pane(&mut buf, bw, bh, pane, &term, &view, None);
        // Not a uniform background: the run was drawn cell by cell.
        assert!(buf.iter().any(|&px| px != buf[0]));
    }

    #[test]
    fn shaped_glyph_cells_follow_grid() {
        let Some(mut r) = Renderer::new(15.5, 255, true, None) else { return };
        let s = r.shape(0, "abc");
        assert!(s.glyphs.len() >= 3);
        let cells: Vec<u16> = s.glyphs.iter().take(3).map(|g| g.cell).collect();
        assert_eq!(cells, vec![0, 1, 2]);
    }
}


#[cfg(test)]
mod extra_tests {
    use super::*;

    #[test]
    fn theme_scheme_presets() {
        let f = Theme::new_with_scheme(255, true, Scheme::Flexoki);
        assert_eq!(f.bg, 0x100f0f);
        assert_eq!(f.resolve(crate::term::color_indexed(1), 0), 0xd14d41);
        assert_eq!(Theme::new_with_scheme(255, false, Scheme::Flexoki).bg, 0xfffcf0);
        assert_eq!(Theme::new_with_scheme(255, true, Scheme::Vscode).bg, 0x1e1e1e);
        assert_eq!(Theme::new_with_scheme(255, false, Scheme::Vscode).bg, 0xffffff);
        assert_eq!(Theme::new_with_scheme(255, true, Scheme::Kanso).bg, 0x1f1f28);
        assert_eq!(Theme::new_with_scheme(255, false, Scheme::Kanso).bg, 0xf2ecbc);
        assert_eq!(Theme::new_with_scheme(255, true, Scheme::Gruvbox).bg, 0x282828);
        assert_eq!(Theme::new_with_scheme(255, true, Scheme::Solarized).bg, 0x002b36);
        assert_eq!(Theme::new_with_scheme(255, true, Scheme::Dracula).bg, 0x282a36);
        assert_eq!(Theme::new_with_scheme(255, false, Scheme::Dracula).bg, 0xfffbeb);
        assert_eq!(Theme::new_with_scheme(255, true, Scheme::Nord).bg, 0x2e3440);
        assert_eq!(Theme::new_with_scheme(255, false, Scheme::Nord).bg, 0xeceff4);
        assert_eq!(Theme::new_with_scheme(255, true, Scheme::CatppuccinMocha).bg, 0x1e1e2e);
        assert_eq!(Theme::new_with_scheme(255, false, Scheme::CatppuccinMocha).bg, 0xeff1f5);
        assert_eq!(Theme::new_with_scheme(255, true, Scheme::TokyoNight).bg, 0x1a1b26);
        assert_eq!(Theme::new_with_scheme(255, false, Scheme::TokyoNight).bg, 0xe1e2e7);
    }
    #[test]
    fn reverse_video_inverts_rendered_colors() {
        let (cw, ch) = (8usize, 16usize);
        let (cols, rows) = (8usize, 2usize);
        let (bw, bh) = (cw * cols, ch * rows);
        let mut r = Renderer::with_test_font(cw, ch, 12, 255, true);
        let mut term = crate::term::Terminal::new(cols, rows, 4096);
        let mut p = vte::Parser::new();
        let pane = Rect::new(0, 0, bw as i32, bh as i32);
        let view = View { cursor_on: false, ..Default::default() };
        let mut normal = vec![0u32; bw * bh];
        r.render_pane(&mut normal, bw, bh, pane, &term, &view, None);
        term.feed(&mut p, b"\x1b[?5h");
        let mut flipped = vec![0u32; bw * bh];
        r.render_pane(&mut flipped, bw, bh, pane, &term, &view, None);
        assert_eq!(flipped[0], normal[0] ^ 0x00ff_ffff);
    }

    #[test]
    fn image_cache_respects_byte_budget_and_trim() {
        let mut r = Renderer::with_test_font(8, 16, 12, 255, true);
        let big = || Rc::new(DecodedImage { w: 1, h: 1, rgba: vec![0u8; IMAGE_CACHE_MAX_BYTES / 2 + 1] });
        r.image_cache.insert((1, 1), big());
        r.image_cache_bytes = IMAGE_CACHE_MAX_BYTES / 2 + 1;
        assert_eq!(r.image_cache.len(), 1);
        // Adding another entry would exceed the byte cap: cache is cleared first.
        let rc = big();
        let bytes = rc.rgba.len();
        if r.image_cache.len() >= IMAGE_CACHE_MAX_ENTRIES
            || r.image_cache_bytes.saturating_add(bytes) > IMAGE_CACHE_MAX_BYTES
        {
            r.image_cache.clear();
            r.image_cache_bytes = 0;
        }
        r.image_cache.insert((2, 2), rc);
        r.image_cache_bytes += bytes;
        assert_eq!(r.image_cache.len(), 1);
        assert!(r.image_cache_bytes <= IMAGE_CACHE_MAX_BYTES);
        r.trim_caches();
        assert!(r.image_cache.is_empty());
        assert_eq!(r.image_cache_bytes, 0);
    }

}
