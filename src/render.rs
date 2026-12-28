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
            (Scheme::Melange, true) => [
                0x2a251f, 0xc4746e, 0xa3a56b, 0xe0ad5a, 0x7e9bb5, 0xb18fa6, 0x7fb4a3, 0xece0d0,
                0x5c5346, 0xd6897c, 0xb8b97e, 0xecc07a, 0x94aec9, 0xc4a3ba, 0x93c9b8, 0xf7ede0,
            ],
            (Scheme::Melange, false) => [
                0x403828, 0xa34a44, 0x6f7a3a, 0xb07a24, 0x4a6a8a, 0x8a5f7d, 0x4a7a68, 0x8a7a63,
                0xb8a888, 0xc4746e, 0x8a9550, 0xd09a3c, 0x61809f, 0xa87fa0, 0x659a86, 0x2a251f,
            ],
            (Scheme::Everforest, true) => [
                0x232a2e, 0xe67e80, 0xa7c080, 0xdbbc7f, 0x7fbbb3, 0xd699b6, 0x83c092, 0xd3c6aa,
                0x414b50, 0xf4908f, 0xb8d49a, 0xeccd93, 0x93d3c8, 0xe8a9c8, 0x9aced9, 0xfff6e3,
            ],
            (Scheme::Everforest, false) => [
                0x5c6a72, 0xf85552, 0x8da101, 0xdfa000, 0x3a94c5, 0xdf69ba, 0x35a77c, 0x8a9a8f,
                0xbdc3af, 0xf96f6a, 0xa8b85a, 0xefb93a, 0x5ab4d5, 0xef82c8, 0x4ab892, 0x40473d,
            ],
            (Scheme::RosePine, true) => [
                0x1f1d2e, 0xeb6f92, 0x9ccfd8, 0xf6c177, 0x31748f, 0xc4a7e7, 0x6baebd, 0xe0def4,
                0x6e6a86, 0xf08aa8, 0xb8e6f0, 0xfaca8f, 0x4a9ac4, 0xd4bcf5, 0xb8e6f0, 0xfffaf0,
            ],
            (Scheme::RosePine, false) => [
                0x575279, 0xb4637a, 0x56949f, 0xea9d34, 0x286983, 0x907aa9, 0x56949f, 0x797593,
                0xa8a3b8, 0xc97a8f, 0x6fa8b3, 0xf5b355, 0x3a8ab5, 0xa894c4, 0x6fa8b3, 0x575279,
            ],
            (Scheme::Railscasts, true) => [
                0x232323, 0xda4939, 0xa5c261, 0xffc66d, 0x6d9cbe, 0xbc9458, 0x519fbe, 0xe6e1dc,
                0x5a5a5a, 0xe86a5a, 0xbdcf8a, 0xffd98a, 0x8ab5d6, 0xd1ad77, 0x72b3cf, 0xffffff,
            ],
            (Scheme::Railscasts, false) => [
                0x3b2f26, 0xb03a2a, 0x6d8a3a, 0xb07a1e, 0x4a7296, 0x8a6a3a, 0x3a7a96, 0x8a7a6a,
                0xb0a090, 0xda4939, 0x87a04d, 0xd09a34, 0x6390b5, 0xa8874f, 0x519fbe, 0x232323,
            ],
            (Scheme::Monokai, true) => [
                0x272822, 0xf92672, 0xa6e22e, 0xe6db74, 0x66d9ef, 0xae81ff, 0xa1efe4, 0xf8f8f2,
                0x75715e, 0xff4d8d, 0xbeed5a, 0xf2e695, 0x83e5f7, 0xc3a5ff, 0xb5f5ec, 0xffffff,
            ],
            (Scheme::Monokai, false) => [
                0x272822, 0xd81e5b, 0x7aa30f, 0xa8941e, 0x2a9ab8, 0x8a5fd6, 0x38b8a8, 0x7a7668,
                0xb8b4a0, 0xf92672, 0xa6e22e, 0xd8b83a, 0x4abed8, 0xae81ff, 0x5fd0c0, 0x1e1f1a,
            ],
            (Scheme::Horizon, true) => [
                0x1c1e26, 0xe95678, 0xa3be8c, 0xe9c46a, 0x26bbd9, 0xb877db, 0x59e3e3, 0xd5d8da,
                0x565a6b, 0xff7a9c, 0xbfdcab, 0xfccf8f, 0x4ccfe8, 0xd09af0, 0x7bf2f2, 0xffffff,
            ],
            (Scheme::Horizon, false) => [
                0x3b3f4a, 0xc93a5c, 0x6d9a5a, 0xd98a2e, 0x1e8ab0, 0x9a4fc0, 0x2bb8b8, 0x8a7a72,
                0xb8a89a, 0xe95678, 0x8ab877, 0xe8a84a, 0x3aa8cc, 0xb877db, 0x59e3e3, 0x1c1e26,
            ],
            (Scheme::Ayu, true) => [
                0x0b0e14, 0xf07178, 0xa3d65c, 0xffb454, 0x59c2ff, 0xd2a6ff, 0x95e6cb, 0xbfbdb6,
                0x565b66, 0xff8a90, 0xbfe08a, 0xffc47a, 0x7cd0ff, 0xe0baff, 0xb5f2dc, 0xf3f4f5,
            ],
            (Scheme::Ayu, false) => [
                0x5c6773, 0xe05a62, 0x6da832, 0xd9902e, 0x2f8ac9, 0x8a5fc0, 0x3aa398, 0x9a9aa3,
                0xb8bcc4, 0xf07178, 0x86b300, 0xf2b25c, 0x59c2ff, 0xa37acc, 0x55b4b2, 0x0b0e14,
            ],
            (Scheme::Tomorrow, true) => [
                0x1d1f21, 0xcc6666, 0xb5bd68, 0xf0c674, 0x81a2be, 0xb294bb, 0x8abeb7, 0xc5c8c6,
                0x969896, 0xd54e53, 0xb9ca4a, 0xe7c547, 0x7aa2f7, 0xb267e8, 0x70c0ba, 0xffffff,
            ],
            (Scheme::Tomorrow, false) => [
                0x4d4d4c, 0xc82829, 0x718c00, 0xeab700, 0x4271ae, 0x8959a8, 0x3e999f, 0x8e908c,
                0xb0b0ae, 0xd54e53, 0x8a9a2e, 0xd8a812, 0x5a8ac0, 0xa06ab8, 0x55b0b8, 0x1d1f21,
            ],
            (Scheme::Nightfox, true) => [
                0x192226, 0xe27878, 0xa3c48d, 0xebcb8b, 0x6693bf, 0xb490ca, 0x7fb4ca, 0xcdd9e5,
                0x2d3a44, 0xf08a8a, 0xbcdaa8, 0xf5dca3, 0x81a8d6, 0xc9a8dd, 0x9ac9dc, 0xffffff,
            ],
            (Scheme::Nightfox, false) => [
                0x37302f, 0xc94f6d, 0x639a4a, 0xb08c2e, 0x3a6a9a, 0x8a5fb5, 0x3a8a9a, 0x8a8078,
                0xb8ae9e, 0xe06a84, 0x7ab85c, 0xc9a83c, 0x4d82b8, 0xa67acc, 0x4da8b8, 0x192226,
            ],
            (Scheme::Cobalt2, true) => [
                0x193549, 0xff628c, 0xa5ff90, 0xffe873, 0x0aa3ff, 0xc77dff, 0x7fdbff, 0xe0e0e0,
                0x2a5a7a, 0xff8aa8, 0xc0ffb0, 0xfff2a8, 0x3db5ff, 0xd8a8ff, 0x9ae8ff, 0xffffff,
            ],
            (Scheme::Cobalt2, false) => [
                0x193549, 0xd6406a, 0x4a9a2e, 0xc9a812, 0x0878cc, 0x8a4fd6, 0x1a9ab8, 0x6a8a9a,
                0x9ab8c8, 0xff628c, 0x6ab84a, 0xe8c832, 0x3a9fe8, 0xa87ae8, 0x4db8cc, 0x0c2436,
            ],
            (Scheme::Synthwave, true) => [
                0x26212e, 0xff6c8b, 0x72f1b8, 0xf9f295, 0x5a8cff, 0xff7eb6, 0x2de2e6, 0xf8f8f2,
                0x6a5878, 0xff8fa8, 0x9fffc9, 0xfffac9, 0x7aa8ff, 0xff9ec9, 0x66f0f5, 0xffffff,
            ],
            (Scheme::Synthwave, false) => [
                0x26212e, 0xd6406a, 0x2eb877, 0xc9a812, 0x3a6ad8, 0xd65fa8, 0x14b8b8, 0x8a7a8a,
                0xc0a8bc, 0xff6c8b, 0x4ecf8a, 0xe8c832, 0x5a8cff, 0xff8ac2, 0x2de2e6, 0x17121f,
            ],
            (Scheme::ShadesOfPurple, true) => [
                0x2d2b55, 0xff6383, 0x9ef29e, 0xffd985, 0x5ad0ff, 0xe18aff, 0x7ff2e8, 0xf5f5fa,
                0x6a6890, 0xff85a3, 0xbcffa8, 0xffe8b3, 0x84e0ff, 0xefaaff, 0x9ff7f0, 0xffffff,
            ],
            (Scheme::ShadesOfPurple, false) => [
                0x2d2b55, 0xd6405f, 0x3fae62, 0xc79a2e, 0x2a9ac9, 0xb84fd6, 0x1ab8a8, 0x8a88a8,
                0xc0bedd, 0xff6383, 0x5cc474, 0xe8bc5a, 0x5ad0ff, 0xd48af5, 0x4dd0c4, 0x1e1c3d,
            ],
            (Scheme::Oceanic, true) => [
                0x1b2b34, 0xec5f67, 0x99c794, 0xfac863, 0x6699cc, 0xc594c5, 0x62b3b2, 0xcdd3de,
                0x4f5b66, 0xf78c8c, 0xb8e0b3, 0xffd98a, 0x84b8e8, 0xdbb5dd, 0x8ac9c8, 0xffffff,
            ],
            (Scheme::Oceanic, false) => [
                0x1b2b34, 0xc73e47, 0x5a9a54, 0xc79a2e, 0x3a74a8, 0xa05fa8, 0x3a8a88, 0x6f7f88,
                0xaec6cc, 0xec5f67, 0x7ab874, 0xe8bc5a, 0x5a8ac0, 0xc594c5, 0x4a9a98, 0x0f1f26,
            ],
            (Scheme::Palenight, true) => [
                0x292d3e, 0xff5370, 0xc3e88d, 0xffcb6b, 0x82aaff, 0xc792ea, 0x89ddff, 0xa6accd,
                0x676e95, 0xff7a93, 0xd9f2a8, 0xffd98f, 0xa8c4ff, 0xdbb5f7, 0xa8e8ff, 0xffffff,
            ],
            (Scheme::Palenight, false) => [
                0x292d3e, 0xe03a56, 0x91b83a, 0xe09c1e, 0x4a7ad8, 0x9a5fd6, 0x3ab8e8, 0x7a7fa3,
                0xbcc0d8, 0xff5370, 0xaed86a, 0xffcb6b, 0x6fa0ff, 0xc792ea, 0x89ddff, 0x171a26,
            ],
            (Scheme::NightOwl, true) => [
                0x011627, 0xef5350, 0x22da6e, 0xecc48d, 0x82aaff, 0xc792ea, 0x7fdbca, 0xd6deeb,
                0x637777, 0xff7070, 0x5aff9a, 0xfcd8a8, 0xa8c4ff, 0xdbb5f7, 0xa8f0e0, 0xffffff,
            ],
            (Scheme::NightOwl, false) => [
                0x403f55, 0xd83838, 0x2e9a5a, 0xbf8a1e, 0x3a74c9, 0x8a4fc0, 0x2a9a9a, 0x8a8aa3,
                0xc0c0d8, 0xef5350, 0x4ab874, 0xe0aa3a, 0x5a8ad8, 0xa875d8, 0x4ab8b8, 0x011627,
            ],
            (Scheme::Moonlight, true) => [
                0x0f1b2d, 0xff5370, 0x3ecf8e, 0xffce54, 0x6ab0ff, 0xc792ea, 0x5eead4, 0xdbeafe,
                0x334155, 0xff8a8a, 0x6ee7b7, 0xffe08a, 0x8ac2ff, 0xdbb5f7, 0x99f6e4, 0xffffff,
            ],
            (Scheme::Moonlight, false) => [
                0x0f1b2d, 0xe03a56, 0x1ea86a, 0xc79a2e, 0x3a7ad8, 0x9a5fd6, 0x1ab8a8, 0x7a8aa3,
                0xb8c8dc, 0xff5370, 0x2ab87a, 0xe8bc5a, 0x6ab0ff, 0xc792ea, 0x5eead4, 0x060d18,
            ],
            (Scheme::Andromeda, true) => [
                0x23222f, 0xff5c8a, 0x8fce9e, 0xffd968, 0x6acbff, 0xbca0ff, 0x00e0c7, 0xe6e6e6,
                0x5a5a6e, 0xff8aa8, 0xd4f2a8, 0xffe88a, 0x8ad4ff, 0xd4bfff, 0x66f2e0, 0xffffff,
            ],
            (Scheme::Andromeda, false) => [
                0x23222f, 0xe0447a, 0x6aa83e, 0xd99a2e, 0x2a9ac9, 0x8a6ae8, 0x1ab8a0, 0x8a8aa3,
                0xc0bed6, 0xff5c8a, 0x8fce9e, 0xe8bc5a, 0x5ec8e8, 0xbca0ff, 0x14b8a0, 0x14131e,
            ],
            (Scheme::Poimandres, true) => [
                0x0b1120, 0xf97583, 0x6ee7a0, 0xffd479, 0x6ac8ff, 0xb4a7ff, 0x5eead4, 0xe2e8f0,
                0x47556b, 0xffa3ad, 0x9ff2bc, 0xffe29a, 0x8ad4ff, 0xcac2ff, 0x99f6e4, 0xffffff,
            ],
            (Scheme::Poimandres, false) => [
                0x0b1120, 0xe04a5a, 0x2ea85e, 0xd99a2e, 0x2a8ac9, 0x7a6ae8, 0x1ab8a0, 0x7a8a9a,
                0xb8c8d4, 0xf97583, 0x4ac474, 0xe8bc5a, 0x5ab8e8, 0x9a8af5, 0x4dd0c4, 0x060a12,
            ],
            (Scheme::Vesper, true) => [
                0x0b0b0b, 0xe06c5a, 0xa3a380, 0xffc53d, 0x6e8ca8, 0x9a86b8, 0x6ea8a0, 0xe8e8e8,
                0x555555, 0xf08a6a, 0xb8b890, 0xffd97a, 0x9ab8d4, 0xc2b2da, 0x8ac2ba, 0xffffff,
            ],
            (Scheme::Vesper, false) => [
                0x1a1a1a, 0xb85a42, 0x6a6a4a, 0xd9a812, 0x4a6a8a, 0x7a6a9a, 0x4a8a80, 0x8a877c,
                0xbdb8a8, 0xe06c5a, 0x8a8a68, 0xffc53d, 0x6e8ca8, 0x9a86b8, 0x6ea8a0, 0x0b0b0b,
            ],
            (Scheme::Cyberdream, true) => [
                0x16181d, 0xe93d82, 0x5effa8, 0xf5e66b, 0x5ea4ff, 0xb4a7ff, 0x56b6f7, 0xe7e7ef,
                0x6c7380, 0xff8fa8, 0x8affc0, 0xfff8a3, 0x8ab8ff, 0xcabbff, 0x8ac9ff, 0xffffff,
            ],
            (Scheme::Cyberdream, false) => [
                0x16181d, 0xd12a68, 0x1ea86a, 0xc9a812, 0x2a7ad8, 0x7a5ae8, 0x1ab8e8, 0x8a8aa3,
                0xb8bcc8, 0xff6b81, 0x3ecf8e, 0xe8c832, 0x5ea4ff, 0x9a86f5, 0x56b6f7, 0x0c0d12,
            ],
            (Scheme::Bluloco, true) => [
                0x20242b, 0xff6363, 0x71c77b, 0xf2c14e, 0x368ff9, 0xb477cf, 0x3fc1c9, 0xc0c5ce,
                0x5a6270, 0xff8a8a, 0x9adca3, 0xffd97a, 0x6aa8ff, 0xcc9ade, 0x72d4dc, 0xffffff,
            ],
            (Scheme::Bluloco, false) => [
                0x282c34, 0xe03a3a, 0x4a9a54, 0xd99000, 0x2a74d8, 0x8a4fc0, 0x1a8a96, 0x8a94a3,
                0xc0c8d4, 0xff6363, 0x71c77b, 0xf2b83a, 0x4a9af5, 0xa87ad8, 0x3fb8c4, 0x10131a,
            ],
            (Scheme::Winter, true) => [
                0x0c1622, 0xff6b7a, 0x7ce38b, 0xffd97a, 0x6aa8ff, 0xb18cff, 0x5ccfe6, 0xe6f1ff,
                0x4a6076, 0xff8a9a, 0xa8f2b8, 0xffe8a8, 0x8ab8ff, 0xc9a8ff, 0x8ae0f2, 0xffffff,
            ],
            (Scheme::Winter, false) => [
                0x2b3a4a, 0xe0445a, 0x3a9a4a, 0xc98a2e, 0x2a7ad8, 0x8a5ae8, 0x1a8aa8, 0x8a9aa8,
                0xc0ccd8, 0xff6b7a, 0x5ab86a, 0xe8aa3a, 0x5a8ae8, 0xa87ae8, 0x4ab8c8, 0x0c1622,
            ],
            (Scheme::Spaceduck, true) => [
                0x0f111a, 0xe27878, 0xb4be82, 0xebcb8b, 0x7abff8, 0xc9a7eb, 0x6fd3e7, 0xecf0c1,
                0x3a3f55, 0xf08a8a, 0xd0dc9e, 0xf5dca3, 0x9ad4fc, 0xdbbff5, 0x9ae8f2, 0xffffff,
            ],
            (Scheme::Spaceduck, false) => [
                0x0f111a, 0xc95a5a, 0x7a8a4a, 0xb08c2e, 0x2a74c9, 0x8a5ac9, 0x2a9ab8, 0x8a8a7a,
                0xb8b8a8, 0xe27878, 0x9ab86a, 0xd8b84a, 0x5a8ad8, 0xa87ae8, 0x4ab8cc, 0x080a10,
            ],
            (Scheme::Laserwave, true) => [
                0x211d33, 0xff6ec7, 0x2ee6a8, 0xffd319, 0x5a8cff, 0xb967ff, 0x2de2e6, 0xe6e6fa,
                0x5a5878, 0xff8ad4, 0x66f2b8, 0xffe87a, 0x7aa8ff, 0xd09aff, 0x66f0f5, 0xffffff,
            ],
            (Scheme::Laserwave, false) => [
                0x211d33, 0xd640a8, 0x1ea86a, 0xc9a812, 0x3a6ad8, 0x8a4fd6, 0x14b8b8, 0x9a8aa3,
                0xcac2d8, 0xff6ec7, 0x4ac882, 0xe8c832, 0x5a8ce8, 0xa87ae8, 0x4ad0d0, 0x141126,
            ],
            (Scheme::Github, true) => [
                0x0d1117, 0xff7b72, 0x3fb950, 0xd29922, 0x58a6ff, 0xbc8cff, 0x39c5cf, 0xb1bac4,
                0x6e7681, 0xffa198, 0x56d364, 0xe3b341, 0x79b8ff, 0xd2a8ff, 0x56d4dd, 0xf0f6fc,
            ],
            (Scheme::Github, false) => [
                0x1f2328, 0xcf222e, 0x116329, 0x9a6700, 0x0969da, 0x8250df, 0x1b7c83, 0x59636e,
                0x848d97, 0xff8182, 0x1a7f37, 0xbf8700, 0x218bff, 0xa475f9, 0x3192aa, 0x1f2328,
            ],
            (Scheme::Material, true) => [
                0x212121, 0xff5370, 0x9ccc65, 0xffcb6b, 0x82aaff, 0xc792ea, 0x89ddff, 0xeeffff,
                0x546e7a, 0xff7a93, 0xbfe08a, 0xffd98f, 0xa8c4ff, 0xdbb5f7, 0xa8e8ff, 0xffffff,
            ],
            (Scheme::Material, false) => [
                0x263238, 0xe53935, 0x43a047, 0xef6c00, 0x1e88e5, 0x8e24aa, 0x00acc1, 0x78909c,
                0xb0bec5, 0xff5252, 0x66bb6a, 0xffa726, 0x42a5f5, 0xab47bc, 0x26c6da, 0x12181c,
            ],
            (Scheme::Vitesse, true) => [
                0x121212, 0xc2574f, 0xa3b86b, 0xd8b36a, 0x7a9ab8, 0xa68ab8, 0x7ab8a0, 0xdbd7d0,
                0x6a675f, 0xd47a72, 0xbccb8a, 0xe8cc8a, 0x9ab8d4, 0xc2a8d4, 0x9ad4bc, 0xf2efe8,
            ],
            (Scheme::Vitesse, false) => [
                0x393a34, 0xb84a42, 0x7a9a3a, 0xb8862e, 0x4a7a9a, 0x8a6a9a, 0x4a9a8a, 0x8a8a82,
                0xbdbbb4, 0xd46a62, 0x9ab85a, 0xd8a83e, 0x6a9ab8, 0xa889b8, 0x6ab8a8, 0x121212,
            ],
            (Scheme::Selenized, true) => [
                0x103c48, 0xfa6e7c, 0xa8e08e, 0xf0c75e, 0x6fb3e0, 0xd88ac8, 0x7fe0d4, 0xd8e8e8,
                0x5a7a80, 0xff8a96, 0xc4f2ae, 0xfcd98a, 0x8acfff, 0xeaaedc, 0xa8f2e8, 0xffffff,
            ],
            (Scheme::Selenized, false) => [
                0x2a3f3f, 0xd64f63, 0x5a9a3a, 0xc9a22e, 0x2a7ab8, 0xb85aa8, 0x2aa8a0, 0x8a9a92,
                0xbcc4b8, 0xfa6e7c, 0x7ab85a, 0xe0bc4a, 0x4a9ad8, 0xd48ac4, 0x4ab8b0, 0x103c48,
            ],
            (Scheme::Modus, true) => [
                0x121212, 0xff8a80, 0x8ee88e, 0xffd700, 0x82b6ff, 0xe0a6ff, 0x6fe0e0, 0xe0e0e0,
                0x808080, 0xffa8a0, 0xaaf2aa, 0xffe082, 0xa8cfff, 0xeec2ff, 0x9af2f2, 0xffffff,
            ],
            (Scheme::Modus, false) => [
                0x000000, 0xa60000, 0x006a00, 0x7a3a00, 0x0031a9, 0x721045, 0x005065, 0x595959,
                0x8c8c8c, 0xc00000, 0x008000, 0x9a5a00, 0x2a5ac9, 0x9a2a75, 0x207a94, 0x000000,
            ],
            (Scheme::Equinox, true) => [
                0x212121, 0xc97b84, 0xa3be8c, 0xd9b87c, 0x81a1c1, 0xb48ead, 0x88c0d0, 0xe0e0e0,
                0x616161, 0xdb9aa0, 0xb8d4a8, 0xe8cc9a, 0x9ab8d4, 0xc9a8c2, 0xa8d4e0, 0xf0f0f0,
            ],
            (Scheme::Equinox, false) => [
                0x212121, 0xa85a62, 0x7a9a5e, 0xb8862e, 0x5a82a8, 0x9a6a94, 0x5a9aad, 0x9a9a9a,
                0xc2c2c2, 0xd17b84, 0xa3be8c, 0xd9b87c, 0x81a1c1, 0xb48ead, 0x88c0d0, 0x141414,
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
            (Scheme::Melange, true) => (0xece0d0, 0x2a251f, 0xe0ad5a, 0x4a4034, 0x211d17, 0xa89a82, 0x3a3428, 0xf7ede0, 0xe0ad5a, 0x3a3428),
            (Scheme::Melange, false) => (0x403828, 0xf2e7d0, 0xb07a24, 0xe0d0ac, 0xe9dcbe, 0x8a7a5c, 0xead9b4, 0x403828, 0xb07a24, 0xd8c8a0),
            (Scheme::Everforest, true) => (0xd3c6aa, 0x2d353b, 0xa7c080, 0x3d484e, 0x232a2e, 0x859289, 0x343f44, 0xd3c6aa, 0x7fbbb3, 0x3d484e),
            (Scheme::Everforest, false) => (0x5c6a72, 0xf4f0d9, 0xdfa000, 0xe6e0bb, 0xefead1, 0x939f91, 0xe9e2c0, 0x40473d, 0x3a94c5, 0xd9d2ae),
            (Scheme::RosePine, true) => (0xe0def4, 0x191724, 0xf6c177, 0x26233a, 0x151220, 0x908caa, 0x2a273f, 0xe0def4, 0x31748f, 0x2a273f),
            (Scheme::RosePine, false) => (0x575279, 0xfaf4ed, 0xea9d34, 0xe9e0ea, 0xf4ece4, 0x797593, 0xefe4e0, 0x575279, 0x286983, 0xddd2c8),
            (Scheme::Railscasts, true) => (0xe6e1dc, 0x2b2b2b, 0xffc66d, 0x4a3b2c, 0x1f1f1f, 0x9c8a76, 0x3d3129, 0xffffff, 0xcc7832, 0x3d3129),
            (Scheme::Railscasts, false) => (0x3b2f26, 0xf5efe6, 0xb07a1e, 0xe3d5bd, 0xeee4d2, 0x8a7a6a, 0xe8dabf, 0x3b2f26, 0x4a7296, 0xd8c8a8),
            (Scheme::Monokai, true) => (0xf8f8f2, 0x272822, 0xfd971f, 0x49483e, 0x1e1f1a, 0x75715e, 0x3e3d32, 0xffffff, 0xf92672, 0x3e3d32),
            (Scheme::Monokai, false) => (0x272822, 0xfaf8f0, 0xd81e5b, 0xe8e2cc, 0xf2edda, 0x7a7668, 0xeae3c8, 0x272822, 0x2a9ab8, 0xd8d0b0),
            (Scheme::Horizon, true) => (0xd5d8da, 0x1c1e26, 0xfab283, 0x363a4a, 0x14161d, 0x8a8f9e, 0x2e3242, 0xffffff, 0xe95678, 0x2e3242),
            (Scheme::Horizon, false) => (0x3b3f4a, 0xfae8dc, 0xd98a2e, 0xecd3c2, 0xf3dcc9, 0x8a7a72, 0xeed9c8, 0x3b3f4a, 0x1e8ab0, 0xdec0a8),
            (Scheme::Ayu, true) => (0xbfbdb6, 0x0b0e14, 0xffb454, 0x1f2430, 0x07090f, 0x757a85, 0x272d3a, 0xf3f4f5, 0x59c2ff, 0x272d3a),
            (Scheme::Ayu, false) => (0x5c6773, 0xfafafa, 0xf2b25c, 0xe3e8f0, 0xf0f0f0, 0x9a9aa3, 0xe8ecf3, 0x0b0e14, 0x399ee6, 0xd8dde3),
            (Scheme::Tomorrow, true) => (0xc5c8c6, 0x1d1f21, 0xf0c674, 0x373b41, 0x141617, 0x969896, 0x2d3139, 0xffffff, 0x81a2be, 0x373b41),
            (Scheme::Tomorrow, false) => (0x4d4d4c, 0xffffff, 0xeab700, 0xd9d9d9, 0xf0f0f0, 0x8e908c, 0xe2e2e2, 0x1d1f21, 0x4271ae, 0xc8c8c8),
            (Scheme::Nightfox, true) => (0xcdd9e5, 0x192226, 0xe8a882, 0x2d3a44, 0x121a1e, 0x8fa3b5, 0x25333c, 0xffffff, 0x6693bf, 0x25333c),
            (Scheme::Nightfox, false) => (0x37302f, 0xfaf4ed, 0xde6b74, 0xe8dcc8, 0xf2ead9, 0x8a8078, 0xeee2cc, 0x37302f, 0x3a6a9a, 0xd8cbb2),
            (Scheme::Cobalt2, true) => (0xffffff, 0x193549, 0xff9d00, 0x24506b, 0x122836, 0x8ab6cc, 0x1d4258, 0xffffff, 0x0aa3ff, 0x1d4258),
            (Scheme::Cobalt2, false) => (0x193549, 0xeaf4fa, 0xff9d00, 0xcfe0ec, 0xdcecf5, 0x6a8a9a, 0xdbeaf8, 0x193549, 0x0878cc, 0xbcd4e4),
            (Scheme::Synthwave, true) => (0xf8f8f2, 0x26212e, 0xff7eb6, 0x3d3350, 0x1b1822, 0xa89bc8, 0x332a42, 0xffffff, 0x2de2e6, 0x332a42),
            (Scheme::Synthwave, false) => (0x26212e, 0xfdf2f8, 0xd65fa8, 0xf3d3e8, 0xf8e2ef, 0x8a7a8a, 0xf5dcee, 0x26212e, 0x3a6ad8, 0xe8c4da),
            (Scheme::ShadesOfPurple, true) => (0xf5f5fa, 0x2d2b55, 0xffd985, 0x454374, 0x222040, 0x9a98c8, 0x3d3b63, 0xffffff, 0xe18aff, 0x3d3b63),
            (Scheme::ShadesOfPurple, false) => (0x2d2b55, 0xf0eeff, 0xb84fd6, 0xd8d4f5, 0xe4defa, 0x8a88a8, 0xe2dcf8, 0x2d2b55, 0x2a9ac9, 0xc8c2e8),
            (Scheme::Oceanic, true) => (0xcdd3de, 0x1b2b34, 0xfac863, 0x33424e, 0x141f26, 0x8a9ba8, 0x2a3842, 0xffffff, 0x6699cc, 0x2a3842),
            (Scheme::Oceanic, false) => (0x1b2b34, 0xeaf3f5, 0xc79a2e, 0xcfe0e6, 0xdcebee, 0x6f7f88, 0xd8e6ec, 0x1b2b34, 0x3a74a8, 0xbcd2da),
            (Scheme::Palenight, true) => (0xa6accd, 0x292d3e, 0xffcb6b, 0x3a3f5c, 0x1e212e, 0x676e95, 0x32374e, 0xffffff, 0x82aaff, 0x32374e),
            (Scheme::Palenight, false) => (0x292d3e, 0xfafaff, 0xe09c1e, 0xdcdcf2, 0xececf6, 0x7a7fa3, 0xe6e6f5, 0x292d3e, 0x4a7ad8, 0xc4c4e0),
            (Scheme::NightOwl, true) => (0xd6deeb, 0x011627, 0xffa657, 0x243b54, 0x010d1a, 0x7a9ab8, 0x1a324a, 0xffffff, 0x82aaff, 0x1a324a),
            (Scheme::NightOwl, false) => (0x403f55, 0xfafafa, 0xe09c2e, 0xdfe6f2, 0xf0f0f6, 0x8a8aa3, 0xe6ecf6, 0x011627, 0x3a74c9, 0xc8d2e8),
            (Scheme::Moonlight, true) => (0xdbeafe, 0x0f1b2d, 0xffce54, 0x24344d, 0x0a1220, 0x8aa0c0, 0x1e2d45, 0xffffff, 0x6ab0ff, 0x1e2d45),
            (Scheme::Moonlight, false) => (0x0f1b2d, 0xeef3fa, 0xc79a2e, 0xd2dfef, 0xdfe9f6, 0x7a8aa3, 0xdce8f7, 0x0f1b2d, 0x3a7ad8, 0xb8cce4),
            (Scheme::Andromeda, true) => (0xe6e6e6, 0x23222f, 0xff9e64, 0x3c3a52, 0x181720, 0x9a9ab8, 0x333148, 0xffffff, 0x6acbff, 0x333148),
            (Scheme::Andromeda, false) => (0x23222f, 0xf5f3fa, 0xd99a2e, 0xdfdcf2, 0xe9e5f4, 0x8a8aa3, 0xe6e0f5, 0x23222f, 0x2a9ac9, 0xc4bedd),
            (Scheme::Poimandres, true) => (0xe2e8f0, 0x0b1120, 0x5eead4, 0x1e2c44, 0x070c16, 0x8a9ab8, 0x182238, 0xffffff, 0x6ac8ff, 0x182238),
            (Scheme::Poimandres, false) => (0x0b1120, 0xeff6f9, 0xd99a2e, 0xd4e4ec, 0xdcebf2, 0x7a8a9a, 0xd8e8f2, 0x0b1120, 0x2a8ac9, 0xb4ccde),
            (Scheme::Vesper, true) => (0xe8e8e8, 0x0b0b0b, 0xffc53d, 0x2a2a24, 0x050505, 0x8a8a7a, 0x22221c, 0xffffff, 0xffc53d, 0x22221c),
            (Scheme::Vesper, false) => (0x1a1a1a, 0xf5f3ec, 0xd9a812, 0xe6ddc4, 0xeae4d2, 0x8a877c, 0xe8dfca, 0x1a1a1a, 0x4a6a8a, 0xd4cbb2),
            (Scheme::Cyberdream, true) => (0xe7e7ef, 0x16181d, 0x5effa8, 0x2a3040, 0x101216, 0x8a93a8, 0x232836, 0xffffff, 0x5ea4ff, 0x232836),
            (Scheme::Cyberdream, false) => (0x16181d, 0xf4f4f8, 0xc9a812, 0xdcd8ee, 0xe6e6f0, 0x8a8aa3, 0xe2def2, 0x16181d, 0x2a7ad8, 0xc4c2dc),
            (Scheme::Bluloco, true) => (0xc0c5ce, 0x20242b, 0xf2c14e, 0x323a44, 0x16191f, 0x8a94a8, 0x2b333e, 0xffffff, 0x368ff9, 0x2b333e),
            (Scheme::Bluloco, false) => (0x282c34, 0xfafafa, 0xd99000, 0xe2e8f2, 0xf0f2f6, 0x8a94a3, 0xe8ecf5, 0x10131a, 0x2a74d8, 0xc8d2e0),
            (Scheme::Winter, true) => (0xe6f1ff, 0x0c1622, 0xffd97a, 0x1e324a, 0x08101a, 0x8aa8c2, 0x182a40, 0xffffff, 0x5ccfe6, 0x182a40),
            (Scheme::Winter, false) => (0x2b3a4a, 0xfafafa, 0xc98a2e, 0xdce8f2, 0xf0f4fa, 0x8a9aa8, 0xe4eef8, 0x0c1622, 0x2a7ad8, 0xc2d4e4),
            (Scheme::Spaceduck, true) => (0xecf0c1, 0x0f111a, 0xebcb8b, 0x1f3a44, 0x090b11, 0x8a93b8, 0x1a2b36, 0xffffff, 0x7abff8, 0x1a2b36),
            (Scheme::Spaceduck, false) => (0x0f111a, 0xedebe6, 0xb08c2e, 0xd8dccd, 0xe0ded4, 0x8a8a7a, 0xdcdcc8, 0x0f111a, 0x2a74c9, 0xc2c2b2),
            (Scheme::Laserwave, true) => (0xe6e6fa, 0x211d33, 0xffd319, 0x3a3552, 0x171423, 0xa8a8c8, 0x302a45, 0xffffff, 0xb967ff, 0x302a45),
            (Scheme::Laserwave, false) => (0x211d33, 0xfdf0fa, 0xc9a812, 0xf0d8f2, 0xf6e2f5, 0x9a8aa3, 0xf2def5, 0x211d33, 0x3a6ad8, 0xdcc4ea),
            (Scheme::Github, true) => (0xe6edf3, 0x0d1117, 0xd29922, 0x1c2a44, 0x010409, 0x8b949e, 0x161b22, 0xf0f6fc, 0x58a6ff, 0x21262d),
            (Scheme::Github, false) => (0x1f2328, 0xffffff, 0xbf8700, 0xddf4ff, 0xf6f8fa, 0x59636e, 0xeaeef2, 0x1f2328, 0x0969da, 0xd1d9e0),
            (Scheme::Material, true) => (0xeeffff, 0x212121, 0xffcb6b, 0x37474f, 0x141414, 0x90a4ae, 0x2c3a42, 0xffffff, 0x82aaff, 0x2c3a42),
            (Scheme::Material, false) => (0x263238, 0xfafafa, 0xef6c00, 0xdcedf8, 0xf0f2f5, 0x78909c, 0xe6ecf2, 0x12181c, 0x1e88e5, 0xc4d2dc),
            (Scheme::Vitesse, true) => (0xdbd7d0, 0x121212, 0xd8b36a, 0x2a2824, 0x0a0a0a, 0x8a867e, 0x23211e, 0xf2efe8, 0x7a9ab8, 0x23211e),
            (Scheme::Vitesse, false) => (0x393a34, 0xffffff, 0xb8862e, 0xe8e4da, 0xf4f2ee, 0x8a8a82, 0xeae7e0, 0x121212, 0x4a7a9a, 0xd8d4ca),
            (Scheme::Selenized, true) => (0xd8e8e8, 0x103c48, 0xf0c75e, 0x1d5462, 0x0a2c34, 0x8aa8a8, 0x184653, 0xffffff, 0x6fb3e0, 0x184653),
            (Scheme::Selenized, false) => (0x2a3f3f, 0xf4f4ec, 0xc9a22e, 0xd8e4d2, 0xe8eae0, 0x8a9a92, 0xe0e6d5, 0x103c48, 0x2a7ab8, 0xc4cec0),
            (Scheme::Modus, true) => (0xe0e0e0, 0x121212, 0xffd700, 0x2e2e2e, 0x050505, 0xa0a0a0, 0x242424, 0xffffff, 0x82b6ff, 0x242424),
            (Scheme::Modus, false) => (0x000000, 0xffffff, 0x7a3a00, 0xe8e8e8, 0xf2f2f2, 0x595959, 0xe6e6e6, 0x000000, 0x0031a9, 0xc8c8c8),
            (Scheme::Equinox, true) => (0xe0e0e0, 0x212121, 0xd9b87c, 0x373737, 0x141414, 0x9a9a9a, 0x2e2e2e, 0xf0f0f0, 0x81a1c1, 0x2e2e2e),
            (Scheme::Equinox, false) => (0x212121, 0xfafafa, 0xb8862e, 0xe2e2e2, 0xf0f0f0, 0x9a9a9a, 0xe6e6e6, 0x141414, 0x5a82a8, 0xcacaca),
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
