//! Terminal state model: cell grid, VT parsing, scrollback. No I/O here.

use std::collections::{HashMap, VecDeque};
use unicode_width::UnicodeWidthChar;
use vte::{Params, Perform};

// Cell layout: 24 bytes (6 x u32). Low 21 bits of ch_attrs hold the codepoint, upper bits attrs.
pub const CH_MASK: u32 = 0x1F_FFFF;
pub const A_BOLD: u32 = 1 << 21;
pub const A_DIM: u32 = 1 << 22;
pub const A_ITALIC: u32 = 1 << 23;
pub const A_UNDERLINE: u32 = 1 << 24;
pub const UL_STYLE_SHIFT: u32 = 26;
pub const UL_STYLE_MASK: u32 = 0x3C00_0000;
/// Overline decoration flag in Cell.ul_color (SGR 53/55).
pub const UL_OVERLINE: u32 = 1 << 24;
/// DECSCA protected-cell flag in Cell.ul_color.
pub const UL_PROTECTED: u32 = 1 << 25;
pub const UL_FLAG_MASK: u32 = UL_OVERLINE | UL_PROTECTED;
pub const A_BLINK: u32 = 1 << 25;
pub const A_REVERSE: u32 = 1 << 26;
pub const A_HIDDEN: u32 = 1 << 27;
pub const A_STRIKE: u32 = 1 << 28;
pub const A_WIDE: u32 = 1 << 29; // leading half of wide char
pub const A_WIDECONT: u32 = 1 << 30; // continuation cell
pub const A_WRAPPED: u32 = 1 << 31; // last cell of a soft-wrapped row
/// Sentinel stored in Cell.cluster marking reflow padding (non-content).
pub const PAD_CLUSTER: u32 = 1 << 31;

/// OSC 22 mouse pointer shape advertised by the terminal application.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum PointerShape {
    #[default]
    Default,
    Text,
    Pointer,
    Crosshair,
    Wait,
    Progress,
    Help,
    Move,
    NotAllowed,
    Grab,
    Grabbing,
    VerticalText,
    Cell,
    ContextMenu,
    ZoomIn,
    ZoomOut,
    EwResize,
    NsResize,
    NwseResize,
    NeswResize,
    AllScroll,
}

impl PointerShape {
    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "default" | "normal" | "left_ptr" | "arrow" => Some(Self::Default),
            "text" | "ibeam" | "xterm" => Some(Self::Text),
            "pointer" | "hand" | "hand1" | "hand2" | "pointing_hand" => Some(Self::Pointer),
            "crosshair" | "cross" | "tcross" => Some(Self::Crosshair),
            "wait" | "watch" => Some(Self::Wait),
            "progress" | "left_ptr_watch" => Some(Self::Progress),
            "help" | "question_arrow" => Some(Self::Help),
            "move" | "fleur" => Some(Self::Move),
            "not-allowed" | "no-drop" | "crossed_circle" | "forbidden" => Some(Self::NotAllowed),
            "grab" | "openhand" => Some(Self::Grab),
            "grabbing" | "closedhand" => Some(Self::Grabbing),
            "vertical-text" | "vertical_text" => Some(Self::VerticalText),
            "cell" | "plus" => Some(Self::Cell),
            "context-menu" => Some(Self::ContextMenu),
            "zoom-in" | "zoom_in" => Some(Self::ZoomIn),
            "zoom-out" | "zoom_out" => Some(Self::ZoomOut),
            "ew-resize" | "col-resize" | "sb_h_double_arrow" | "size_hor" => Some(Self::EwResize),
            "ns-resize" | "row-resize" | "sb_v_double_arrow" | "size_ver" => Some(Self::NsResize),
            "nwse-resize" | "top_left_corner" | "size_fdiag" => Some(Self::NwseResize),
            "nesw-resize" | "top_right_corner" | "size_bdiag" => Some(Self::NeswResize),
            "all-scroll" | "size_all" => Some(Self::AllScroll),
            _ => None,
        }
    }
}

fn default_tabstops(cols: usize) -> Vec<bool> {
    (0..cols).map(|x| x > 0 && x % 8 == 0).collect()
}

fn resize_tabstops(stops: &mut Vec<bool>, cols: usize) {
    if cols < stops.len() {
        stops.truncate(cols);
    }
    for x in stops.len()..cols {
        stops.push(x > 0 && x % 8 == 0);
    }
}

fn next_tabstop(stops: &[bool], start: usize, cols: usize) -> usize {
    let last = cols.saturating_sub(1);
    if start >= cols {
        return last;
    }
    (start..cols)
        .find(|&i| stops.get(i).copied().unwrap_or(false))
        .unwrap_or(last)
}

fn prev_tabstop(stops: &[bool], from: usize) -> usize {
    if stops.is_empty() {
        return 0;
    }
    let mut i = from.min(stops.len() - 1);
    loop {
        if stops[i] {
            return i;
        }
        if i == 0 {
            return 0;
        }
        i -= 1;
    }
}

fn pval(slices: &[&[u16]], idx: usize, def: usize) -> usize {
    match slices.get(idx) {
        Some(sl) => {
            let v = sl.first().copied().unwrap_or(0) as usize;
            if v == 0 { def } else { v }
        }
        None => def,
    }
}

fn rect_bounds(
    rows: usize,
    cols: usize,
    top: usize,
    left: usize,
    bottom: usize,
    right: usize,
) -> Option<(usize, usize, usize, usize)> {
    if rows == 0 || cols == 0 {
        return None;
    }
    let t = top.clamp(1, rows) - 1;
    let l = left.clamp(1, cols) - 1;
    let b = bottom.clamp(1, rows) - 1;
    let r = right.clamp(1, cols) - 1;
    if t > b || l > r { None } else { Some((t, l, b, r)) }
}

fn erase_cell_selective(s: &mut Screen, y: usize, x: usize, bg: u32) {
    let cols = s.cols;
    let i = y * cols + x;
    let cell = s.cells[i];
    let protected = cell.ul_color & UL_PROTECTED != 0
        || (cell.is_widecont() && x > 0 && s.cells[i - 1].ul_color & UL_PROTECTED != 0)
        || (cell.is_wide() && x + 1 < cols && s.cells[i + 1].ul_color & UL_PROTECTED != 0);
    if !protected {
        s.cells[i] = Cell::blank(bg);
    }
}

fn translate_charset(cs: u8, c: char) -> char {
    match cs {
        1 => match c {
            '_' => ' ',
            '`' => '◆',
            'a' => '▒',
            'b' => '␉',
            'c' => '␌',
            'd' => '␍',
            'e' => '␊',
            'f' => '°',
            'g' => '±',
            'h' => '␤',
            'i' => '␋',
            'j' => '┘',
            'k' => '┐',
            'l' => '┌',
            'm' => '└',
            'n' => '┼',
            'o' => '⎺',
            'p' => '⎻',
            'q' => '─',
            'r' => '⎼',
            's' => '⎽',
            't' => '├',
            'u' => '┤',
            'v' => '┴',
            'w' => '┬',
            'x' => '│',
            'y' => '≤',
            'z' => '≥',
            '{' => 'π',
            '|' => '≠',
            '}' => '£',
            '~' => '·',
            _ => c,
        },
        2 if c == '#' => '£',
        _ => c,
    }
}

pub const C_DEFAULT: u32 = 0;
pub const C_INDEXED: u32 = 1 << 30;
pub const C_RGB: u32 = 2 << 30;
pub const C_KIND_MASK: u32 = 3 << 30;

#[inline]
pub fn color_indexed(i: u8) -> u32 {
    C_INDEXED | i as u32
}

#[inline]
pub fn color_rgb(r: u8, g: u8, b: u8) -> u32 {
    C_RGB | ((r as u32) << 16) | ((g as u32) << 8) | b as u32
}

/// Numeric value used by kitty unicode placeholders for foreground/underline colors.
#[inline]
pub fn placeholder_color_id(c: u32) -> u32 {
    match c & C_KIND_MASK {
        C_RGB => c & 0x00ff_ffff,
        C_INDEXED => c & 0x00ff_ffff,
        _ => 0,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Cell {
    pub ch_attrs: u32,
    pub fg: u32,
    pub bg: u32,
    pub link: u32,
    pub cluster: u32,
    pub ul_color: u32,
}

impl Cell {
    #[inline]
    pub fn blank(bg: u32) -> Self {
        Cell { ch_attrs: b' ' as u32, fg: C_DEFAULT, bg, link: 0, cluster: 0, ul_color: 0 }
    }
    #[inline]
    pub fn ch(&self) -> char {
        char::from_u32(self.ch_attrs & CH_MASK).unwrap_or(' ')
    }
    #[inline]
    pub fn attrs(&self) -> u32 {
        self.ch_attrs & !CH_MASK
    }
    #[inline]
    pub fn is_wide(&self) -> bool {
        self.ch_attrs & A_WIDE != 0
    }
    #[inline]
    pub fn is_widecont(&self) -> bool {
        self.ch_attrs & A_WIDECONT != 0
    }
    #[inline]
    pub fn is_wrapped(&self) -> bool {
        self.ch_attrs & A_WRAPPED != 0
    }
    #[inline]
    pub fn is_pad(&self) -> bool {
        self.cluster == PAD_CLUSTER
    }
    #[inline]
    pub fn pad(bg: u32) -> Self {
        Cell { ch_attrs: b' ' as u32, fg: C_DEFAULT, bg, link: 0, cluster: PAD_CLUSTER, ul_color: 0 }
    }
}

#[derive(Clone)]
struct SavedCursor {
    cx: usize,
    cy: usize,
    fg: u32,
    bg: u32,
    attrs: u32,
    origin: bool,
    wrap_pending: bool,
    charsets: [u8; 4],
    gl: u8,
}

#[derive(Clone)]
pub struct Screen {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<Cell>,
    pub cx: usize,
    pub cy: usize,
    pub wrap_pending: bool,
    pub scroll_top: usize,
    pub scroll_bottom: usize,
    pub origin: bool,
    pub insert: bool,
    pub autowrap: bool,
    pub margin_left: usize,
    pub margin_right: usize,
    saved: Option<SavedCursor>,
}

impl Screen {
    fn new(cols: usize, rows: usize, bg: u32) -> Self {
        Screen {
            cols,
            rows,
            cells: vec![Cell::blank(bg); cols * rows],
            cx: 0,
            cy: 0,
            wrap_pending: false,
            scroll_top: 0,
            scroll_bottom: rows.saturating_sub(1),
            origin: false,
            insert: false,
            autowrap: true,
            margin_left: 0,
            margin_right: cols.saturating_sub(1),
            saved: None,
        }
    }
    #[inline]
    fn idx(&self, x: usize, y: usize) -> usize {
        y * self.cols + x
    }
    #[inline]
    pub fn row(&self, y: usize) -> &[Cell] {
        &self.cells[y * self.cols..(y + 1) * self.cols]
    }
    #[cfg(test)]
    fn cell(&self, x: usize, y: usize) -> Cell {
        self.cells[self.idx(x, y)]
    }
    fn clear_row(&mut self, y: usize, bg: u32) {
        let start = y * self.cols;
        let row = &mut self.cells[start..start + self.cols];
        for c in row.iter_mut() {
            *c = Cell::blank(bg);
        }
    }
    /// Repair wide-char lead/continuation pairing after a row mutation.
    fn normalize_row(&mut self, y: usize, bg: u32) {
        let row = y * self.cols;
        let cols = self.cols;
        let mut x = 0;
        while x < cols {
            let i = row + x;
            if self.cells[i].is_wide() {
                if x + 1 < cols && self.cells[i + 1].is_widecont() {
                    x += 2;
                    continue;
                }
                self.cells[i] = Cell::blank(bg);
            } else if self.cells[i].is_widecont() {
                self.cells[i] = Cell::blank(bg);
            }
            x += 1;
        }
    }
    /// Blank the wide partner of the cell at (x, y), if any.
    fn clear_wide_at(&mut self, y: usize, x: usize, bg: u32) {
        if x >= self.cols {
            return;
        }
        let i = y * self.cols + x;
        if self.cells[i].is_wide() && x + 1 < self.cols && self.cells[i + 1].is_widecont() {
            self.cells[i + 1] = Cell::blank(bg);
        } else if self.cells[i].is_widecont() && x > 0 && self.cells[i - 1].is_wide() {
            self.cells[i - 1] = Cell::blank(bg);
        }
    }
}

pub struct Terminal {
    pub main: Screen,
    pub alt: Option<Screen>,
    pub alt_active: bool,
    pub scrollback: VecDeque<Vec<Cell>>,
    pub scrollback_bytes: usize,
    pub scrollback_cap: usize,
    pub fg: u32,
    pub bg: u32,
    pub attrs: u32,
    pub cursor_visible: bool,
    /// DECSCUSR style value 0..=6.
    pub cursor_style: u8,
    pub kitty_flags: u32,
    pub kitty_stack: Vec<u32>,
    pub mouse_utf8: bool,
    pub mouse_urxvt: bool,
    pub mouse_pixels: bool,
    pub sync_output: bool,
    pub cwd: Option<String>,
    pub query_fg: u32,
    pub query_bg: u32,
    pub theme_fg: u32,
    pub theme_bg: u32,
    pub cell_w_px: u16,
    pub cell_h_px: u16,
    /// Precomputed default fg/bg last sent by the renderer (for OSC queries).
    pub fg_explicit: bool,
    pub bg_explicit: bool,
    pub cursor_override: Option<u32>,
    pub palette_override: [Option<u32>; 256],
    pub scrollback_evicted: usize,
    pub bracketed_paste: bool,
    pub app_cursor: bool,
    pub app_keypad: bool,
    /// LNM (ANSI mode 20): Enter sends CR LF / newline instead of CR.
    pub newline_mode: bool,
    /// DECBKM (?67): Backspace sends BS (0x08) instead of DEL (0x7f).
    pub backspace_bs: bool,
    /// OSC 22 pointer shape requested by the application.
    pub pointer_shape: PointerShape,
    /// DECSCNM (?5): swap default foreground and background.
    pub reverse_video: bool,
    /// Reverse wraparound (?45): BS at left margin wraps to previous line.
    pub reverse_wrap: bool,
    /// Alternate-screen wheel scrolling (?1007): wheel sends cursor keys.
    pub alternate_scroll: bool,
    /// DECLRMM (?69): enable left/right margins.
    left_right_margin: bool,
    /// G0..G3 character set designations: 0 ASCII, 1 DEC special graphics, 2 UK.
    charsets: [u8; 4],
    gl: u8,
    single_shift: Option<u8>,
    /// iTerm2 SetUserVar key/value pairs.
    pub user_vars: Vec<(String, String)>,
    /// iTerm2 SetBadgeFormat value.
    pub badge_format: Option<String>,
    title_stack: Vec<String>,
    saved_modes: Vec<(u16, bool)>,
    tabstops: Vec<bool>,
    overline: bool,
    protected: bool,
    /// Mouse reporting modes: bit 0 = 1000 (press/release), bit 1 = 1002 (button-motion),
    /// bit 2 = 1003 (any-motion).
    pub mouse_mode: u8,
    pub mouse_sgr: bool,
    pub title: String,
    pub replies: Vec<u8>,
    pub bell: bool,
    /// Pending OSC 52 clipboard writes: (target, bytes). 'p' = primary, else clipboard.
    pub clipboard_writes: Vec<(char, Vec<u8>)>,
    /// Pending OSC 52 clipboard queries.
    pub clipboard_queries: Vec<char>,
    /// OSC 9 / OSC 777 desktop notifications: (title, body).
    pub notifications: Vec<(String, String)>,
    /// OSC 133 prompt marks (absolute history line indices).
    pub prompt_marks: Vec<PromptMark>,
    pub marks: Vec<usize>,
    pub progress: Option<(u8, u8)>,
    underline_style: u8,
    prompt_cmd_start: Option<(usize, usize)>,
    prompt_aid: Option<u32>,
    last_cmdline: Option<String>,
    pub focus_report: bool,
    pub blink_enabled: bool,
    /// xterm modifyOtherKeys level (0 = off, 1/2 enabled).
    pub modify_other_keys: u8,
    /// OSC 8 hyperlink table (1-based ids stored in Cell.link).
    pub link_uris: Vec<String>,
    current_link: u32,
    link_gc_at: usize,
    /// Grapheme cluster strings referenced by Cell.cluster (1-based).
    pub clusters: Vec<String>,
    cluster_index: HashMap<String, u32>,
    cluster_gc_at: usize,
    /// vesper graphics protocol: placed images and decoded PNG payloads.
    pub images: Vec<ImagePlacement>,
    pub image_data: Vec<Vec<u8>>,
    pub image_next_id: u32,
    pub image_ids: HashMap<u32, u32>,
    pub image_numbers: HashMap<u32, u32>,
    pub image_anims: HashMap<u32, KittyAnim>,
    pub image_root_transient: HashMap<u32, bool>,
    pub image_virtual_dims: HashMap<(u32, u32), (usize, usize)>,
    pub ul_color: u32,
    pending_prefix: String,
    pub image_revision: u64,
    pub anim_now_ms: u64,
    kitty_pending: Option<KittyUpload>,
    dcs_kind: u8,
    graphics_capture: Vec<u8>,
    apc_sixel: Vec<u8>,
    pending_esc: bool,
    last_printed: Option<Cell>,
}

#[derive(Clone, Debug)]
pub struct ImagePlacement {
    pub id: u32,
    pub placement_id: u32,
    pub data_id: u32,
    pub line: usize,
    pub col: usize,
    pub cell_w: usize,
    pub cell_h: usize,
    pub z: i32,
    pub src_x: usize,
    pub src_y: usize,
    pub src_w: usize,
    pub src_h: usize,
    pub parent_id: u32,
    pub parent_placement_id: u32,
    pub rel_h: i32,
    pub rel_v: i32,
}

#[derive(Clone, Debug)]
pub struct KittyAnim {
    /// All frames as PNG buffers; frame 0 mirrors the root image data.
    pub frames: Vec<Vec<u8>>,
    /// Per-frame display gap in ms (<= 0 means gapless).
    pub gaps: Vec<i64>,
    pub current: usize,
    pub playing: bool,
    /// 2 = loading mode (stop at last frame), 3 = loop mode.
    pub mode: u8,
    /// Remaining full loops; None = infinite.
    pub loops_left: Option<u32>,
    pub start_ms: u64,
    pub transient: Vec<bool>,
}

struct KittyUpload {
    ctrl: String,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy)]
struct KittyCtrl {
    action: char,
    id: u32,
    image_number: u32,
    placement_id: u32,
    parent_id: u32,
    parent_placement_id: u32,
    rel_h: i32,
    rel_v: i32,
    cols: usize,
    rows: usize,
    z: i32,
    fmt: u32,
    width: usize,
    height: usize,
    src_x: usize,
    src_y: usize,
    src_w: usize,
    src_h: usize,
    delete: char,
    gap: i64,
    replace: bool,
    bg_color: u32,
    medium: char,
    payload_size: usize,
    payload_offset: usize,
    feature: char,
    unicode_query: bool,
    transient: bool,
    quiet: u8,
}

impl KittyCtrl {
    fn parse(ctrl: &str) -> Self {
        let mut c = KittyCtrl {
            action: 'T',
            id: 0,
            image_number: 0,
            placement_id: 0,
            parent_id: 0,
            parent_placement_id: 0,
            rel_h: 0,
            rel_v: 0,
            cols: 0,
            rows: 0,
            z: 0,
            fmt: 100,
            width: 0,
            height: 0,
            src_x: 0,
            src_y: 0,
            src_w: 0,
            src_h: 0,
            delete: 'a',
            gap: 0,
            replace: false,
            bg_color: 0,
            medium: 'd',
            payload_size: 0,
            payload_offset: 0,
            feature: '\0',
            unicode_query: false,
            transient: false,
            quiet: 0,
        };
        for kv in ctrl.split(',') {
            let Some((k, v)) = kv.split_once('=') else { continue };
            match k {
                "a" => c.action = v.chars().next().unwrap_or('T'),
                "i" => c.id = v.parse().unwrap_or(0),
                "I" => c.image_number = v.parse().unwrap_or(0),
                "p" => c.placement_id = v.parse().unwrap_or(0),
                "P" => c.parent_id = v.parse().unwrap_or(0),
                "Q" => c.parent_placement_id = v.parse().unwrap_or(0),
                "H" => c.rel_h = v.parse().unwrap_or(0),
                "V" => c.rel_v = v.parse().unwrap_or(0),
                "c" => c.cols = v.parse().unwrap_or(0),
                "r" => c.rows = v.parse().unwrap_or(0),
                "z" => {
                    let g: i64 = v.parse().unwrap_or(0);
                    c.gap = g;
                    c.z = g.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
                }
                "f" => c.fmt = v.parse().unwrap_or(100),
                "s" => c.width = v.parse().unwrap_or(0),
                "v" => c.height = v.parse().unwrap_or(0),
                "x" => c.src_x = v.parse().unwrap_or(0),
                "y" => c.src_y = v.parse().unwrap_or(0),
                "w" => c.src_w = v.parse().unwrap_or(0),
                "h" => c.src_h = v.parse().unwrap_or(0),
                "d" => c.delete = v.chars().next().unwrap_or('a'),
                "X" => c.replace = v == "1",
                "Y" => c.bg_color = v.parse().or_else(|_| u32::from_str_radix(v.trim_start_matches("0x"), 16)).unwrap_or(0),
                "t" => c.medium = v.chars().next().unwrap_or('d'),
                "S" => c.payload_size = v.parse().unwrap_or(0),
                "O" => c.payload_offset = v.parse().unwrap_or(0),
                "e" => c.feature = v.chars().next().unwrap_or('\0'),
                "U" => c.unicode_query = v == "1",
                "N" => c.transient = v == "1",
                "q" => c.quiet = v.parse().unwrap_or(0),
                _ => {}
            }
        }
        c
    }
}

const KITTY_ROWCOL_DIACRITICS: &[u32] = &[
    0x0305, 0x030D, 0x030E, 0x0310, 0x0312, 0x033D, 0x033E, 0x033F, 0x0346, 0x034A, 0x034B, 0x034C, 0x0350, 0x0351, 0x0352, 0x0357,
    0x035B, 0x0363, 0x0364, 0x0365, 0x0366, 0x0367, 0x0368, 0x0369, 0x036A, 0x036B, 0x036C, 0x036D, 0x036E, 0x036F, 0x0483, 0x0484,
    0x0485, 0x0486, 0x0487, 0x0592, 0x0593, 0x0594, 0x0595, 0x0597, 0x0598, 0x0599, 0x059C, 0x059D, 0x059E, 0x059F, 0x05A0, 0x05A1,
    0x05A8, 0x05A9, 0x05AB, 0x05AC, 0x05AF, 0x05C4, 0x0610, 0x0611, 0x0612, 0x0613, 0x0614, 0x0615, 0x0616, 0x0617, 0x0657, 0x0658,
    0x0659, 0x065A, 0x065B, 0x065D, 0x065E, 0x06D6, 0x06D7, 0x06D8, 0x06D9, 0x06DA, 0x06DB, 0x06DC, 0x06DF, 0x06E0, 0x06E1, 0x06E2,
    0x06E4, 0x06E7, 0x06E8, 0x06EB, 0x06EC, 0x0730, 0x0732, 0x0733, 0x0735, 0x0736, 0x073A, 0x073D, 0x073F, 0x0740, 0x0741, 0x0743,
    0x0745, 0x0747, 0x0749, 0x074A, 0x07EB, 0x07EC, 0x07ED, 0x07EE, 0x07EF, 0x07F0, 0x07F1, 0x07F3, 0x0816, 0x0817, 0x0818, 0x0819,
    0x081B, 0x081C, 0x081D, 0x081E, 0x081F, 0x0820, 0x0821, 0x0822, 0x0823, 0x0825, 0x0826, 0x0827, 0x0829, 0x082A, 0x082B, 0x082C,
    0x082D, 0x0951, 0x0953, 0x0954, 0x0F82, 0x0F83, 0x0F86, 0x0F87, 0x135D, 0x135E, 0x135F, 0x17DD, 0x193A, 0x1A17, 0x1A75, 0x1A76,
    0x1A77, 0x1A78, 0x1A79, 0x1A7A, 0x1A7B, 0x1A7C, 0x1B6B, 0x1B6D, 0x1B6E, 0x1B6F, 0x1B70, 0x1B71, 0x1B72, 0x1B73, 0x1CD0, 0x1CD1,
    0x1CD2, 0x1CDA, 0x1CDB, 0x1CE0, 0x1DC0, 0x1DC1, 0x1DC3, 0x1DC4, 0x1DC5, 0x1DC6, 0x1DC7, 0x1DC8, 0x1DC9, 0x1DCB, 0x1DCC, 0x1DD1,
    0x1DD2, 0x1DD3, 0x1DD4, 0x1DD5, 0x1DD6, 0x1DD7, 0x1DD8, 0x1DD9, 0x1DDA, 0x1DDB, 0x1DDC, 0x1DDD, 0x1DDE, 0x1DDF, 0x1DE0, 0x1DE1,
    0x1DE2, 0x1DE3, 0x1DE4, 0x1DE5, 0x1DE6, 0x1DFE, 0x20D0, 0x20D1, 0x20D4, 0x20D5, 0x20D6, 0x20D7, 0x20DB, 0x20DC, 0x20E1, 0x20E7,
    0x20E9, 0x20F0, 0x2CEF, 0x2CF0, 0x2CF1, 0x2DE0, 0x2DE1, 0x2DE2, 0x2DE3, 0x2DE4, 0x2DE5, 0x2DE6, 0x2DE7, 0x2DE8, 0x2DE9, 0x2DEA,
    0x2DEB, 0x2DEC, 0x2DED, 0x2DEE, 0x2DEF, 0x2DF0, 0x2DF1, 0x2DF2, 0x2DF3, 0x2DF4, 0x2DF5, 0x2DF6, 0x2DF7, 0x2DF8, 0x2DF9, 0x2DFA,
    0x2DFB, 0x2DFC, 0x2DFD, 0x2DFE, 0x2DFF, 0xA66F, 0xA67C, 0xA67D, 0xA6F0, 0xA6F1, 0xA8E0, 0xA8E1, 0xA8E2, 0xA8E3, 0xA8E4, 0xA8E5,
    0xA8E6, 0xA8E7, 0xA8E8, 0xA8E9, 0xA8EA, 0xA8EB, 0xA8EC, 0xA8ED, 0xA8EE, 0xA8EF, 0xA8F0, 0xA8F1, 0xAAB0, 0xAAB2, 0xAAB3, 0xAAB7,
    0xAAB8, 0xAABE, 0xAABF, 0xAAC1, 0xFE20, 0xFE21, 0xFE22, 0xFE23, 0xFE24, 0xFE25, 0xFE26, 0x10A0F, 0x10A38, 0x1D185, 0x1D186, 0x1D187,
    0x1D188, 0x1D189, 0x1D1AA, 0x1D1AB, 0x1D1AC, 0x1D1AD, 0x1D242, 0x1D243, 0x1D244,
];

#[derive(Clone, Debug)]
pub struct PromptMark {
    pub line: usize,
    pub kind: char,
    pub exit_code: Option<i32>,
    pub cmdline: Option<String>,
    pub aid: Option<u32>,
    pub cwd: Option<String>,
    pub user: Option<String>,
    pub host: Option<String>,
    pub ts_ms: u64,
}

/// Grouped prompt/command block assembled from OSC 133 A/B/C/D marks.
#[derive(Clone, Debug, Default)]
pub struct PromptEntry {
    pub prompt_line: usize,
    pub command_line: Option<usize>,
    pub output_line: Option<usize>,
    pub end_line: Option<usize>,
    pub exit_code: Option<i32>,
    pub cmdline: Option<String>,
    pub aid: Option<u32>,
    pub cwd: Option<String>,
    pub user: Option<String>,
    pub host: Option<String>,
    pub start_ms: u64,
    pub end_ms: u64,
}

impl PromptEntry {
    pub fn failed(&self) -> bool {
        matches!(self.exit_code, Some(code) if code != 0)
    }
    pub fn duration_ms(&self) -> Option<u64> {
        (self.end_ms >= self.start_ms && self.end_ms > 0).then_some(self.end_ms - self.start_ms)
    }
}

pub fn prompt_entries_from_marks(marks: &[PromptMark]) -> Vec<PromptEntry> {
    let mut out = Vec::new();
    let mut cur: Option<PromptEntry> = None;
    for m in marks {
        match m.kind {
            'A' => {
                if let Some(e) = cur.take() {
                    out.push(e);
                }
                cur = Some(PromptEntry {
                    prompt_line: m.line,
                    cmdline: m.cmdline.clone(),
                    aid: m.aid,
                    cwd: m.cwd.clone(),
                    user: m.user.clone(),
                    host: m.host.clone(),
                    start_ms: m.ts_ms,
                    end_ms: m.ts_ms,
                    ..Default::default()
                });
            }
            'B' => {
                let e = cur.get_or_insert_with(|| PromptEntry {
                    prompt_line: m.line,
                    start_ms: m.ts_ms,
                    end_ms: m.ts_ms,
                    ..Default::default()
                });
                e.command_line = Some(m.line);
                if e.aid.is_none() {
                    e.aid = m.aid;
                }
                if e.cwd.is_none() {
                    e.cwd = m.cwd.clone();
                }
                if e.user.is_none() {
                    e.user = m.user.clone();
                }
                if e.host.is_none() {
                    e.host = m.host.clone();
                }
                e.end_ms = e.end_ms.max(m.ts_ms);
            }
            'C' => {
                let e = cur.get_or_insert_with(|| PromptEntry {
                    prompt_line: m.line,
                    start_ms: m.ts_ms,
                    end_ms: m.ts_ms,
                    ..Default::default()
                });
                e.output_line = Some(m.line);
                if m.cmdline.is_some() {
                    e.cmdline = m.cmdline.clone();
                }
                if e.aid.is_none() {
                    e.aid = m.aid;
                }
                if e.cwd.is_none() {
                    e.cwd = m.cwd.clone();
                }
                if e.user.is_none() {
                    e.user = m.user.clone();
                }
                if e.host.is_none() {
                    e.host = m.host.clone();
                }
                e.end_ms = e.end_ms.max(m.ts_ms);
            }
            'D' => {
                let e = cur.get_or_insert_with(|| PromptEntry {
                    prompt_line: m.line,
                    start_ms: m.ts_ms,
                    end_ms: m.ts_ms,
                    ..Default::default()
                });
                e.end_line = Some(m.line);
                e.exit_code = m.exit_code;
                if m.cmdline.is_some() {
                    e.cmdline = m.cmdline.clone();
                }
                if e.aid.is_none() {
                    e.aid = m.aid;
                }
                if e.cwd.is_none() {
                    e.cwd = m.cwd.clone();
                }
                if e.user.is_none() {
                    e.user = m.user.clone();
                }
                if e.host.is_none() {
                    e.host = m.host.clone();
                }
                e.end_ms = m.ts_ms.max(e.end_ms);
                out.push(cur.take().unwrap());
            }
            _ => {}
        }
    }
    if let Some(e) = cur {
        out.push(e);
    }
    out
}

pub fn mark_jump_target(marks: &[usize], view_top: usize, forward: bool) -> Option<usize> {
    let mut lines = marks.to_vec();
    lines.sort_unstable();
    lines.dedup();
    if forward {
        lines.into_iter().find(|&l| l > view_top)
    } else {
        lines.into_iter().rev().find(|&l| l < view_top)
    }
}

/// Pick the previous/next prompt entry at/around `view_top`.
pub fn prompt_entry_target(entries: &[PromptEntry], view_top: usize, forward: bool, failed_only: bool) -> Option<&PromptEntry> {
    let mut hits: Vec<&PromptEntry> = entries
        .iter()
        .filter(|e| !failed_only || e.failed())
        .collect();
    hits.sort_by_key(|e| e.prompt_line);
    hits.dedup_by_key(|e| e.prompt_line);
    if forward {
        hits.into_iter().find(|e| e.prompt_line > view_top)
    } else {
        hits.into_iter().rev().find(|e| e.prompt_line < view_top)
    }
}

/// Pick the previous/next command output start line from prompt entries.
pub fn prompt_output_target(entries: &[PromptEntry], view_top: usize, forward: bool) -> Option<&PromptEntry> {
    let mut hits: Vec<&PromptEntry> = entries.iter().filter(|e| e.output_line.is_some()).collect();
    hits.sort_by_key(|e| e.output_line.unwrap_or(0));
    if forward {
        hits.into_iter().find(|e| e.output_line.unwrap_or(0) > view_top)
    } else {
        hits.into_iter().rev().find(|e| e.output_line.unwrap_or(0) < view_top)
    }
}


#[derive(Clone, Copy)]
struct ReflowCursor {
    row: usize,
    col: usize,
}

/// Advance over the trimmed source-row slices of one logical line.
fn reflow_next(cells: &[&[Cell]], mut cur: ReflowCursor) -> Option<(Cell, ReflowCursor)> {
    while cur.row < cells.len() {
        if cur.col < cells[cur.row].len() {
            let cell = cells[cur.row][cur.col];
            let next = if cur.col + 1 < cells[cur.row].len() {
                ReflowCursor { row: cur.row, col: cur.col + 1 }
            } else {
                ReflowCursor { row: cur.row + 1, col: 0 }
            };
            if cell.is_pad() {
                cur = next;
                continue;
            }
            return Some((cell, next));
        }
        cur.row += 1;
        cur.col = 0;
    }
    None
}

fn reflow_chunk_count(cells: &[&[Cell]], new_cols: usize) -> usize {
    let start = ReflowCursor { row: 0, col: 0 };
    let mut cur = start;
    let mut chunk_len = 0usize;
    let mut chunks = 0usize;
    while let Some((cell, next)) = reflow_next(cells, cur) {
        let wide = cell.is_wide()
            && reflow_next(cells, next).map(|(c, _)| c.is_widecont()).unwrap_or(false);
        if wide && new_cols < 2 {
            // Cannot represent a 2-cell glyph: keep the character as a single cell.
            cur = reflow_next(cells, next).map(|(_, n)| n).unwrap_or(next);
            chunk_len += 1;
            if chunk_len >= new_cols {
                chunks += 1;
                chunk_len = 0;
            }
            continue;
        }
        if wide && chunk_len + 2 > new_cols {
            chunks += 1;
            chunk_len = 0;
            continue;
        }
        if wide {
            cur = reflow_next(cells, next).map(|(_, n)| n).unwrap_or(next);
            chunk_len += 2;
        } else {
            cur = next;
            chunk_len += 1;
        }
        if chunk_len >= new_cols {
            chunks += 1;
            chunk_len = 0;
        }
    }
    if chunk_len > 0 || chunks == 0 {
        chunks += 1;
    }
    chunks
}

fn reflow_emit_row(
    term: &mut Terminal,
    mut row: Vec<Cell>,
    wrapped: bool,
    overflow: usize,
    emitted: &mut usize,
    cells: &mut Vec<Cell>,
    filled: &mut usize,
) {
    let cols = term.main.cols;
    if row.len() < cols {
        row.resize(cols, Cell::pad(C_DEFAULT));
    }
    if wrapped {
        if let Some(last) = row.last_mut() {
            last.ch_attrs |= A_WRAPPED;
        }
    }
    if *emitted < overflow {
        term.push_scrollback(row);
    } else {
        cells.extend_from_slice(&row);
        *filled += 1;
    }
    *emitted += 1;
}

impl Terminal {
    pub fn new(cols: usize, rows: usize, scrollback_cap: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Terminal {
            main: Screen::new(cols, rows, C_DEFAULT),
            alt: None,
            alt_active: false,
            scrollback: VecDeque::new(),
            scrollback_bytes: 0,
            scrollback_cap,
            fg: C_DEFAULT,
            bg: C_DEFAULT,
            attrs: 0,
            cursor_visible: true,
            cursor_style: 0,
            kitty_flags: 0,
            kitty_stack: Vec::new(),
            mouse_utf8: false,
            mouse_urxvt: false,
            mouse_pixels: false,
            sync_output: false,
            cwd: None,
            query_fg: 0xd7dae0,
            query_bg: 0x1b1e24,
            theme_fg: 0xd7dae0,
            theme_bg: 0x1b1e24,
            cell_w_px: 8,
            cell_h_px: 16,
            fg_explicit: false,
            bg_explicit: false,
            cursor_override: None,
            palette_override: [None; 256],
            scrollback_evicted: 0,
            bracketed_paste: false,
            app_cursor: false,
            app_keypad: false,
            newline_mode: false,
            backspace_bs: false,
            pointer_shape: PointerShape::Default,
            reverse_video: false,
            reverse_wrap: false,
            alternate_scroll: true,
            left_right_margin: false,
            charsets: [0; 4],
            gl: 0,
            single_shift: None,
            user_vars: Vec::new(),
            badge_format: None,
            title_stack: Vec::new(),
            saved_modes: Vec::new(),
            tabstops: default_tabstops(cols),
            overline: false,
            protected: false,
            mouse_mode: 0,
            mouse_sgr: false,
            title: String::new(),
            replies: Vec::new(),
            bell: false,
            clipboard_writes: Vec::new(),
            clipboard_queries: Vec::new(),
            notifications: Vec::new(),
            prompt_marks: Vec::new(),
            marks: Vec::new(),
            progress: None,
            underline_style: 0,
            prompt_cmd_start: None,
            prompt_aid: None,
            last_cmdline: None,
            focus_report: false,
            blink_enabled: true,
            modify_other_keys: 0,
            link_uris: Vec::new(),
            current_link: 0,
            link_gc_at: 4096,
            clusters: Vec::new(),
            cluster_index: HashMap::new(),
            cluster_gc_at: 4096,
            images: Vec::new(),
            image_data: Vec::new(),
            image_next_id: 1,
            image_ids: HashMap::new(),
            image_numbers: HashMap::new(),
            image_anims: HashMap::new(),
            image_root_transient: HashMap::new(),
            image_virtual_dims: HashMap::new(),
            ul_color: 0,
            pending_prefix: String::new(),
            image_revision: 0,
            anim_now_ms: 0,
            kitty_pending: None,
            dcs_kind: 0,
            graphics_capture: Vec::new(),
            apc_sixel: Vec::new(),
            pending_esc: false,
            last_printed: None,
        }
    }

    pub fn set_theme_colors(&mut self, fg: u32, bg: u32) {
        self.theme_fg = fg;
        self.theme_bg = bg;
        if !self.fg_explicit {
            self.query_fg = fg;
        }
        if !self.bg_explicit {
            self.query_bg = bg;
        }
    }

    pub fn set_cell_pixels(&mut self, w: u16, h: u16) {
        if w > 0 {
            self.cell_w_px = w;
        }
        if h > 0 {
            self.cell_h_px = h;
        }
    }

    #[inline]
    pub fn screen(&self) -> &Screen {
        if self.alt_active {
            self.alt.as_ref().unwrap_or(&self.main)
        } else {
            &self.main
        }
    }
    #[inline]
    pub fn screen_mut(&mut self) -> &mut Screen {
        if self.alt_active {
            self.alt.as_mut().unwrap()
        } else {
            &mut self.main
        }
    }
    #[inline]
    pub fn cols(&self) -> usize {
        self.screen().cols
    }
    #[inline]
    pub fn rows(&self) -> usize {
        self.screen().rows
    }
    #[inline]
    pub fn cursor(&self) -> (usize, usize) {
        let s = self.screen();
        (s.cx, s.cy)
    }

    pub fn cursor_blink(&self) -> bool {
        self.blink_enabled && matches!(self.cursor_style, 0 | 1 | 3 | 5)
    }

    pub fn cursor_shape(&self) -> u8 {
        match self.cursor_style {
            3 | 4 => 1,
            5 | 6 => 2,
            _ => 0,
        }
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let (oc, or) = (self.cols(), self.rows());
        if oc == cols && or == rows {
            return;
        }
        resize_tabstops(&mut self.tabstops, cols);
        self.reflow_main(cols, rows);
        self.main.margin_left = 0;
        self.main.margin_right = cols.saturating_sub(1);
        if let Some(alt) = self.alt.as_mut() {
            let bg = self.bg;
            resize_screen(alt, cols, rows, bg);
            alt.scroll_top = 0;
            alt.scroll_bottom = alt.rows - 1;
            alt.margin_left = 0;
            alt.margin_right = cols.saturating_sub(1);
        }
    }

    /// Two-pass streaming reflow of the main screen and scrollback: no full
    /// logical-line or output-row buffers are materialized. Pass 1 maps source
    /// rows and the cursor to output rows; pass 2 rebuilds rows one logical line
    /// at a time, reusing only a single chunk buffer.
    fn reflow_main(&mut self, new_cols: usize, new_rows: usize) {
        // Fast path: no scrollback and no soft wraps; widening or same-width
        // height shrink just preserves rows without rebuilding logical lines.
        if self.scrollback.is_empty()
            && new_cols >= self.main.cols
            && new_rows >= self.main.rows
            && (0..self.main.rows).all(|y| {
                !self.main.row(y).last().map(|c| c.is_wrapped()).unwrap_or(false)
            })
        {
            let old = std::mem::replace(&mut self.main, Screen::new(new_cols, new_rows, C_DEFAULT));
            let blank = Cell::blank(C_DEFAULT);
            let mut cells = Vec::with_capacity(new_cols * new_rows);
            for y in 0..new_rows {
                if y < old.rows {
                    cells.extend_from_slice(old.row(y));
                    if new_cols > old.cols {
                        cells.extend(std::iter::repeat(blank).take(new_cols - old.cols));
                    }
                } else {
                    cells.extend(std::iter::repeat(blank).take(new_cols));
                }
            }
            self.main = Screen {
                cols: new_cols,
                rows: new_rows,
                cells,
                cx: old.cx.min(new_cols - 1),
                cy: old.cy.min(new_rows - 1),
                wrap_pending: false,
                scroll_top: 0,
                scroll_bottom: new_rows - 1,
                origin: old.origin,
                insert: old.insert,
                autowrap: old.autowrap,
                margin_left: 0,
                margin_right: new_cols - 1,
                saved: old.saved,
            };
            return;
        }
        // Fast path: width unchanged, height shrinks; push top rows to scrollback.
        if new_cols == self.main.cols && new_rows < self.main.rows {
            let drop_rows = self.main.rows - new_rows;
            let old = std::mem::replace(&mut self.main, Screen::new(new_cols, new_rows, C_DEFAULT));
            for y in 0..drop_rows {
                self.push_scrollback(old.row(y).to_vec());
            }
            let mut cells = Vec::with_capacity(new_cols * new_rows);
            for y in drop_rows..old.rows {
                cells.extend_from_slice(old.row(y));
            }
            self.main = Screen {
                cols: new_cols,
                rows: new_rows,
                cells,
                cx: old.cx.min(new_cols - 1),
                cy: old.cy.saturating_sub(drop_rows).min(new_rows - 1),
                wrap_pending: false,
                scroll_top: 0,
                scroll_bottom: new_rows - 1,
                origin: old.origin,
                insert: old.insert,
                autowrap: old.autowrap,
                margin_left: 0,
                margin_right: new_cols - 1,
                saved: old.saved,
            };
            return;
        }
        let old_main = std::mem::replace(&mut self.main, Screen::new(new_cols, new_rows, C_DEFAULT));
        let old_scrollback = std::mem::take(&mut self.scrollback);
        let sb_len = old_scrollback.len();
        let total_source_rows = sb_len + old_main.rows;
        let cursor_source_row = sb_len + old_main.cy;
        let cursor_cx = old_main.cx;
        let cursor_active = !self.alt_active;

        let source_row = |idx: usize| -> &[Cell] {
            if idx < sb_len { &old_scrollback[idx] } else { old_main.row(idx - sb_len) }
        };
        let mut row_wrapped = Vec::with_capacity(total_source_rows);
        let mut row_ends = Vec::with_capacity(total_source_rows);
        for idx in 0..total_source_rows {
            let row = source_row(idx);
            let wrapped = row.last().map(|c| c.is_wrapped()).unwrap_or(false);
            row_wrapped.push(wrapped);
            let contains_cursor = cursor_active && idx == cursor_source_row;
            let mut end = row.len();
            while end > 0 && row[end - 1].is_pad() {
                end -= 1;
            }
            if !wrapped {
                let min_end = if contains_cursor { (cursor_cx + 1).min(row.len()) } else { 0 };
                while end > min_end && is_trim_blank(&row[end - 1]) {
                    end -= 1;
                }
            }
            row_ends.push(end);
        }

        let mut groups: Vec<(usize, usize)> = Vec::with_capacity(sb_len + 4);
        let mut start = 0usize;
        while start < total_source_rows {
            let mut group_end = start;
            loop {
                let wrapped = row_wrapped[group_end];
                group_end += 1;
                if !wrapped || group_end >= total_source_rows {
                    break;
                }
            }
            if (start..group_end).any(|i| row_ends[i] > 0) {
                groups.push((start, group_end));
            }
            start = group_end;
        }
        if groups.is_empty() {
            // Preserve one empty logical line when the whole screen is blank.
            groups.push((0, total_source_rows));
        }

        // Pass 1: map every source row and the cursor to detach output-row
        // coordinates without copying cells into a logical-line buffer.
        let mut row_map = vec![0usize; total_source_rows];
        let mut row_offsets = vec![0usize; total_source_rows];
        let mut group_chunks: Vec<usize> = Vec::with_capacity(groups.len());
        let mut logical_base = 0usize;
        let mut new_cursor: Option<(usize, usize)> = None;
        let mut mapped_end = 0usize;
        for &(start, group_end) in &groups {
            // Blank source rows between logical lines mapped to the following
            // logical line's base in the original implementation; keep that.
            for slot in row_map.iter_mut().take(start).skip(mapped_end) {
                *slot = logical_base;
            }
            let slices: Vec<&[Cell]> = (start..group_end)
                .map(|i| &source_row(i)[..row_ends[i]])
                .collect();
            let chunks = reflow_chunk_count(&slices, new_cols).max(1);
            let mut base = 0usize;
            for idx in start..group_end {
                row_offsets[idx] = base;
                let end = row_ends[idx];
                if cursor_active && idx == cursor_source_row {
                    let off = if end == 0 { base } else { base + cursor_cx.min(end - 1) };
                    let ci = (off / new_cols).min(chunks - 1);
                    let cx = (off % new_cols).min(new_cols - 1);
                    new_cursor = Some((logical_base + ci, cx));
                }
                row_map[idx] = logical_base + (row_offsets[idx] / new_cols).min(chunks - 1);
                base += end;
            }
            group_chunks.push(chunks);
            logical_base += chunks;
            mapped_end = group_end;
        }
        let total = logical_base;
        let overflow = total.saturating_sub(new_rows);

        // Remap prompt marks and images from source rows to reflowed rows
        // before streaming output; scrollback eviction adjusts them as rows push.
        let mut new_marks = Vec::with_capacity(self.prompt_marks.len());
        for mut m in self.prompt_marks.drain(..) {
            if let Some(&nl) = row_map.get(m.line) {
                if nl < total {
                    m.line = nl;
                    new_marks.push(m);
                }
            }
        }
        self.prompt_marks = new_marks;
        let mut new_images = Vec::with_capacity(self.images.len());
        for mut img in self.images.drain(..) {
            if let Some(&nl) = row_map.get(img.line) {
                if nl < total {
                    img.line = nl;
                    new_images.push(img);
                }
            }
        }
        self.images = new_images;
        self.scrollback_bytes = 0;
        self.scrollback_evicted = 0;

        // Pass 2: re-split logical lines at the new width, streaming each
        // output row straight into scrollback or the visible cell grid.
        let mut cells: Vec<Cell> = Vec::with_capacity(new_cols * new_rows);
        let mut emitted = 0usize;
        let mut filled = 0usize;
        let blank = Cell::blank(C_DEFAULT);
        for (group_index, &(start, group_end)) in groups.iter().enumerate() {
            let nchunks = group_chunks[group_index];
            let slices: Vec<&[Cell]> = (start..group_end)
                .map(|i| &source_row(i)[..row_ends[i]])
                .collect();
            let mut chunk: Vec<Cell> = Vec::with_capacity(new_cols);
            let mut chunk_index = 0usize;
            let mut cur = ReflowCursor { row: 0, col: 0 };
            while let Some((cell, next)) = reflow_next(&slices, cur) {
                let mut cell = cell;
                cell.ch_attrs &= !A_WRAPPED;
                let wide = cell.is_wide()
                    && reflow_next(&slices, next).map(|(c, _)| c.is_widecont()).unwrap_or(false);
                if wide && new_cols < 2 {
                    // Keep the glyph when there is no room for its continuation cell.
                    cell.ch_attrs &= !A_WIDE;
                    chunk.push(cell);
                    cur = reflow_next(&slices, next).map(|(_, n)| n).unwrap_or(next);
                    if chunk.len() >= new_cols {
                        reflow_emit_row(
                            self,
                            std::mem::take(&mut chunk),
                            chunk_index + 1 < nchunks,
                            overflow,
                            &mut emitted,
                            &mut cells,
                            &mut filled,
                        );
                        chunk = Vec::with_capacity(new_cols);
                        chunk_index += 1;
                    }
                    continue;
                }
                if wide && chunk.len() + 2 > new_cols {
                    reflow_emit_row(
                        self,
                        std::mem::take(&mut chunk),
                        chunk_index + 1 < nchunks,
                        overflow,
                        &mut emitted,
                        &mut cells,
                        &mut filled,
                    );
                    chunk = Vec::with_capacity(new_cols);
                    chunk_index += 1;
                    continue;
                }
                chunk.push(cell);
                if wide {
                    if let Some((cont, after)) = reflow_next(&slices, next) {
                        let mut cont = cont;
                        cont.ch_attrs &= !A_WRAPPED;
                        chunk.push(cont);
                        cur = after;
                    } else {
                        cur = next;
                    }
                } else {
                    cur = next;
                }
                if chunk.len() >= new_cols {
                    reflow_emit_row(
                        self,
                        std::mem::take(&mut chunk),
                        chunk_index + 1 < nchunks,
                        overflow,
                        &mut emitted,
                        &mut cells,
                        &mut filled,
                    );
                    chunk = Vec::with_capacity(new_cols);
                    chunk_index += 1;
                }
            }
            if !chunk.is_empty() || chunk_index == 0 {
                reflow_emit_row(
                    self,
                    chunk,
                    chunk_index + 1 < nchunks,
                    overflow,
                    &mut emitted,
                    &mut cells,
                    &mut filled,
                );
            }
        }
        for _ in filled..new_rows {
            cells.extend(std::iter::repeat(blank).take(new_cols));
        }
        let (cx, cy) = match new_cursor {
            Some((by, bx)) => (bx.min(new_cols - 1), by.saturating_sub(overflow).min(new_rows - 1)),
            None => (old_main.cx.min(new_cols - 1), old_main.cy.min(new_rows - 1)),
        };
        self.main = Screen {
            cols: new_cols,
            rows: new_rows,
            cells,
            cx,
            cy,
            wrap_pending: false,
            scroll_top: 0,
            scroll_bottom: new_rows - 1,
            origin: old_main.origin,
            insert: old_main.insert,
            autowrap: old_main.autowrap,
            margin_left: 0,
            margin_right: new_cols - 1,
            saved: old_main.saved,
        };
    }

    #[inline]
    pub fn mouse_tracking(&self) -> bool {
        self.mouse_mode != 0
    }

    #[inline]
    pub fn mouse_any_motion(&self) -> bool {
        self.mouse_mode & 4 != 0
    }

    #[inline]
    pub fn mouse_button_motion(&self) -> bool {
        self.mouse_mode & 2 != 0
    }

    fn evict_scrollback(&mut self) {
        let cell = std::mem::size_of::<Cell>();
        let mut dropped = 0usize;
        while self.scrollback_bytes > self.scrollback_cap {
            match self.scrollback.pop_front() {
                Some(row) => {
                    self.scrollback_bytes = self.scrollback_bytes.saturating_sub(row.len() * cell);
                    self.scrollback_evicted = self.scrollback_evicted.saturating_add(1);
                    dropped += 1;
                }
                None => break,
            }
        }
        if dropped > 0 {
            self.prompt_marks.retain(|m| m.line >= dropped);
            for m in &mut self.prompt_marks {
                m.line -= dropped;
            }
            self.marks.retain(|&l| l >= dropped);
            for l in &mut self.marks {
                *l -= dropped;
            }
            let before = self.images.len();
            self.images.retain(|img| img.line + img.cell_h > dropped);
            for img in &mut self.images {
                img.line = img.line.saturating_sub(dropped);
            }
            if self.images.len() != before {
                self.image_revision = self.image_revision.wrapping_add(1);
            }
        }
    }

    pub fn push_scrollback(&mut self, row: Vec<Cell>) {
        self.scrollback_bytes += row.len() * std::mem::size_of::<Cell>();
        self.scrollback.push_back(row);
        self.evict_scrollback();
    }

    pub fn line_cells(&self, line: usize) -> Option<&[Cell]> {
        let sb = self.scrollback.len();
        if line < sb {
            self.scrollback.get(line).map(|v| v.as_slice())
        } else {
            let y = line - sb;
            let s = self.screen();
            if y < s.rows {
                Some(s.row(y))
            } else {
                None
            }
        }
    }

    pub fn clear_scrollback(&mut self) {
        let sb = self.scrollback.len();
        self.scrollback.clear();
        self.scrollback_bytes = 0;
        if sb > 0 {
            self.prompt_marks.retain(|m| m.line >= sb);
            for m in &mut self.prompt_marks {
                m.line -= sb;
            }
            self.marks.retain(|&l| l >= sb);
            for l in &mut self.marks {
                *l -= sb;
            }
            let before = self.images.len();
            self.images.retain(|img| img.line + img.cell_h > sb);
            for img in &mut self.images {
                img.line = img.line.saturating_sub(sb);
            }
            if self.images.len() != before {
                self.image_revision = self.image_revision.wrapping_add(1);
            }
            let rows = self.rows();
            self.prompt_sync_drop_below(rows);
        }
    }

    /// Keep only prompt marks on visible rows after scrollback trimming.
    fn prompt_sync_drop_below(&mut self, rows: usize) {
        // Marks past the visible screen have no backing line; retain none beyond history+screen.
        self.prompt_marks.retain(|m| m.line < rows);
    }

    pub fn reset_full(&mut self) {
        let (cols, rows, cap) = (self.cols(), self.rows(), self.scrollback_cap);
        *self = Terminal::new(cols, rows, cap);
    }

    pub fn prompt_entries(&self) -> Vec<PromptEntry> {
        prompt_entries_from_marks(&self.prompt_marks)
    }

    pub fn line_text(&self, line: usize) -> String {
        let Some(cells) = self.line_cells(line) else { return String::new() };
        let mut out = String::new();
        push_cells_trimmed(self, &mut out, cells);
        out.trim_end().to_string()
    }

    /// Text between the command output start (OSC 133 C) and the next prompt (D/end).
    pub fn prompt_output_text(&self, entry: &PromptEntry) -> String {
        let Some(start) = entry.output_line else { return String::new() };
        let last = self.scrollback.len() + self.rows().saturating_sub(1);
        let end = entry.end_line.map(|l| l.saturating_sub(1)).unwrap_or(last);
        if start > end || start > last {
            return String::new();
        }
        let mut lines = Vec::new();
        for line in start..=end.min(last) {
            lines.push(self.line_text(line));
        }
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        lines.join("\n").trim_end().to_string()
    }

    pub fn cluster_text(&self, cell: &Cell) -> String {
        if cell.is_pad() {
            return " ".to_string();
        }
        if cell.cluster != 0 {
            if let Some(s) = self.clusters.get(cell.cluster as usize - 1) {
                return s.clone();
            }
        }
        cell.ch().to_string()
    }

    /// Cluster text by reference, for hashing without allocating.
    pub fn cluster_str(&self, cell: &Cell) -> Option<&str> {
        if cell.cluster == 0 {
            return None;
        }
        self.clusters.get(cell.cluster as usize - 1).map(|s| s.as_str())
    }

    pub fn link_at(&self, line: usize, col: usize) -> Option<&str> {
        let cells = self.line_cells(line)?;
        let id = cells.get(col)?.link;
        if id == 0 { None } else { self.link_uris.get(id as usize - 1).map(|s| s.as_str()) }
    }

    fn cluster_id_for(&mut self, text: String) -> u32 {
        if self.clusters.len() >= self.cluster_gc_at {
            self.prune_clusters();
            self.cluster_gc_at = (self.clusters.len() * 2).max(4096);
        }
        if let Some(&id) = self.cluster_index.get(&text) {
            return id;
        }
        let id = self.clusters.len() as u32 + 1;
        self.cluster_index.insert(text.clone(), id);
        self.clusters.push(text);
        id
    }

    fn prune_clusters(&mut self) {
        let count = self.clusters.len();
        if count == 0 {
            return;
        }
        let mut map = vec![0u32; count + 1];
        let mut new: Vec<String> = Vec::new();
        let remap_cells = |cells: &mut [Cell], clusters: &mut Vec<String>, map: &mut [u32], new: &mut Vec<String>| {
            for cell in cells {
                if cell.is_pad() {
                    continue;
                }
                let id = cell.cluster as usize;
                if id == 0 || id > count {
                    cell.cluster = 0;
                    continue;
                }
                if map[id] == 0 {
                    map[id] = new.len() as u32 + 1;
                    new.push(std::mem::take(&mut clusters[id - 1]));
                }
                cell.cluster = map[id];
            }
        };
        remap_cells(&mut self.main.cells, &mut self.clusters, &mut map, &mut new);
        if let Some(alt) = self.alt.as_mut() {
            remap_cells(&mut alt.cells, &mut self.clusters, &mut map, &mut new);
        }
        for row in self.scrollback.iter_mut() {
            remap_cells(row, &mut self.clusters, &mut map, &mut new);
        }
        self.clusters = new;
        self.cluster_index = self.clusters.iter().enumerate().map(|(i, s)| (s.clone(), i as u32 + 1)).collect();
    }

    fn prune_links(&mut self) {
        let count = self.link_uris.len();
        if count == 0 {
            return;
        }
        let mut map = vec![0u32; count + 1];
        let mut new: Vec<String> = Vec::new();
        let remap_cells = |cells: &mut [Cell], links: &mut Vec<String>, map: &mut [u32], new: &mut Vec<String>| {
            for cell in cells {
                let id = cell.link as usize;
                if id == 0 || id > count {
                    cell.link = 0;
                    continue;
                }
                if map[id] == 0 {
                    map[id] = new.len() as u32 + 1;
                    new.push(std::mem::take(&mut links[id - 1]));
                }
                cell.link = map[id];
            }
        };
        remap_cells(&mut self.main.cells, &mut self.link_uris, &mut map, &mut new);
        if let Some(alt) = self.alt.as_mut() {
            remap_cells(&mut alt.cells, &mut self.link_uris, &mut map, &mut new);
        }
        for row in self.scrollback.iter_mut() {
            remap_cells(row, &mut self.link_uris, &mut map, &mut new);
        }
        let cur = self.current_link as usize;
        if cur > 0 && cur <= count {
            if map[cur] == 0 {
                map[cur] = new.len() as u32 + 1;
                new.push(std::mem::take(&mut self.link_uris[cur - 1]));
            }
            self.current_link = map[cur];
        } else {
            self.current_link = 0;
        }
        self.link_uris = new;
    }

    fn append_cluster(&mut self, idx: usize, mark: char) -> bool {
        let cell = { match self.line_cells_mut_cell(idx) { Some(c) => c, None => return false } };
        let base = cell.ch().to_string();
        let mut text = if cell.cluster != 0 {
            self.clusters.get(cell.cluster as usize - 1).cloned().unwrap_or(base.clone())
        } else {
            base
        };
        text.push(mark);
        let id = self.cluster_id_for(text.clone());
        {
            let s = self.screen_mut();
            if idx < s.cells.len() {
                s.cells[idx].cluster = id;
            }
        }
        self.maybe_widen_cluster(idx, &text);
        true
    }

    /// If a cluster acquired a wide presentation (VS16 emoji, keycap, flag
    /// pair, etc.) after its base cell was printed narrow, expand the cell to
    /// a wide lead + continuation pair, shifting the rest of the row right.
    fn maybe_widen_cluster(&mut self, idx: usize, text: &str) {
        if grapheme_width(text) <= 1 {
            return;
        }
        let cols = self.cols();
        let rows = self.rows();
        if cols < 2 {
            return;
        }
        let row = idx / cols;
        let x = idx % cols;
        if row >= rows || x + 1 >= cols {
            return;
        }
        let row_start = row * cols;
        let (base, last_wrapped, can_widen) = {
            let s = self.screen();
            let base = s.cells[idx];
            let last = s.cells[row_start + cols - 1];
            (base, last.is_wrapped(), !base.is_wide() && !base.is_widecont() && !last.is_widecont())
        };
        if !can_widen {
            return;
        }
        let attrs = base.attrs() & !(A_WIDE | A_WIDECONT);
        let mut cont = Cell::blank(base.bg);
        cont.ch_attrs = A_WIDECONT | (b' ' as u32) | attrs;
        cont.fg = base.fg;
        cont.bg = base.bg;
        cont.link = base.link;
        cont.ul_color = 0;
        let alt = self.alt_active;
        let s = if alt { self.alt.as_mut().unwrap() } else { &mut self.main };
        for i in (x + 1..cols - 1).rev() {
            s.cells[row_start + i + 1] = s.cells[row_start + i];
        }
        s.cells[row_start + x].ch_attrs |= A_WIDE;
        s.cells[row_start + x + 1] = cont;
        if last_wrapped {
            s.cells[row_start + cols - 1].ch_attrs |= A_WRAPPED;
        }
        if s.cy == row && s.cx > x {
            if s.wrap_pending {
                // Cell at the last column became part of a wide pair.
                s.cx = cols - 1;
            } else if s.cx + 1 < cols {
                s.cx += 1;
            } else {
                s.cx = cols - 1;
                s.wrap_pending = true;
            }
        }
    }

    fn line_cells_mut_cell(&self, idx: usize) -> Option<Cell> {
        self.screen().cells.get(idx).copied()
    }

    // ---- screen helpers ----

    fn linefeed(&mut self) {
        let bg = self.bg;
        if self.alt_active {
            let s = self.alt.as_mut().unwrap();
            s.wrap_pending = false;
            if s.cy == s.scroll_bottom {
                scroll_region(s, 1, bg, true);
            } else if s.cy + 1 < s.rows {
                s.cy += 1;
            }
            return;
        }
        let s = &mut self.main;
        s.wrap_pending = false;
        if s.cy == s.scroll_bottom {
            if s.scroll_top == 0 && s.scroll_bottom == s.rows - 1 {
                let row = s.row(0).to_vec();
                let cols = s.cols;
                let bottom = s.scroll_bottom;
                self.push_scrollback(row);
                let s = &mut self.main;
                let end = (bottom + 1) * cols;
                s.cells.copy_within(cols..end, 0);
                s.clear_row(bottom, bg);
            } else {
                scroll_region(s, 1, bg, true);
            }
        } else if s.cy + 1 < s.rows {
            s.cy += 1;
        }
    }

    fn reverse_index(&mut self) {
        let bg = self.bg;
        let alt = self.alt_active;
        let s = if alt { self.alt.as_mut().unwrap() } else { &mut self.main };
        if s.cy == s.scroll_top {
            scroll_region(s, 1, bg, false);
        } else if s.cy > 0 {
            s.cy -= 1;
        }
    }

    fn attach_mark(&mut self, mark: char) {
        let idx = {
            let s = self.screen_mut();
            let (mut cx, cy) = (s.cx.min(s.cols - 1), s.cy.min(s.rows - 1));
            if s.wrap_pending {
                cx = s.cols - 1;
            } else if cx == 0 {
                return;
            } else {
                cx -= 1;
            }
            let mut idx = s.idx(cx, cy);
            if s.cells[idx].is_widecont() && cx > 0 {
                cx -= 1;
                idx = s.idx(cx, cy);
            }
            idx
        };
        let cell = self.screen().cells[idx];
        if cell.cluster != 0 {
            self.append_cluster(idx, mark);
            return;
        }
        let is_joiner = matches!(mark, '\u{200D}' | '\u{FE0E}' | '\u{FE0F}')
            || is_variation_selector(mark)
            || is_emoji_tag(mark);
        if !is_joiner {
            if let Some(ch) = compose_mark(cell.ch(), mark) {
                self.screen_mut().cells[idx].ch_attrs = (cell.ch_attrs & !CH_MASK) | (ch as u32);
                return;
            }
        }
        let mut text = cell.ch().to_string();
        text.push(mark);
        let id = self.cluster_id_for(text.clone());
        self.screen_mut().cells[idx].cluster = id;
        self.maybe_widen_cluster(idx, &text);
    }

    fn prev_cell_idx(&self) -> Option<usize> {
        let s = self.screen();
        if s.cx == 0 && !s.wrap_pending {
            return None;
        }
        let (mut cx, cy) = if s.wrap_pending {
            (s.cols - 1, s.cy)
        } else {
            (s.cx - 1, s.cy)
        };
        let mut idx = s.idx(cx, cy);
        if s.cells[idx].is_widecont() && cx > 0 {
            cx -= 1;
            idx = s.idx(cx, cy);
        }
        Some(idx)
    }

    fn prev_cluster(&self) -> Option<String> {
        let idx = self.prev_cell_idx()?;
        let cell = *self.screen().cells.get(idx)?;
        if cell.cluster != 0 {
            self.clusters.get(cell.cluster as usize - 1).cloned()
        } else {
            Some(cell.ch().to_string())
        }
    }

    fn translate_charset(&mut self, c: char) -> char {
        if !c.is_ascii() {
            return c;
        }
        let cs = match self.single_shift.take() {
            Some(s) => s,
            None => self.gl,
        } & 3;
        translate_charset(self.charsets[cs as usize], c)
    }

    pub fn set_user_var(&mut self, name: &str, value: &str) {
        let key: String = name.trim().chars().filter(|c| !c.is_control() && *c != '=').collect();
        if key.is_empty() {
            return;
        }
        let val: String = value.chars().filter(|c| !c.is_control()).take(4096).collect();
        if let Some(slot) = self.user_vars.iter_mut().find(|(k, _)| k == &key) {
            *slot = (key, val);
        } else {
            if self.user_vars.len() >= 64 {
                self.user_vars.remove(0);
            }
            self.user_vars.push((key, val));
        }
    }

    pub fn user_vars_text(&self) -> String {
        let mut out = String::new();
        for (k, v) in &self.user_vars {
            out.push_str(k);
            out.push('=');
            out.push_str(v);
            out.push('\n');
        }
        out
    }

    pub fn badge_text(&self) -> Option<String> {
        let fmt = self.badge_format.as_deref()?;
        let mut out = String::new();
        let mut rest = fmt;
        while let Some(pos) = rest.find("\\(") {
            out.push_str(&rest[..pos]);
            let after = &rest[pos + 2..];
            if let Some(end) = after.find(')') {
                let expr = &after[..end];
                let val = if let Some(name) = expr.strip_prefix("user.") {
                    self.user_vars
                        .iter()
                        .rev()
                        .find(|(k, _)| k == name)
                        .map(|(_, v)| v.as_str())
                        .unwrap_or("")
                } else {
                    match expr {
                        "session.name" => if self.title.is_empty() { "vesper" } else { &self.title },
                        "session.cwd" => self.cwd.as_deref().unwrap_or(""),
                        _ => "",
                    }
                };
                out.push_str(val);
                rest = &after[end + 1..];
            } else {
                out.push_str(&rest[pos..]);
                rest = "";
            }
        }
        out.push_str(rest);
        let clean: String = out.chars().filter(|c| !c.is_control()).collect();
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.chars().take(64).collect())
        }
    }

    fn puts(&mut self, c: char) {
        let c = self.translate_charset(c);
        // Fast path: printable ASCII never joins a previous grapheme cluster
        // and is never an extender/prepend, avoiding per-char cluster copies.
        let plain_ascii = c.is_ascii() && !c.is_ascii_control();
        if !plain_ascii {
            // UAX #29 Prepend characters attach to the following cluster.
            if is_grapheme_prepend(c) {
                self.pending_prefix.push(c);
                return;
            }
            // Combining marks/extenders attach to the previous cell (and compose
            // accents when possible); this keeps dead-key/compose behavior.
            if is_grapheme_extend(c) {
                self.attach_mark(c);
                return;
            }
            // Grapheme cluster continuation: spacing marks, Hangul jamo/syllables,
            // emoji ZWJ sequences, regional indicator pairs and Indic conjuncts
            // (InCB linker context) stay in one cell.
            if let Some(prev) = self.prev_cluster() {
                if should_join_prev(&prev, c) {
                    if let Some(idx) = self.prev_cell_idx() {
                        self.append_cluster(idx, c);
                        return;
                    }
                }
            }
        }
        if is_grapheme_extend(c) {
            self.attach_mark(c);
            return;
        }
        let w = c.width().unwrap_or(1);
        if w == 0 {
            self.attach_mark(c);
            return;
        }
        let cols_now = self.cols();
        let w = if w > 2 || w > cols_now { 1 } else { w };
        let bg = self.bg;
        let fg = self.fg;
        let attrs = self.attrs;
        let cols = self.cols();
        let rows = self.rows();

        // Handle deferred wrap.
        {
            let s = self.screen_mut();
            if s.wrap_pending {
                s.wrap_pending = false;
                if s.autowrap {
                    let last = s.idx(s.cols - 1, s.cy);
                    s.cells[last].ch_attrs |= A_WRAPPED;
                    // set cx to last col so linefeed logic is straightforward
                    s.cx = s.cols - 1;
                    self.linefeed();
                    // linefeed leaves cx at last col; move to col 0
                    self.screen_mut().cx = 0;
                } else {
                    s.cx = s.cols - 1;
                }
            }
        }

        // If a wide char doesn't fit at the last column, wrap first.
        if w == 2 {
            let s = self.screen_mut();
            if s.cx + 1 >= cols {
                if s.autowrap {
                    let last = s.idx(s.cols - 1, s.cy);
                    s.cells[last].ch_attrs |= A_WRAPPED;
                    s.wrap_pending = false;
                    self.linefeed();
                    self.screen_mut().cx = 0;
                } else {
                    s.cx = cols.saturating_sub(2);
                }
            }
        }

        let (cx, cy) = {
            let s = self.screen_mut();
            (s.cx.min(s.cols - 1), s.cy.min(rows - 1))
        };
        if self.screen().insert {
            let s = self.screen_mut();
            let row_start = s.idx(0, cy);
            let row_end = row_start + s.cols;
            let x = cx;
            if x + w < s.cols {
                s.cells.copy_within(row_start + x..row_end - w, row_start + x + w);
            }
            for k in 0..w {
                if x + k < s.cols {
                    let i = row_start + x + k;
                    s.cells[i] = Cell::blank(bg);
                }
            }
            s.normalize_row(cy, bg);
        }

        let link = self.current_link;
        let ul = self.cell_ul();
        let mut cell = Cell { ch_attrs: c as u32 | attrs, fg, bg, link, cluster: 0, ul_color: ul };
        if w == 2 {
            cell.ch_attrs |= A_WIDE;
        }
        let s = self.screen_mut();
        s.clear_wide_at(cy, cx, bg);
        if w == 2 && cx + 1 < s.cols {
            s.clear_wide_at(cy, cx + 1, bg);
        }
        let i = s.idx(cx, cy);
        s.cells[i] = cell;
        if w == 2 && cx + 1 < s.cols {
            let cont = Cell { ch_attrs: A_WIDECONT | (b' ' as u32) | attrs, fg, bg, link, cluster: 0, ul_color: 0 };
            s.cells[i + 1] = cont;
        }
        self.last_printed = Some(cell);
        let s = self.screen_mut();
        if cx + w >= s.cols {
            s.cx = s.cols - 1;
            s.wrap_pending = true;
        } else {
            s.cx = cx + w;
            s.wrap_pending = false;
        }
        if !self.pending_prefix.is_empty() {
            let mut text = std::mem::take(&mut self.pending_prefix);
            text.push(c);
            let id = self.cluster_id_for(text);
            self.screen_mut().cells[i].cluster = id;
            if let Some(cell) = self.screen().cells.get(i).copied() {
                self.last_printed = Some(cell);
            }
        }
    }

    fn carriage_return(&mut self) {
        let margins = self.left_right_margin;
        let s = self.screen_mut();
        s.cx = if margins { s.margin_left } else { 0 };
        s.wrap_pending = false;
    }

    fn cell_ul(&self) -> u32 {
        let mut ul = self.ul_color & !(UL_STYLE_MASK | UL_FLAG_MASK);
        if self.overline {
            ul |= UL_OVERLINE;
        }
        if self.protected {
            ul |= UL_PROTECTED;
        }
        ul | (((self.underline_style as u32) & 0xF) << UL_STYLE_SHIFT)
    }

    fn tab(&mut self) {
        let margins = self.left_right_margin;
        let (cx, cols, ml, mr) = {
            let s = self.screen();
            (s.cx, s.cols, s.margin_left, s.margin_right)
        };
        let right = if margins && cx >= ml && cx <= mr { mr } else { cols - 1 };
        let x = if cx + 1 > right {
            right
        } else {
            next_tabstop(&self.tabstops, cx + 1, right + 1).min(right)
        };
        let s = self.screen_mut();
        s.cx = x;
        s.wrap_pending = false;
    }

    fn set_tabstop(&mut self) {
        let cx = self.screen().cx;
        if cx < self.tabstops.len() {
            self.tabstops[cx] = true;
        }
    }

    fn backspace(&mut self) {
        let margins = self.left_right_margin;
        let reverse_wrap = self.reverse_wrap;
        let s = self.screen_mut();
        s.wrap_pending = false;
        let left = if margins { s.margin_left } else { 0 };
        if s.cx > left {
            s.cx -= 1;
        } else if reverse_wrap && s.cy > 0 {
            s.cy -= 1;
            s.cx = if margins { s.margin_right } else { s.cols - 1 };
        } else {
            s.cx = left;
        }
    }

    fn set_left_right_margins(&mut self, left: usize, right: usize) {
        let cols = self.cols();
        if left >= 1 && left < right && right <= cols {
            let origin = self.screen().origin;
            let s = self.screen_mut();
            s.margin_left = left - 1;
            s.margin_right = right - 1;
            s.wrap_pending = false;
            if origin {
                s.cx = s.margin_left;
                s.cy = s.scroll_top;
            } else {
                s.cx = s.cx.clamp(s.margin_left, s.margin_right);
            }
        }
    }

    fn save_cursor(&mut self) {
        let (fg, bg, attrs) = (self.fg, self.bg, self.attrs);
        let charsets = self.charsets;
        let gl = self.gl;
        let s = self.screen_mut();
        s.saved = Some(SavedCursor {
            cx: s.cx,
            cy: s.cy,
            fg,
            bg,
            attrs,
            origin: s.origin,
            wrap_pending: s.wrap_pending,
            charsets,
            gl,
        });
    }

    fn restore_cursor(&mut self) {
        let saved = self.screen_mut().saved.take();
        if let Some(sc) = saved {
            let cols = self.cols();
            let rows = self.rows();
            self.fg = sc.fg;
            self.bg = sc.bg;
            self.attrs = sc.attrs;
            self.charsets = sc.charsets;
            self.gl = sc.gl;
            let s = self.screen_mut();
            s.cx = sc.cx.min(cols - 1);
            s.cy = sc.cy.min(rows - 1);
            s.origin = sc.origin;
            s.wrap_pending = sc.wrap_pending;
            s.saved = Some(sc);
        }
    }

    fn enter_alt(&mut self, save_cursor: bool, clear: bool) {
        if save_cursor {
            self.save_cursor();
        }
        if self.alt.is_none() {
            let (c, r) = (self.cols(), self.rows());
            self.alt = Some(Screen::new(c, r, self.bg));
        }
        if clear {
            let bg = self.bg;
            if let Some(alt) = self.alt.as_mut() {
                for cell in alt.cells.iter_mut() {
                    *cell = Cell::blank(bg);
                }
                alt.cx = 0;
                alt.cy = 0;
                alt.wrap_pending = false;
                alt.scroll_top = 0;
                alt.scroll_bottom = alt.rows.saturating_sub(1);
            }
        }
        self.alt_active = true;
    }

    fn leave_alt(&mut self, restore_cursor: bool) {
        if !self.alt_active {
            return;
        }
        self.alt_active = false;
        if restore_cursor {
            self.restore_cursor();
        }
    }

    fn reset(&mut self) {
        let (cols, rows) = (self.cols(), self.rows());
        let cap = self.scrollback_cap;
        let title = std::mem::take(&mut self.title);
        *self = Terminal::new(cols, rows, cap);
        self.title = title;
    }

    // ---- SGR ----

    fn sgr_reset(&mut self) {
        self.fg = C_DEFAULT;
        self.bg = C_DEFAULT;
        self.ul_color = 0;
        self.underline_style = 0;
        self.overline = false;
        self.attrs = 0;
    }

    fn sgr(&mut self, params: &Params) {
        let slices: Vec<&[u16]> = params.iter().collect();
        if slices.is_empty() {
            self.sgr_reset();
            return;
        }
        let mut i = 0;
        while i < slices.len() {
            let p = slices[i];
            let code = p[0];
            match code {
                0 => self.sgr_reset(),
                1 => self.attrs |= A_BOLD,
                2 => self.attrs |= A_DIM,
                3 => self.attrs |= A_ITALIC,
                4 => {
                    let style = if p.len() > 1 { p[1] as u8 } else { 1 };
                    if style == 0 {
                        self.attrs &= !A_UNDERLINE;
                        self.underline_style = 0;
                    } else {
                        self.attrs |= A_UNDERLINE;
                        self.underline_style = style.min(5);
                    }
                }
                5 | 6 => self.attrs |= A_BLINK,
                7 => self.attrs |= A_REVERSE,
                8 => self.attrs |= A_HIDDEN,
                9 => self.attrs |= A_STRIKE,
                21 | 22 => self.attrs &= !(A_BOLD | A_DIM),
                23 => self.attrs &= !A_ITALIC,
                24 => {
                    self.attrs &= !A_UNDERLINE;
                    self.underline_style = 0;
                }
                25 => self.attrs &= !A_BLINK,
                27 => self.attrs &= !A_REVERSE,
                28 => self.attrs &= !A_HIDDEN,
                29 => self.attrs &= !A_STRIKE,
                30..=37 => self.fg = color_indexed((code - 30) as u8),
                38 => {
                    let (color, used) = parse_extended_color(&slices, i);
                    if let Some(c) = color {
                        self.fg = c;
                    }
                    i += used;
                }
                39 => self.fg = C_DEFAULT,
                40..=47 => self.bg = color_indexed((code - 40) as u8),
                48 => {
                    let (color, used) = parse_extended_color(&slices, i);
                    if let Some(c) = color {
                        self.bg = c;
                    }
                    i += used;
                }
                49 => self.bg = C_DEFAULT,
                53 => self.overline = true,
                55 => self.overline = false,
                58 => {
                    let (color, used) = parse_extended_color(&slices, i);
                    self.ul_color = color.unwrap_or(0);
                    i += used;
                }
                59 => self.ul_color = 0,
                90..=97 => self.fg = color_indexed((code - 90 + 8) as u8),
                100..=107 => self.bg = color_indexed((code - 100 + 8) as u8),
                _ => {}
            }
            i += 1;
        }
    }

    // ---- CSI ----

    fn private_mode_enabled(&self, mode: u16) -> bool {
        match mode {
            1 => self.app_cursor,
            6 => self.main.origin,
            5 => self.reverse_video,
            7 => self.main.autowrap,
            12 => self.blink_enabled,
            25 => self.cursor_visible,
            47 | 1047 => self.alt_active,
            66 => self.app_keypad,
            67 => self.backspace_bs,
            45 => self.reverse_wrap,
            69 => self.left_right_margin,
            9 | 1000 => self.mouse_mode & 1 != 0,
            1002 => self.mouse_mode & 2 != 0,
            1003 => self.mouse_mode & 4 != 0,
            1004 => self.focus_report,
            1005 => self.mouse_utf8,
            1006 => self.mouse_sgr,
            1015 => self.mouse_urxvt,
            1007 => self.alternate_scroll,
            1016 => self.mouse_pixels,
            2004 => self.bracketed_paste,
            2026 => self.sync_output,
            _ => false,
        }
    }

    fn apply_private_mode(&mut self, mode: u16, enable: bool) {
        match mode {
            1 => self.app_cursor = enable,
            6 => {
                let s = self.screen_mut();
                s.origin = enable;
                s.cx = 0;
                s.cy = if enable { s.scroll_top } else { 0 };
                s.wrap_pending = false;
            }
            5 => self.reverse_video = enable,
            7 => self.screen_mut().autowrap = enable,
            25 => self.cursor_visible = enable,
            47 | 1047 => {
                if enable {
                    self.enter_alt(false, mode == 1047);
                } else {
                    self.leave_alt(false);
                }
            }
            1048 => {
                if enable {
                    self.save_cursor();
                } else {
                    self.restore_cursor();
                }
            }
            1049 => {
                if enable {
                    self.enter_alt(true, true);
                } else {
                    self.leave_alt(true);
                }
            }
            12 => self.blink_enabled = enable,
            66 => self.app_keypad = enable,
            67 => self.backspace_bs = enable,
            45 => self.reverse_wrap = enable,
            69 => {
                self.left_right_margin = enable;
                let cols = self.cols();
                let s = self.screen_mut();
                if enable {
                    s.margin_left = 0;
                    s.margin_right = cols - 1;
                } else {
                    s.margin_left = 0;
                    s.margin_right = cols - 1;
                    s.cx = s.cx.min(cols - 1);
                }
            }
            1004 => self.focus_report = enable,
            2004 => self.bracketed_paste = enable,
            2026 => self.sync_output = enable,
            1005 => self.mouse_utf8 = enable,
            1015 => self.mouse_urxvt = enable,
            1007 => self.alternate_scroll = enable,
            1016 => self.mouse_pixels = enable,
            9 | 1000 => set_flag(&mut self.mouse_mode, 1, enable),
            1002 => set_flag(&mut self.mouse_mode, 2, enable),
            1003 => set_flag(&mut self.mouse_mode, 4, enable),
            1006 => self.mouse_sgr = enable,
            _ => {}
        }
    }

    fn mode(&mut self, params: &Params, private: bool, enable: bool) {
        if !private {
            for p in params.iter() {
                match p[0] {
                    4 => self.screen_mut().insert = enable,
                    20 => self.newline_mode = enable,
                    _ => {}
                }
            }
            return;
        }
        for p in params.iter() {
            self.apply_private_mode(p[0], enable);
        }
    }

    fn xtsave(&mut self, params: &Params) {
        for p in params.iter() {
            let mode = p[0];
            if self.decrqm_status(true, mode) != 0 {
                let on = self.private_mode_enabled(mode);
                self.saved_modes.retain(|(m, _)| *m != mode);
                self.saved_modes.push((mode, on));
            }
        }
    }

    fn xtrestore(&mut self, params: &Params) {
        let requested: Vec<u16> = params.iter().map(|p| p[0]).collect();
        let to_apply: Vec<(u16, bool)> = if requested.is_empty() {
            self.saved_modes.clone()
        } else {
            requested
                .iter()
                .filter_map(|m| self.saved_modes.iter().rev().find(|(sm, _)| sm == m).copied())
                .collect()
        };
        for (mode, on) in to_apply {
            if self.decrqm_status(true, mode) != 0 {
                self.apply_private_mode(mode, on);
            }
        }
    }

    fn rect_erase(&mut self, t: usize, l: usize, b: usize, r: usize) {
        let bg = self.bg;
        let cols = self.cols();
        let s = self.screen_mut();
        for y in t..=b {
            s.clear_wide_at(y, l, bg);
            s.clear_wide_at(y, r, bg);
            for x in l..=r {
                s.cells[y * cols + x] = Cell::blank(bg);
            }
            s.normalize_row(y, bg);
        }
    }

    fn rect_erase_selective(&mut self, t: usize, l: usize, b: usize, r: usize) {
        let bg = self.bg;
        let s = self.screen_mut();
        for y in t..=b {
            for x in l..=r {
                erase_cell_selective(s, y, x, bg);
            }
            s.normalize_row(y, bg);
        }
    }

    fn rect_fill(&mut self, ch: char, t: usize, l: usize, b: usize, r: usize) {
        let w = UnicodeWidthChar::width(ch).unwrap_or(1).clamp(1, 2);
        let attrs = self.attrs;
        let fg = self.fg;
        let bg = self.bg;
        let link = self.current_link;
        let ul = self.cell_ul();
        let cols = self.cols();
        let s = self.screen_mut();
        for y in t..=b {
            s.clear_wide_at(y, l, bg);
            s.clear_wide_at(y, r, bg);
            let mut x = l;
            while x <= r {
                let i = y * cols + x;
                if w == 2 {
                    if x < r {
                        s.cells[i] = Cell {
                            ch_attrs: ch as u32 | attrs | A_WIDE,
                            fg,
                            bg,
                            link,
                            cluster: 0,
                            ul_color: ul,
                        };
                        s.cells[i + 1] = Cell {
                            ch_attrs: A_WIDECONT | (b' ' as u32) | attrs,
                            fg,
                            bg,
                            link,
                            cluster: 0,
                            ul_color: 0,
                        };
                        x += 2;
                        continue;
                    }
                    s.cells[i] = Cell::blank(bg);
                } else {
                    s.cells[i] = Cell {
                        ch_attrs: ch as u32 | attrs,
                        fg,
                        bg,
                        link,
                        cluster: 0,
                        ul_color: ul,
                    };
                }
                x += 1;
            }
            s.normalize_row(y, bg);
        }
    }

    fn rect_copy(&mut self, src: (usize, usize, usize, usize), dst_top: usize, dst_left: usize) {
        let rows = self.rows();
        let cols = self.cols();
        if dst_top >= rows || dst_left >= cols {
            return;
        }
        let (t, l, b, r) = src;
        let dh = b - t + 1;
        let dw = r - l + 1;
        let mut snap = Vec::with_capacity(dh * dw);
        {
            let s = self.screen();
            for y in t..=b {
                snap.extend_from_slice(&s.row(y)[l..=r]);
            }
        }
        let bg = self.bg;
        let s = self.screen_mut();
        for sy in 0..dh {
            let dy = dst_top + sy;
            if dy >= rows {
                break;
            }
            let end_x = (dst_left + dw - 1).min(cols - 1);
            s.clear_wide_at(dy, dst_left, bg);
            s.clear_wide_at(dy, end_x, bg);
            for sx in 0..dw {
                let dx = dst_left + sx;
                if dx >= cols {
                    break;
                }
                s.cells[dy * cols + dx] = snap[sy * dw + sx];
            }
            s.normalize_row(dy, bg);
        }
    }

    fn csi(&mut self, params: &Params, intermediates: &[u8], action: char) {
        let slices: Vec<&[u16]> = params.iter().collect();
        let private = intermediates.first() == Some(&b'?');
        if action == 'c' && intermediates.first() == Some(&b'>') {
            // Secondary DA (VT220+); report a simple xterm-compatible identity.
            self.replies.extend_from_slice(b"\x1b[>0;95;0c");
            return;
        }
        let n = |idx: usize, def: usize| -> usize {
            match slices.get(idx) {
                Some(s) => {
                    let v = s[0] as usize;
                    if v == 0 {
                        def
                    } else {
                        v
                    }
                }
                None => def,
            }
        };
        let count = |idx: usize| -> usize {
            match slices.get(idx) {
                Some(s) => s[0].max(1) as usize,
                None => 1,
            }
        };
        let rows = self.rows();
        let cols = self.cols();
        if intermediates == b"$" {
            match action {
                'z' | '{' => {
                    let args = (
                        pval(&slices, 0, 1),
                        pval(&slices, 1, 1),
                        pval(&slices, 2, rows),
                        pval(&slices, 3, cols),
                    );
                    if let Some((t, l, b, r)) = rect_bounds(rows, cols, args.0, args.1, args.2, args.3) {
                        if action == 'z' {
                            self.rect_erase(t, l, b, r);
                        } else {
                            self.rect_erase_selective(t, l, b, r);
                        }
                    }
                    return;
                }
                'x' => {
                    let ch = char::from_u32(pval(&slices, 0, b' ' as usize) as u32).unwrap_or(' ');
                    let args = (
                        pval(&slices, 1, 1),
                        pval(&slices, 2, 1),
                        pval(&slices, 3, rows),
                        pval(&slices, 4, cols),
                    );
                    if let Some((t, l, b, r)) = rect_bounds(rows, cols, args.0, args.1, args.2, args.3) {
                        self.rect_fill(ch, t, l, b, r);
                    }
                    return;
                }
                'v' => {
                    let args = (
                        pval(&slices, 0, 1),
                        pval(&slices, 1, 1),
                        pval(&slices, 2, rows),
                        pval(&slices, 3, cols),
                    );
                    if let Some(src) = rect_bounds(rows, cols, args.0, args.1, args.2, args.3) {
                        let dst_top = pval(&slices, 6, 1);
                        let dst_left = pval(&slices, 7, 1);
                        self.rect_copy(src, dst_top - 1, dst_left - 1);
                    }
                    return;
                }
                _ => {}
            }
        }
        if intermediates == b"*" && action == 'y' {
            // DECRQCRA: checksum rectangular area.
            let id = slices.first().and_then(|sl| sl.first()).copied().unwrap_or(0);
            let args = (
                pval(&slices, 2, 1),
                pval(&slices, 3, 1),
                pval(&slices, 4, rows),
                pval(&slices, 5, cols),
            );
            if let Some((t, l, b, r)) = rect_bounds(rows, cols, args.0, args.1, args.2, args.3) {
                let mut sum: u32 = 0;
                let s = self.screen();
                for y in t..=b {
                    for x in l..=r {
                        sum = sum.wrapping_add(s.cells[y * cols + x].ch() as u32);
                    }
                }
                let reply = format!("\x1bP{}!~{:04X}\x1b\\", id, sum & 0xFFFF);
                self.replies.extend_from_slice(reply.as_bytes());
            }
            return;
        }
        if action == 'q' && intermediates == b"\"" {
            // DECSCA: select character protection attribute.
            let v = slices.first().and_then(|sl| sl.first()).copied().unwrap_or(0);
            self.protected = v == 1;
            return;
        }
        if action == 'q' && intermediates == b">" {
            let reply = format!("\x1bP>|vesper {}\x1b\\", env!("CARGO_PKG_VERSION"));
            self.replies.extend_from_slice(reply.as_bytes());
            return;
        }
        if action == 'q' && intermediates == b" " {
            let style = n(0, 0) as u8;
            self.cursor_style = if style <= 6 { style } else { 0 };
            return;
        }
        if action == 'm' && intermediates == b"?" {
            // XTQMODKEYS: query the current modifyOtherKeys setting.
            let code = slices.first().and_then(|s| s.first()).copied().unwrap_or(0);
            if code == 4 {
                let reply = format!("\x1b[>4;{}m", self.modify_other_keys);
                self.replies.extend_from_slice(reply.as_bytes());
                return;
            }
        }
        if action == 'm' && intermediates == b">" {
            // xterm modifyOtherKeys: CSI > 4 ; 2 m enables format 2.
            let code = slices.first().and_then(|s| s.first()).copied().unwrap_or(0);
            if code == 4 {
                let mode = slices.get(1).and_then(|s| s.first()).copied().unwrap_or(0);
                self.modify_other_keys = match mode {
                    0 => 0,
                    1 => 1,
                    _ => 2,
                };
                return;
            }
        }
        if action == 'u' {
            let first = slices.first().and_then(|s| s.first()).copied().unwrap_or(0) as u32;
            if intermediates == b"?" {
                let reply = format!("\x1b[?{}u", self.kitty_flags);
                self.replies.extend_from_slice(reply.as_bytes());
                return;
            }
            match intermediates.first() {
                Some(b'>') => {
                    self.kitty_stack.push(self.kitty_flags);
                    self.kitty_flags = first;
                    return;
                }
                Some(b'<') => {
                    let num = if first == 0 { 1 } else { first };
                    for _ in 0..num {
                        if let Some(f) = self.kitty_stack.pop() {
                            self.kitty_flags = f;
                        }
                    }
                    return;
                }
                Some(b'=') => {
                    let mode = n(1, 1);
                    match mode {
                        1 => self.kitty_flags = first,
                        2 => self.kitty_flags |= first,
                        3 => self.kitty_flags &= !first,
                        _ => {}
                    }
                    return;
                }
                _ => {}
            }
        }
        match action {
            'A' => {
                let s = self.screen_mut();
                let top = if s.cy >= s.scroll_top { s.scroll_top } else { 0 };
                s.cy = s.cy.saturating_sub(count(0)).max(top);
                s.wrap_pending = false;
            }
            'B' | 'e' => {
                let s = self.screen_mut();
                let bottom = if s.cy <= s.scroll_bottom { s.scroll_bottom } else { rows - 1 };
                s.cy = (s.cy + count(0)).min(bottom);
                s.wrap_pending = false;
            }
            'C' | 'a' => {
                let margins = self.left_right_margin;
                let s = self.screen_mut();
                let max_x = if margins && s.cx <= s.margin_right { s.margin_right } else { cols - 1 };
                s.cx = (s.cx + count(0)).min(max_x);
                s.wrap_pending = false;
            }
            'D' => {
                let margins = self.left_right_margin;
                let s = self.screen_mut();
                let min_x = if margins && s.cx <= s.margin_right { s.margin_left } else { 0 };
                s.cx = s.cx.saturating_sub(count(0)).max(min_x);
                s.wrap_pending = false;
            }
            'E' => {
                let margins = self.left_right_margin;
                let s = self.screen_mut();
                s.cy = (s.cy + count(0)).min(rows - 1);
                s.cx = if margins { s.margin_left } else { 0 };
                s.wrap_pending = false;
            }
            'F' => {
                let margins = self.left_right_margin;
                let s = self.screen_mut();
                s.cy = s.cy.saturating_sub(count(0));
                s.cx = if margins { s.margin_left } else { 0 };
                s.wrap_pending = false;
            }
            'G' | '`' => {
                let margins = self.left_right_margin;
                let s = self.screen_mut();
                let col = (n(0, 1) - 1).min(cols - 1);
                s.cx = if margins { col.clamp(s.margin_left, s.margin_right) } else { col };
                s.wrap_pending = false;
            }
            'd' => {
                let base = if self.screen().origin { self.screen().scroll_top } else { 0 };
                let s = self.screen_mut();
                s.cy = (base + n(0, 1) - 1).min(rows - 1);
                s.wrap_pending = false;
            }
            'H' | 'f' => {
                let margins = self.left_right_margin;
                let origin = self.screen().origin;
                let base = if origin { self.screen().scroll_top } else { 0 };
                let r = n(0, 1) - 1;
                let c = n(1, 1) - 1;
                let s = self.screen_mut();
                s.cy = (base + r).min(rows - 1);
                s.cx = if margins {
                    if origin {
                        (s.margin_left + c).min(s.margin_right)
                    } else {
                        c.min(cols - 1).clamp(s.margin_left, s.margin_right)
                    }
                } else {
                    c.min(cols - 1)
                };
                s.wrap_pending = false;
            }
            'J' => {
                let mode = n(0, 0);
                let (cx, cy) = self.cursor();
                let bg = self.bg;
                match mode {
                    0 => {
                        let s = self.screen_mut();
                        for x in cx..cols {
                            erase_cell_selective(s, cy, x, bg);
                        }
                        s.normalize_row(cy, bg);
                        for y in cy + 1..rows {
                            for x in 0..cols {
                                erase_cell_selective(s, y, x, bg);
                            }
                            s.normalize_row(y, bg);
                        }
                    }
                    1 => {
                        let s = self.screen_mut();
                        for y in 0..cy {
                            for x in 0..cols {
                                erase_cell_selective(s, y, x, bg);
                            }
                            s.normalize_row(y, bg);
                        }
                        for x in 0..=cx.min(cols - 1) {
                            erase_cell_selective(s, cy, x, bg);
                        }
                        s.normalize_row(cy, bg);
                    }
                    2 => {
                        let s = self.screen_mut();
                        for y in 0..rows {
                            for x in 0..cols {
                                erase_cell_selective(s, y, x, bg);
                            }
                            s.normalize_row(y, bg);
                        }
                    }
                    3 => self.clear_scrollback(),
                    _ => {}
                }
            }
            'K' => {
                let mode = n(0, 0);
                let (cx, cy) = self.cursor();
                let bg = self.bg;
                let margins = self.left_right_margin;
                let s = self.screen_mut();
                let (start, end) = if margins {
                    (s.margin_left, s.margin_right)
                } else {
                    (0, cols - 1)
                };
                match mode {
                    0 => {
                        for x in cx..=end {
                            erase_cell_selective(s, cy, x, bg);
                        }
                    }
                    1 => {
                        for x in start..=cx {
                            erase_cell_selective(s, cy, x, bg);
                        }
                    }
                    2 => {
                        for x in start..=end {
                            erase_cell_selective(s, cy, x, bg);
                        }
                    }
                    _ => {}
                }
                s.normalize_row(cy, bg);
            }
            'L' => {
                let cnt = count(0);
                let (cy, top, bottom) = {
                    let s = self.screen();
                    (s.cy, s.scroll_top, s.scroll_bottom)
                };
                if cy >= top && cy <= bottom {
                    let saved = (self.screen().scroll_top, self.screen().scroll_bottom);
                    {
                        let s = self.screen_mut();
                        s.scroll_top = cy;
                        s.scroll_bottom = bottom;
                    }
                    self.scroll_down_region_only(cnt);
                    let s = self.screen_mut();
                    s.scroll_top = saved.0;
                    s.scroll_bottom = saved.1;
                }
            }
            'M' => {
                let cnt = count(0);
                let (cy, top, bottom) = {
                    let s = self.screen();
                    (s.cy, s.scroll_top, s.scroll_bottom)
                };
                if cy >= top && cy <= bottom {
                    let saved = (self.screen().scroll_top, self.screen().scroll_bottom);
                    {
                        let s = self.screen_mut();
                        s.scroll_top = cy;
                        s.scroll_bottom = bottom;
                    }
                    self.scroll_up_region_only(cnt);
                    let s = self.screen_mut();
                    s.scroll_top = saved.0;
                    s.scroll_bottom = saved.1;
                }
            }
            'P' => {
                let (cx, cy) = self.cursor();
                let bg = self.bg;
                let margins = self.left_right_margin;
                let s = self.screen_mut();
                let start = cy * cols;
                let region_end = if margins && cx >= s.margin_left && cx <= s.margin_right { s.margin_right + 1 } else { cols };
                let tail = region_end - cx;
                let cnt = count(0).min(tail);
                if cnt < tail {
                    s.cells.copy_within(start + cx + cnt..start + region_end, start + cx);
                }
                for x in (region_end - cnt)..region_end {
                    s.cells[start + x] = Cell::blank(bg);
                }
                s.normalize_row(cy, bg);
                s.wrap_pending = false;
            }
            '@' => {
                let (cx, cy) = self.cursor();
                let bg = self.bg;
                let margins = self.left_right_margin;
                let s = self.screen_mut();
                let start = cy * cols;
                let region_end = if margins && cx >= s.margin_left && cx <= s.margin_right { s.margin_right + 1 } else { cols };
                let tail = region_end - cx;
                let cnt = count(0).min(tail);
                if cnt < tail {
                    s.cells.copy_within(start + cx..start + region_end - cnt, start + cx + cnt);
                }
                for x in cx..cx + cnt {
                    s.cells[start + x] = Cell::blank(bg);
                }
                s.normalize_row(cy, bg);
                s.wrap_pending = false;
            }
            'X' => {
                let cnt = count(0);
                let (cx, cy) = self.cursor();
                let bg = self.bg;
                let margins = self.left_right_margin;
                let s = self.screen_mut();
                let start = cy * cols;
                let max_end = if margins && cx >= s.margin_left && cx <= s.margin_right { s.margin_right + 1 } else { cols };
                for x in cx..(cx + cnt).min(max_end) {
                    s.cells[start + x] = Cell::blank(bg);
                }
                s.normalize_row(cy, bg);
            }
            'Z' => {
                // Cursor backward tab using custom stops.
                let mut cx = self.screen().cx;
                for _ in 0..count(0) {
                    if cx == 0 {
                        break;
                    }
                    cx = prev_tabstop(&self.tabstops, cx - 1);
                }
                let s = self.screen_mut();
                s.cx = cx;
                s.wrap_pending = false;
            }
            'I' => {
                for _ in 0..count(0) {
                    self.tab();
                }
            }
            'S' => self.scroll_up_region_only(count(0)),
            'T' => self.scroll_down_region_only(count(0)),
            'r' if intermediates.is_empty() => {
                let top = n(0, 1) - 1;
                let bottom = n(1, rows) - 1;
                if top < bottom && bottom < rows {
                    let s = self.screen_mut();
                    s.scroll_top = top;
                    s.scroll_bottom = bottom;
                    // DECSTBM must not reset DECOM; home respecting origin mode.
                    s.cx = 0;
                    s.cy = if s.origin { top } else { 0 };
                    s.wrap_pending = false;
                }
            }
            's' if intermediates.is_empty() => {
                if self.left_right_margin {
                    let margins = self.left_right_margin;
                    let (l, r) = if margins { (n(0, 1), n(1, cols)) } else { (1, cols) };
                    self.set_left_right_margins(l, r);
                } else {
                    self.save_cursor();
                }
            }
            's' if private => self.xtsave(params),
            'r' if private => self.xtrestore(params),
            'u' if intermediates.is_empty() => self.restore_cursor(),
            'm' if intermediates.is_empty() => self.sgr(params),
            'h' => self.mode(params, private, true),
            'l' => self.mode(params, private, false),
            'n' => {
                let code = n(0, 0);
                match code {
                    5 => {
                        if private {
                            self.replies.extend_from_slice(b"\x1b[?0n");
                        } else {
                            self.replies.extend_from_slice(b"\x1b[0n");
                        }
                    }
                    6 => {
                        let (cx, cy) = self.cursor();
                        let reply = if private {
                            format!("\x1b[?{};{}R", cy + 1, cx + 1)
                        } else {
                            format!("\x1b[{};{}R", cy + 1, cx + 1)
                        };
                        self.replies.extend_from_slice(reply.as_bytes());
                    }
                    _ => {}
                }
            }
            'c' => {
                // DA1: advertise only what is actually implemented (VT220 + ANSI color).
                self.replies.extend_from_slice(b"\x1b[?62;22c");
            }
            'b' => {
                // REP: repeat last printed char
                if let Some(cell) = self.last_printed.take() {
                    let ch = cell.ch();
                    for _ in 0..count(0) {
                        self.puts(ch);
                    }
                    self.last_printed = Some(cell);
                }
            }
            'p' if intermediates.contains(&b'$') => {
                // DECRQM: report mode status (1=set, 2=reset, 0=not recognized).
                let mut out = String::new();
                for sl in &slices {
                    let mode = sl.first().copied().unwrap_or(0);
                    let status = self.decrqm_status(private, mode);
                    out.push_str(&format!("\x1b[{}{};{}$y", if private { "?" } else { "" }, mode, status));
                }
                self.replies.extend_from_slice(out.as_bytes());
            }
            't' if intermediates.is_empty() => {
                // XTWINOPS: answer size queries.
                let op = count(0);
                let (rows, cols) = (self.rows(), self.cols());
                match op {
                    18 => {
                        let reply = format!("\x1b[8;{};{}t", rows, cols);
                        self.replies.extend_from_slice(reply.as_bytes());
                    }
                    14 => {
                        let reply = format!(
                            "\x1b[4;{};{}t",
                            rows * self.cell_h_px as usize,
                            cols * self.cell_w_px as usize
                        );
                        self.replies.extend_from_slice(reply.as_bytes());
                    }
                    15 => {
                        let reply = format!(
                            "\x1b[5;{};{}t",
                            rows * self.cell_h_px as usize,
                            cols * self.cell_w_px as usize
                        );
                        self.replies.extend_from_slice(reply.as_bytes());
                    }
                    16 => {
                        let reply = format!("\x1b[6;{};{}t", self.cell_h_px, self.cell_w_px);
                        self.replies.extend_from_slice(reply.as_bytes());
                    }
                    19 => {
                        let reply = format!("\x1b[9;{};{}t", rows, cols);
                        self.replies.extend_from_slice(reply.as_bytes());
                    }
                    20 => {
                        let reply = format!("\x1b]L{}\x1b\\", self.title);
                        self.replies.extend_from_slice(reply.as_bytes());
                    }
                    21 => {
                        let reply = format!("\x1b]l{}\x1b\\", self.title);
                        self.replies.extend_from_slice(reply.as_bytes());
                    }
                    22 => {
                        if self.title_stack.len() >= 10 {
                            self.title_stack.remove(0);
                        }
                        self.title_stack.push(self.title.clone());
                    }
                    23 => {
                        if let Some(prev) = self.title_stack.pop() {
                            self.title = prev;
                        }
                    }
                    _ => {}
                }
            }
            'p' if intermediates == b"!" => {
                // DECSTR soft reset.
                self.sgr_reset();
                self.fg = C_DEFAULT;
                self.bg = C_DEFAULT;
                self.app_cursor = false;
                self.app_keypad = false;
                self.newline_mode = false;
                self.backspace_bs = false;
                self.protected = false;
                self.pointer_shape = PointerShape::Default;
                self.charsets = [0; 4];
                self.gl = 0;
                self.single_shift = None;
                self.modify_other_keys = 0;
                self.reverse_video = false;
                self.reverse_wrap = false;
                self.alternate_scroll = true;
                self.left_right_margin = false;
                self.tabstops = default_tabstops(cols);
                let s = self.screen_mut();
                s.insert = false;
                s.origin = false;
                s.autowrap = true;
                s.scroll_top = 0;
                s.scroll_bottom = rows.saturating_sub(1);
                s.margin_left = 0;
                s.margin_right = cols - 1;
                s.cx = 0;
                s.cy = 0;
                s.wrap_pending = false;
            }
            'g' if intermediates.is_empty() => {
                let mode = slices.first().and_then(|sl| sl.first()).copied().unwrap_or(0);
                match mode {
                    0 => {
                        let cx = self.screen().cx;
                        if cx < self.tabstops.len() {
                            self.tabstops[cx] = false;
                        }
                    }
                    3 => self.tabstops.fill(false),
                    _ => {}
                }
            }
            'q' | 't' | 'p' | '!' | '~' => {}
            _ => {}
        }
    }

    fn decrqm_status(&self, private: bool, mode: u16) -> u8 {
        if private {
            match mode {
                1048 | 1049 => return 2,
                1 | 5 | 6 | 7 | 12 | 25 | 45 | 47 | 66 | 67 | 69 | 1047 | 9 | 1000 | 1002
                | 1003 | 1004 | 1005 | 1006 | 1007 | 1015 | 1016 | 2004 | 2026 => {
                    return if self.private_mode_enabled(mode) { 1 } else { 2 };
                }
                _ => return 0,
            }
        }
        match mode {
            4 => if self.main.insert { 1 } else { 2 },
            20 => if self.newline_mode { 1 } else { 2 },
            _ => 0,
        }
    }

    fn scroll_up_region_only(&mut self, n: usize) {
        let bg = self.bg;
        if self.alt_active {
            scroll_region(self.alt.as_mut().unwrap(), n as isize, bg, true);
        } else {
            // Explicit CSI S scrolls do not add to scrollback.
            scroll_region(&mut self.main, n as isize, bg, true);
        }
    }

    fn scroll_down_region_only(&mut self, n: usize) {
        let bg = self.bg;
        let s = if self.alt_active { self.alt.as_mut().unwrap() } else { &mut self.main };
        scroll_region(s, n as isize, bg, false);
    }

    fn osc(&mut self, params: &[&[u8]]) {
        let Some(&cmd) = params.first() else { return };
        match cmd {
            b"0" | b"1" | b"2" => {
                if params.len() > 1 {
                    if params.len() == 2 && params[1] == b"?" {
                        let reply = format!("\x1b]l{}\x1b\\", self.title);
                        self.replies.extend_from_slice(reply.as_bytes());
                        return;
                    }
                    let mut s = String::new();
                    for (i, part) in params[1..].iter().enumerate() {
                        if i > 0 {
                            s.push(';');
                        }
                        s.push_str(&String::from_utf8_lossy(part));
                    }
                    self.title = s.chars().filter(|c| !c.is_control()).collect();
                }
            }
            b"8" => {
                // OSC 8 ; params ; URI ST
                let uri = params.get(2).map(|p| String::from_utf8_lossy(p).into_owned()).unwrap_or_default();
                if uri.is_empty() {
                    self.current_link = 0;
                } else {
                    let filtered: String = uri.chars().filter(|c| !c.is_control()).collect();
                    if self.link_uris.len() >= self.link_gc_at {
                        self.prune_links();
                        self.link_gc_at = (self.link_uris.len() * 2).max(4096);
                    }
                    let id = if let Some(i) = self.link_uris.iter().position(|s| *s == filtered) {
                        (i + 1) as u32
                    } else {
                        self.link_uris.push(filtered);
                        self.link_uris.len() as u32
                    };
                    self.current_link = id;
                }
            }
            b"9" => {
                if params.get(1).map(|p| *p == b"4").unwrap_or(false) {
                    let state = params.get(2).and_then(|p| String::from_utf8_lossy(p).parse::<u8>().ok()).unwrap_or(0);
                    let val = params.get(3).and_then(|p| String::from_utf8_lossy(p).parse::<u8>().ok()).unwrap_or(0).min(100);
                    self.progress = if state == 0 { None } else { Some((state, val)) };
                } else {
                    let body = params[1..].iter().map(|p| String::from_utf8_lossy(p).into_owned()).collect::<Vec<_>>().join(";");
                    let body: String = body.chars().filter(|c| !c.is_control()).collect();
                    if !body.is_empty() {
                        self.notifications.push(("vesper".into(), body));
                    }
                }
            }
            b"777" => {
                let sub = params.get(1).map(|p| String::from_utf8_lossy(p).into_owned()).unwrap_or_default();
                if sub == "notify" {
                    let title = params.get(2).map(|p| String::from_utf8_lossy(p).into_owned()).unwrap_or_else(|| "vesper".into());
                    let body = params.get(3).map(|p| String::from_utf8_lossy(p).into_owned()).unwrap_or_default();
                    let clean = |x: String| x.chars().filter(|c| !c.is_control()).collect::<String>();
                    self.notifications.push((clean(title), clean(body)));
                }
            }
            b"1337" => {
                let joined = params[1..]
                    .iter()
                    .map(|p| String::from_utf8_lossy(p).into_owned())
                    .collect::<Vec<_>>()
                    .join(";");
                if let Some(rest) = joined.strip_prefix("Notify=") {
                    let (title, body) = rest.split_once(';').unwrap_or(("vesper", rest));
                    let clean = |s: &str| s.chars().filter(|c| !c.is_control()).collect::<String>();
                    self.notifications.push((clean(title), clean(body)));
                } else if joined.starts_with("SetMark") {
                    let line = self.scrollback.len() + self.cursor().1;
                    if self.marks.last().copied() != Some(line) {
                        self.marks.push(line);
                        self.marks.sort_unstable();
                        self.marks.dedup();
                    }
                } else if let Some(rest) = joined.strip_prefix("SetUserVar=") {
                    if let Some((name, b64)) = rest.split_once('=') {
                        if let Some(raw) = base64_decode(b64) {
                            let value = String::from_utf8_lossy(&raw);
                            let clean_name: String = name.chars().filter(|c| !c.is_control()).collect();
                            let clean_val: String = value.chars().filter(|c| !c.is_control()).collect();
                            self.set_user_var(clean_name.trim(), &clean_val);
                        }
                    }
                } else if let Some(rest) = joined.strip_prefix("SetBadgeFormat=") {
                    if let Some(raw) = base64_decode(rest) {
                        let clean: String = String::from_utf8_lossy(&raw).chars().filter(|c| !c.is_control()).collect();
                        self.badge_format = if clean.is_empty() {
                            None
                        } else {
                            Some(clean.chars().take(256).collect())
                        };
                    }
                } else if let Some(pos) = joined.find("File=") {
                    let rest = &joined[pos + 5..];
                    if let Some(colon) = rest.rfind(':') {
                        let args = &rest[..colon];
                        let payload = &rest[colon + 1..];
                        if let Some(bytes) = base64_decode(payload) {
                            if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                                if let Some((w, h)) = decoded_png_dims(&bytes) {
                                    let arg_val = |key: &str| -> Option<&str> {
                                        args.split(';').find_map(|a| a.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
                                    };
                                    let dim = |key: &str, total: usize, px: usize, cell_px: usize| -> Option<usize> {
                                        let v = arg_val(key)?;
                                        if v.ends_with('%') {
                                            let p: f32 = v.trim_end_matches('%').parse().ok()?;
                                            Some(((total as f32 * p / 100.0).round() as usize).max(1))
                                        } else if let Some(pxv) = v.strip_suffix("px") {
                                            let n: usize = pxv.parse().ok()?;
                                            Some((n / cell_px.max(1)).max(1))
                                        } else if v == "auto" || v.is_empty() {
                                            None
                                        } else {
                                            let n: usize = v.parse().ok()?;
                                            let _ = px;
                                            Some((n / cell_px.max(1)).max(1))
                                        }
                                    };
                                    let cols = dim("width", self.cols(), w, self.cell_w_px as usize).unwrap_or((w / 8).max(1));
                                    let rows = dim("height", self.rows(), h, self.cell_h_px as usize).unwrap_or((h / 16).max(1));
                                    let data_id = self.image_data.len() as u32 + 1;
                                    let id = self.image_next_id;
                                    self.image_next_id += 1;
                                    self.image_data.push(bytes);
                                    let line = self.scrollback.len() + self.cursor().1;
                                    let col = self.cursor().0;
                                    self.images.push(ImagePlacement {
                                        id,
                                        placement_id: 0,
                                        data_id,
                                        line,
                                        col,
                                        cell_w: cols.clamp(1, 4096),
                                        cell_h: rows.clamp(1, 4096),
                                        z: 0,
                                        src_x: 0,
                                        src_y: 0,
                                        src_w: 0,
                                        src_h: 0,
                                        parent_id: 0,
                                        parent_placement_id: 0,
                                        rel_h: 0,
                                        rel_v: 0,
                                    });
                                    self.image_revision = self.image_revision.wrapping_add(1);
                                }
                            }
                        }
                    }
                }
            }
            b"22" => {
                match params.get(1) {
                    Some(raw) => {
                        let name = String::from_utf8_lossy(raw);
                        if name.trim().is_empty() {
                            self.pointer_shape = PointerShape::Default;
                        } else if let Some(shape) = PointerShape::from_name(&name) {
                            self.pointer_shape = shape;
                        }
                    }
                    None => self.pointer_shape = PointerShape::Default,
                }
            }
            b"52" => {
                // OSC 52 ; target ; base64 payload (or ? query)
                let target_raw = params.get(1).map(|p| String::from_utf8_lossy(p)).unwrap_or_default();
                let target = if target_raw.starts_with('p') { 'p' } else { 'c' };
                let payload = params.get(2).map(|p| String::from_utf8_lossy(p)).unwrap_or_default();
                if payload == "?" {
                    self.clipboard_queries.push(target);
                } else if let Some(bytes) = base64_decode(&payload) {
                    if bytes.len() <= 1024 * 1024 {
                        self.clipboard_writes.push((target, bytes));
                    }
                }
            }
            b"133" | b"633" => {
                // FinalTerm / iTerm2 shell integration prompt marks with optional
                // key=value metadata (aid, cmdline, exit) and command extraction
                // between B and C marks.
                let sub = params.get(1).map(|p| String::from_utf8_lossy(p)).unwrap_or_default();
                if let Some(kind) = sub.chars().next() {
                    if matches!(kind, 'A' | 'B' | 'C' | 'D') && !self.alt_active {
                        let mut exit_code: Option<i32> = None;
                        let mut cmdline: Option<String> = None;
                        let mut aid: Option<u32> = None;
                        let mut cwd: Option<String> = None;
                        let mut user: Option<String> = None;
                        let mut host: Option<String> = None;
                        for p in params.iter().skip(2) {
                            let text = String::from_utf8_lossy(p);
                            for tok in text.split(';') {
                                let tok = tok.trim();
                                if tok.is_empty() {
                                    continue;
                                }
                                if let Some((k, v)) = tok.split_once('=') {
                                    let val = v.trim();
                                    match k.trim().to_ascii_lowercase().as_str() {
                                        "cmdline" | "command" | "cmd" => {
                                            let clean: String = val.chars().filter(|c| !c.is_control()).collect();
                                            if !clean.is_empty() {
                                                cmdline = Some(clean);
                                            }
                                        }
                                        "aid" => {
                                            if let Ok(n) = val.parse::<u32>() {
                                                aid = Some(n);
                                            }
                                        }
                                        "exit" | "exit_code" | "status" => {
                                            if let Ok(n) = val.parse::<i32>() {
                                                exit_code = Some(n);
                                            }
                                        }
                                        "cwd" | "dir" | "pwd" => {
                                            let clean: String = val.chars().filter(|c| !c.is_control()).collect();
                                            if !clean.is_empty() {
                                                cwd = Some(crate::util::percent_decode(&clean));
                                            }
                                        }
                                        "user" | "username" => {
                                            let clean: String = val.chars().filter(|c| !c.is_control()).collect();
                                            if !clean.is_empty() {
                                                user = Some(clean);
                                            }
                                        }
                                        "host" | "hostname" => {
                                            let clean: String = val.chars().filter(|c| !c.is_control()).collect();
                                            if !clean.is_empty() {
                                                host = Some(clean);
                                            }
                                        }
                                        _ => {}
                                    }
                                } else if kind == 'D' && exit_code.is_none() {
                                    if let Ok(n) = tok.parse::<i32>() {
                                        exit_code = Some(n);
                                    }
                                }
                            }
                        }
                        let (cx, cy) = self.cursor();
                        let line = self.scrollback.len() + cy;
                        match kind {
                            'A' => {
                                self.prompt_aid = aid;
                                self.prompt_cmd_start = None;
                            }
                            'B' => {
                                self.prompt_cmd_start = Some((line, cx));
                            }
                            'C' | 'D' => {
                                if cmdline.is_none() {
                                    if let Some(start) = self.prompt_cmd_start.take() {
                                        let end = if cx > 0 {
                                            (line, cx - 1)
                                        } else if line > start.0 {
                                            let prev = line - 1;
                                            let last = self.line_cells(prev).map(|c| c.len().saturating_sub(1)).unwrap_or(0);
                                            (prev, last)
                                        } else {
                                            start
                                        };
                                        let text = self.extract_cells_range(start, end);
                                        if !text.is_empty() {
                                            cmdline = Some(text);
                                        }
                                    }
                                }
                                if kind == 'D' && cmdline.is_none() {
                                    cmdline = self.last_cmdline.clone();
                                }
                                if kind == 'C' {
                                    if let Some(c) = &cmdline {
                                        if !c.is_empty() {
                                            self.last_cmdline = Some(c.clone());
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                        let mark_aid = aid.or(self.prompt_aid);
                        if kind == 'D' {
                            self.prompt_aid = None;
                        }
                        if cwd.is_none() {
                            cwd = self.cwd.clone();
                        }
                        self.prompt_marks.push(PromptMark {
                            line,
                            kind,
                            exit_code,
                            cmdline,
                            aid: mark_aid,
                            cwd,
                            user,
                            host,
                            ts_ms: self.anim_now_ms,
                        });
                    }
                }
            }
            b"4" => {
                // Palette index queries/sets: OSC 4;idx;spec;idx;spec...
                let mut i = 1;
                while i + 1 < params.len() {
                    let idx = String::from_utf8_lossy(params[i]).trim().parse::<usize>().ok();
                    let spec = String::from_utf8_lossy(params[i + 1]);
                    if let Some(idx) = idx.filter(|&n| n < 256) {
                        if spec == "?" {
                            let rgb = self.palette_override[idx].unwrap_or_else(|| default_palette_rgb(idx));
                            let reply = format!("\x1b]4;{};rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x1b\\", idx, (rgb >> 16) & 0xff, (rgb >> 16) & 0xff, (rgb >> 8) & 0xff, (rgb >> 8) & 0xff, rgb & 0xff, rgb & 0xff);
                            self.replies.extend_from_slice(reply.as_bytes());
                        } else if let Some(rgb) = parse_osc_rgb(&spec) {
                            self.palette_override[idx] = Some(rgb);
                        }
                    }
                    i += 2;
                }
            }
            b"104" => {
                if params.len() == 1 {
                    self.palette_override = [None; 256];
                } else {
                    for p in &params[1..] {
                        if let Ok(idx) = String::from_utf8_lossy(p).trim().parse::<usize>() {
                            if idx < 256 {
                                self.palette_override[idx] = None;
                            }
                        }
                    }
                }
            }
            b"7" => {
                if params.len() > 1 {
                    let s = String::from_utf8_lossy(params[1]);
                    if let Some(rest) = s.strip_prefix("file://") {
                        if let Some(i) = rest.find('/') {
                            self.cwd = Some(crate::util::percent_decode(&rest[i..]));
                        }
                    }
                }
            }
            b"10" | b"11" | b"12" => {
                if params.len() > 1 {
                    let arg = String::from_utf8_lossy(params[1]);
                    let is_fg = cmd == b"10";
                    let is_bg = cmd == b"11";
                    if arg == "?" {
                        let rgb = if is_fg {
                            self.query_fg
                        } else if is_bg {
                            self.query_bg
                        } else {
                            self.cursor_override.unwrap_or(self.query_fg)
                        };
                        let r = (rgb >> 16) & 0xff;
                        let g = (rgb >> 8) & 0xff;
                        let b = rgb & 0xff;
                        let reply = format!("\x1b]{};rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x1b\\", String::from_utf8_lossy(cmd), r, r, g, g, b, b);
                        self.replies.extend_from_slice(reply.as_bytes());
                    } else if let Some(rgb) = parse_osc_rgb(&arg) {
                        if is_fg {
                            self.query_fg = rgb;
                            self.fg_explicit = true;
                        } else if is_bg {
                            self.query_bg = rgb;
                            self.bg_explicit = true;
                        } else {
                            self.cursor_override = Some(rgb);
                        }
                    }
                }
            }
            b"110" => {
                // Reset foreground to the active theme default.
                self.query_fg = self.theme_fg;
                self.fg_explicit = false;
            }
            b"111" => {
                // Reset background to the active theme default.
                self.query_bg = self.theme_bg;
                self.bg_explicit = false;
            }
            b"112" => {
                self.cursor_override = None;
            }
            _ => {}
        }
    }
}

fn is_trim_blank(c: &Cell) -> bool {
    !c.is_pad()
        && c.ch() == ' '
        && c.fg == C_DEFAULT
        && c.bg == C_DEFAULT
        && !c.is_widecont()
        && (c.attrs() & !A_WRAPPED) == 0
}

fn set_flag(mode: &mut u8, bit: u8, enable: bool) {
    if enable {
        *mode |= bit;
    } else {
        *mode &= !bit;
    }
}

fn scroll_region(s: &mut Screen, n: isize, bg: u32, up: bool) {
    let top = s.scroll_top.min(s.rows - 1);
    let bottom = s.scroll_bottom.min(s.rows - 1);
    if top > bottom {
        return;
    }
    let region = bottom - top + 1;
    let cnt = (n.unsigned_abs()).min(region);
    if cnt == 0 {
        return;
    }
    let cols = s.cols;
    let start = top * cols;
    let end = (bottom + 1) * cols;
    if up {
        s.cells.copy_within(start + cnt * cols..end, start);
        for y in (bottom + 1 - cnt)..=bottom {
            s.clear_row(y, bg);
        }
    } else {
        s.cells.copy_within(start..end - cnt * cols, start + cnt * cols);
        for y in top..(top + cnt) {
            s.clear_row(y, bg);
        }
    }
}

fn resize_screen(s: &mut Screen, cols: usize, rows: usize, bg: u32) {
    let old_cols = s.cols;
    let old_rows = s.rows;
    let mut cells = vec![Cell::blank(bg); cols * rows];
    let copy_rows = old_rows.min(rows);
    let copy_cols = old_cols.min(cols);
    for y in 0..copy_rows {
        let src = y * old_cols;
        let dst = y * cols;
        cells[dst..dst + copy_cols].copy_from_slice(&s.cells[src..src + copy_cols]);
    }
    s.cells = cells;
    s.cols = cols;
    s.rows = rows;
    s.scroll_top = 0;
    s.scroll_bottom = rows - 1;
    s.margin_left = 0;
    s.margin_right = cols.saturating_sub(1);
    s.cx = s.cx.min(cols - 1);
    s.cy = s.cy.min(rows - 1);
    if s.cx == cols - 1 {
        s.wrap_pending = false;
    }
    for y in 0..rows {
        s.normalize_row(y, bg);
    }
}

fn default_palette_rgb(i: usize) -> u32 {
    const BASE: [u32; 16] = [
        0x1e2127, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xabb2bf,
        0x5c6370, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xffffff,
    ];
    if i < 16 {
        return BASE[i];
    }
    if i < 232 {
        let levels = [0u8, 95, 135, 175, 215, 255];
        let n = i - 16;
        let r = levels[n / 36] as u32;
        let g = levels[(n / 6) % 6] as u32;
        let b = levels[n % 6] as u32;
        return (r << 16) | (g << 8) | b;
    }
    let v = (8 + (i - 232) * 10) as u32;
    (v << 16) | (v << 8) | v
}

fn parse_extended_color(slices: &[&[u16]], i: usize) -> (Option<u32>, usize) {
    let p = slices[i];
    // Colon form: single slice [38, 5, n] or [38, 2, r, g, b] / [38, 2, cs, r, g, b]
    if p.len() > 1 {
        match p.get(1).copied().unwrap_or(0) {
            5 => {
                if let Some(&n) = p.get(2) {
                    return (Some(color_indexed((n & 0xff) as u8)), 0);
                }
            }
            2 => {
                let off = if p.len() >= 6 { 3 } else { 2 };
                if p.len() >= off + 3 {
                    let r = (p[off] & 0xff) as u8;
                    let g = (p[off + 1] & 0xff) as u8;
                    let b = (p[off + 2] & 0xff) as u8;
                    return (Some(color_rgb(r, g, b)), 0);
                }
            }
            _ => {}
        }
        return (None, 0);
    }
    let kind = slices.get(i + 1).map(|s| s[0]).unwrap_or(0);
    match kind {
        5 => {
            if let Some(s) = slices.get(i + 2) {
                return (Some(color_indexed((s[0] & 0xff) as u8)), 2);
            }
            (None, 1)
        }
        2 => {
            if i + 4 < slices.len() {
                let r = (slices[i + 2][0] & 0xff) as u8;
                let g = (slices[i + 3][0] & 0xff) as u8;
                let b = (slices[i + 4][0] & 0xff) as u8;
                return (Some(color_rgb(r, g, b)), 4);
            }
            (None, 1)
        }
        _ => (None, 1),
    }
}

impl Terminal {
    fn dcs_decrqss_reply(&mut self, req: &str) {
        let ok: Option<String> = match req.trim() {
            "m" => Some(self.sgr_report()),
            "r" => {
                let s = self.screen();
                Some(format!("{};{}r", s.scroll_top + 1, s.scroll_bottom + 1))
            }
            " q" => Some(format!("{} q", self.cursor_style)),
            "\"p" => Some("64;1\"p".into()),
            "\"q" => Some(format!("{}\"q", if self.protected { 1 } else { 0 })),
            _ => None,
        };
        let reply = match ok {
            Some(body) => format!("\x1bP1$r{}\x1b\\", body),
            None => "\x1bP0$r\x1b\\".into(),
        };
        self.replies.extend_from_slice(reply.as_bytes());
    }

    fn dcs_xtgettcap_reply(&mut self, body: &str) {
        let decode_hex = |h: &str| -> Option<String> {
            if h.len() % 2 != 0 {
                return None;
            }
            let mut out = Vec::with_capacity(h.len() / 2);
            for i in (0..h.len()).step_by(2) {
                out.push(u8::from_str_radix(&h[i..i + 2], 16).ok()?);
            }
            Some(String::from_utf8(out).ok()?)
        };
        let encode_hex = |s: &str| -> String {
            s.as_bytes().iter().map(|b| format!("{:02X}", b)).collect::<String>()
        };
        for tok in body.split(';').filter(|t| !t.is_empty()) {
            let Some(name) = decode_hex(tok.trim()) else { continue };
            let hexname = encode_hex(&name);
            let value: Option<&str> = match name.to_ascii_lowercase().as_str() {
                "tn" => Some("vesper"),
                "co" | "colors" => Some("256"),
                "rgb" => Some("8/8/8"),
                "cup" => Some("\x1b[%i;%jH"),
                "setaf" => Some("\x1b[38;5;%p1%dm"),
                "setab" => Some("\x1b[48;5;%p1%dm"),
                "kbs" => Some("\x7f"),
                "bel" => Some("\x07"),
                "smkx" => Some("\x1b[?1h\x1b="),
                "rmkx" => Some("\x1b[?1l\x1b>"),
                _ => None,
            };
            let reply = match value {
                Some(v) => format!("\x1bP1+r{hexname}={}\x1b\\", encode_hex(v)),
                None => format!("\x1bP0+r{hexname}\x1b\\"),
            };
            self.replies.extend_from_slice(reply.as_bytes());
        }
    }

    fn sgr_report(&self) -> String {
        let mut parts = vec!["0".to_string()];
        if self.attrs & A_BOLD != 0 { parts.push("1".into()); }
        if self.attrs & A_DIM != 0 { parts.push("2".into()); }
        if self.attrs & A_ITALIC != 0 { parts.push("3".into()); }
        if self.attrs & A_UNDERLINE != 0 {
            if self.underline_style > 1 { parts.push(format!("4:{}", self.underline_style)); } else { parts.push("4".into()); }
        }
        if self.attrs & A_BLINK != 0 { parts.push("5".into()); }
        if self.attrs & A_REVERSE != 0 { parts.push("7".into()); }
        if self.attrs & A_HIDDEN != 0 { parts.push("8".into()); }
        if self.attrs & A_STRIKE != 0 { parts.push("9".into()); }
        if self.overline { parts.push("53".into()); }
        let push_color = |parts: &mut Vec<String>, code: u32, c: u32| {
            match c & C_KIND_MASK {
                C_RGB => parts.push(format!("{};2;{};{};{}", code, (c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff)),
                C_INDEXED => parts.push(format!("{};5;{}", code, c & 0xff)),
                _ => {}
            }
        };
        push_color(&mut parts, 38, self.fg);
        push_color(&mut parts, 48, self.bg);
        format!("{}m", parts.join(";"))
    }

}

impl Perform for Terminal {
    fn print(&mut self, c: char) {
        self.puts(c);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x07 => self.bell = true,
            0x08 => self.backspace(),
            0x09 => self.tab(),
            0x0A..=0x0C => self.linefeed(),
            0x0D => self.carriage_return(),
            0x0E => self.gl = 1,
            0x0F => self.gl = 0,
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }
        self.csi(params, intermediates, action);
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if ignore {
            return;
        }
        if intermediates == b"#" && byte == b'8' {
            // DECALN: fill the screen with 'E' and home the cursor.
            let bg = self.bg;
            let s = self.screen_mut();
            for cell in s.cells.iter_mut() {
                *cell = Cell { ch_attrs: 'E' as u32, fg: C_DEFAULT, bg, link: 0, cluster: 0, ul_color: 0 };
            }
            s.cx = 0;
            s.cy = 0;
            s.wrap_pending = false;
            return;
        }
        if let Some(g) = match intermediates {
            b"(" => Some(0usize),
            b")" => Some(1),
            b"*" => Some(2),
            b"+" => Some(3),
            _ => None,
        } {
            match byte {
                b'B' => self.charsets[g] = 0,
                b'0' => self.charsets[g] = 1,
                b'A' => self.charsets[g] = 2,
                _ => {}
            }
            return;
        }
        if !intermediates.is_empty() {
            return;
        }
        match byte {
            b'N' => self.single_shift = Some(2),
            b'O' => self.single_shift = Some(3),
            b'n' => self.gl = 2,
            b'o' => self.gl = 3,
            b'7' => self.save_cursor(),
            b'8' => self.restore_cursor(),
            b'D' => self.linefeed(),
            b'E' => {
                self.carriage_return();
                self.linefeed();
            }
            b'H' => self.set_tabstop(),
            b'M' => self.reverse_index(),
            b'c' => self.reset(),
            b'=' => self.app_keypad = true,
            b'>' => self.app_keypad = false,
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        self.osc(params);
    }

    fn hook(&mut self, _params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        // DCS W : vesper PNG upload/place commands (base64 body).
        // DCS q : sixel/sixel passthrough; DCS $ q : DECRQSS subset.
        self.graphics_capture.clear();
        if intermediates == b"$" && action == 'q' {
            self.dcs_kind = b'R';
        } else if intermediates == b"+" && action == 'q' {
            self.dcs_kind = b'T';
        } else if intermediates.is_empty() {
            self.dcs_kind = match action {
                'W' => b'W',
                'q' => b'S',
                _ => 0,
            };
        } else {
            self.dcs_kind = 0;
        }
    }

    fn put(&mut self, byte: u8) {
        if self.dcs_kind != 0 && self.graphics_capture.len() < 16 * 1024 * 1024 {
            self.graphics_capture.push(byte);
        }
    }

    fn unhook(&mut self) {
        let kind = self.dcs_kind;
        self.dcs_kind = 0;
        if kind == 0 || self.graphics_capture.is_empty() {
            self.graphics_capture.clear();
            return;
        }
        let body = String::from_utf8_lossy(&self.graphics_capture).into_owned();
        self.graphics_capture.clear();
        if kind == b'R' {
            self.dcs_decrqss_reply(&body);
            return;
        }
        if kind == b'T' {
            self.dcs_xtgettcap_reply(&body);
            return;
        }
        if kind == b'S' {
            if let Some(bytes) = decode_sixel(body.as_bytes()) {
                let (w, h) = decoded_png_dims(&bytes).unwrap_or((1, 1));
                self.image_data.push(bytes);
                self.image_revision = self.image_revision.wrapping_add(1);
                let data_id = self.image_data.len() as u32;
                let sb = self.scrollback.len();
                let (cx, cy) = self.cursor();
                self.images.push(ImagePlacement {
                    id: self.image_next_id,
                    placement_id: 0,
                    data_id,
                    line: sb + cy,
                    col: cx,
                    cell_w: (w / 8).max(1),
                    cell_h: (h / 16).max(1),
                    z: 0,
                    src_x: 0,
                    src_y: 0,
                    src_w: 0,
                    src_h: 0,
                    parent_id: 0,
                    parent_placement_id: 0,
                    rel_h: 0,
                    rel_v: 0,
                });
                self.image_next_id += 1;
            }
            return;
        }
        let Some(bytes) = base64_decode(&body) else { return };
        if kind == b'q' {
            self.apply_kitty_graphics("", &bytes);
            return;
        }
        if bytes.len() < 6 || bytes.len() > 8 * 1024 * 1024 || bytes[0] != b'w' {
            return;
        }
        let cmd = bytes[1];
        let a = u16::from_le_bytes([bytes[2], bytes[3]]) as u32;
        let b = u16::from_le_bytes([bytes[4], bytes[5]]) as u32;
        match cmd {
            b'd' => {
                let payload = bytes[6..].to_vec();
                if a == 0 {
                    self.image_data.push(payload);
                } else {
                    let idx = a as usize;
                    if idx <= self.image_data.len() {
                        self.image_data[idx - 1] = payload;
                    } else {
                        self.image_data.resize(idx - 1, Vec::new());
                        self.image_data.push(payload);
                    }
                }
                self.image_revision = self.image_revision.wrapping_add(1);
            }
            b'p' => {
                if bytes.len() < 14 || self.image_data.is_empty() {
                    return;
                }
                let img_id = u32::from_le_bytes([bytes[6], bytes[7], bytes[8], 0]);
                let col = u16::from_le_bytes([bytes[9], bytes[10]]) as usize;
                let cw = u16::from_le_bytes([bytes[11], bytes[12]]) as usize;
                let ch = u16::from_le_bytes([bytes[13], bytes[14.min(bytes.len() - 1)]]) as usize;
                let sb = self.scrollback.len();
                let line = if b & 0x8000 != 0 {
                    sb + self.cursor().1 + (b & 0x7fff) as usize
                } else {
                    (b as usize).min(sb + self.rows().saturating_sub(1))
                };
                let data_id = a.max(1);
                if (data_id as usize) > self.image_data.len() {
                    return;
                }
                let id = if img_id == 0 {
                    let v = self.image_next_id;
                    self.image_next_id += 1;
                    v
                } else {
                    img_id
                };
                self.images.retain(|p| p.id != id);
                self.image_revision = self.image_revision.wrapping_add(1);
                self.images.push(ImagePlacement {
                    id,
                    placement_id: 0,
                    data_id,
                    line,
                    col,
                    cell_w: cw.clamp(1, 4096),
                    cell_h: ch.clamp(1, 4096),
                    z: 0,
                    src_x: 0,
                    src_y: 0,
                    src_w: 0,
                    src_h: 0,
                    parent_id: 0,
                    parent_placement_id: 0,
                    rel_h: 0,
                    rel_v: 0,
                });
            }
            b'c' => {
                if a == 0 {
                    self.images.clear();
                    if b == 1 {
                        self.image_data.clear();
                        self.image_anims.clear();
                        self.image_root_transient.clear();
                        self.image_virtual_dims.clear();
                        self.image_numbers.clear();
                    }
                } else {
                    self.images.retain(|p| p.id != a);
                    if b == 1 && (a as usize) <= self.image_data.len() {
                        self.image_data[a as usize - 1].clear();
                    }
                }
            }
            _ => {}
        }
    }


}

impl Terminal {
    fn kitty_palette(&self) -> [u32; 256] {
        let mut pal = [0u32; 256];
        for (i, slot) in pal.iter_mut().enumerate() {
            *slot = default_palette_rgb(i);
        }
        if self.bg_explicit {
            pal[248] = self.query_bg;
        }
        if self.fg_explicit {
            pal[249] = self.query_fg;
            pal[255] = self.query_fg;
        }
        for i in 0..16 {
            if let Some(c) = self.palette_override[i] {
                pal[i] = c;
            }
        }
        pal
    }

    fn kitty_reply(&mut self, id: u32, body: &str) {
        let head = if id != 0 { format!("i={};", id) } else { String::new() };
        self.replies.extend_from_slice(format!("\x1b_G{}{}\x1b\\", head, body).as_bytes());
    }

    fn kitty_query_reply(&mut self, c: &KittyCtrl) {
        if c.quiet == 2 {
            return;
        }
        let mut keys: Vec<String> = Vec::new();
        if c.id != 0 {
            keys.push(format!("i={}", c.id));
        }
        match c.feature {
            '\0' => {}
            'f' => {
                keys.push("e=f".into());
                keys.push("r=1".into());
                keys.push("X=1".into());
            }
            'a' => keys.push("e=a".into()),
            'c' => keys.push("e=c".into()),
            'T' => {
                keys.push("e=T".into());
                if c.unicode_query {
                    keys.push("U=1".into());
                }
            }
            other => {
                self.kitty_reply(c.id, &format!("EINVAL:unsupported feature e={}", other));
                return;
            }
        }
        let ctrl = if keys.is_empty() { String::new() } else { format!("{};", keys.join(",")) };
        self.kitty_reply(0, &format!("{}OK", ctrl));
    }

    fn kitty_anim_mut(&mut self, data_id: u32) -> Option<&mut KittyAnim> {
        if !self.image_anims.contains_key(&data_id) {
            let root = self.image_data.get(data_id.saturating_sub(1) as usize)?.clone();
            if root.is_empty() {
                return None;
            }
            self.image_anims.insert(data_id, KittyAnim {
                frames: vec![root],
                gaps: vec![0],
                current: 0,
                playing: false,
                mode: 3,
                loops_left: None,
                start_ms: self.anim_now_ms,
                transient: vec![self.image_root_transient.get(&data_id).copied().unwrap_or(false)],
            });
        }
        self.image_anims.get_mut(&data_id)
    }

    fn upload_kitty_frame(&mut self, c: &KittyCtrl, bytes: &[u8]) {
        if matches!(c.fmt, 8 | 16) {
            if c.id != 0 && c.quiet != 2 {
                self.kitty_reply(c.id, "EINVAL:Indexed formats do not support frames");
            }
            return;
        }
        let img_id = if c.id != 0 {
            c.id
        } else if c.image_number != 0 {
            self.image_numbers.get(&c.image_number).copied().unwrap_or(0)
        } else {
            0
        };
        let Some(&data_id) = self.image_ids.get(&img_id) else {
            if c.id != 0 && c.quiet != 2 {
                self.kitty_reply(c.id, "ENOENT:Unknown image id");
            }
            return;
        };
        let payload = match kitty_resolve_payload(c, bytes) {
            Some(v) => v,
            None => {
                if c.id != 0 && c.quiet != 2 {
                    self.kitty_reply(c.id, "EBADF:Failed to read image data");
                }
                return;
            }
        };
        let Some((png, _pw, _ph)) = kitty_image_bytes(c, &payload, &self.kitty_palette()) else {
            if c.id != 0 && c.quiet != 2 {
                self.kitty_reply(c.id, "EINVAL:Invalid frame data");
            }
            return;
        };
        let Some((_fw, _fh, _)) = decode_png_rgba_full(&png) else { return };
        let root = self.image_data.get(data_id.saturating_sub(1) as usize).cloned().unwrap_or_default();
        let Some((cw, ch, _root_rgba)) = decode_png_rgba_full(&root) else { return };
        let existing = self.image_anims.get(&data_id);
        let root_transient = self.image_root_transient.get(&data_id).copied().unwrap_or(false);
        let edit_frame = if c.rows > 0 { Some(c.rows - 1) } else { None };
        let bg_frame = if c.cols > 0 { Some(c.cols - 1) } else { None };
        let base_transient = edit_frame
            .or(bg_frame)
            .map(|idx| {
                existing
                    .and_then(|a| a.transient.get(idx).copied())
                    .unwrap_or_else(|| idx == 0 && root_transient)
            })
            .unwrap_or(false);
        let frame_transient = c.transient || base_transient;
        let (base_w, base_h) = if let Some(idx) = edit_frame {
            existing
                .and_then(|a| a.frames.get(idx))
                .and_then(|f| decoded_png_dims(f))
                .unwrap_or((cw, ch))
        } else if let Some(idx) = bg_frame {
            existing
                .and_then(|a| a.frames.get(idx))
                .and_then(|f| decoded_png_dims(f))
                .unwrap_or((cw, ch))
        } else {
            (cw, ch)
        };
        let mut canvas = vec![0u8; base_w * base_h * 4];
        let bg_source = edit_frame.or(bg_frame);
        if let Some(idx) = bg_source {
            if let Some(frame) = existing.and_then(|a| a.frames.get(idx)) {
                if let Some((bw, bh, rgba)) = decode_png_rgba_full(frame) {
                    if bw == base_w && bh == base_h {
                        canvas = rgba;
                    }
                }
            }
        } else if c.bg_color != 0 {
            let y = c.bg_color;
            let r = ((y >> 24) & 0xff) as u8;
            let g = ((y >> 16) & 0xff) as u8;
            let b = ((y >> 8) & 0xff) as u8;
            let a = (y & 0xff) as u8;
            for px in canvas.chunks_exact_mut(4) {
                px.copy_from_slice(&[r, g, b, a]);
            }
        }
        let Some((pw, ph, src_rgba)) = decode_png_rgba_full(&png) else { return };
        let ox = c.src_x.min(base_w);
        let oy = c.src_y.min(base_h);
        let copy_w = pw.min(base_w.saturating_sub(ox));
        let copy_h = ph.min(base_h.saturating_sub(oy));
        for py in 0..copy_h {
            for px in 0..copy_w {
                let si = (py * pw + px) * 4;
                let di = ((oy + py) * base_w + (ox + px)) * 4;
                let s = [src_rgba[si], src_rgba[si + 1], src_rgba[si + 2], src_rgba[si + 3]];
                if c.replace || s[3] == 255 {
                    canvas[di..di + 4].copy_from_slice(&s);
                } else if s[3] > 0 {
                    let sa = s[3] as u32;
                    let da = canvas[di + 3] as u32;
                    let out_a = sa + (da * (255 - sa) + 127) / 255;
                    if out_a > 0 {
                        for k in 0..3 {
                            let sc = s[k] as u32;
                            let dc = canvas[di + k] as u32;
                            let num = sc * sa * 255 + dc * da * (255 - sa);
                            canvas[di + k] = ((num / (255 * out_a)).min(255)) as u8;
                        }
                        canvas[di + 3] = out_a as u8;
                    }
                }
            }
        }
        let out_png = encode_png_rgba(base_w, base_h, &canvas).unwrap_or(png);
        if let Some(idx) = edit_frame {
            if idx == 0 {
                if let Some(slot) = self.image_data.get_mut(data_id.saturating_sub(1) as usize) {
                    *slot = out_png.clone();
                }
                self.image_root_transient.insert(data_id, frame_transient);
                if let Some(anim) = self.image_anims.get_mut(&data_id) {
                    if let Some(f) = anim.frames.get_mut(0) {
                        *f = out_png;
                    }
                    if let Some(tr) = anim.transient.get_mut(0) {
                        *tr = frame_transient;
                    }
                }
            } else if let Some(anim) = self.kitty_anim_mut(data_id) {
                if idx < anim.frames.len() {
                    anim.frames[idx] = out_png;
                    if let Some(tr) = anim.transient.get_mut(idx) {
                        *tr = frame_transient;
                    }
                    if c.gap != 0 {
                        if let Some(g) = anim.gaps.get_mut(idx) {
                            *g = c.gap;
                        }
                    }
                }
            }
        } else if let Some(anim) = self.kitty_anim_mut(data_id) {
            anim.frames.push(out_png);
            anim.gaps.push(if c.gap != 0 { c.gap } else { 40 });
            anim.transient.push(frame_transient);
        }
        self.image_revision = self.image_revision.wrapping_add(1);
        if c.id != 0 && c.quiet != 2 {
            self.kitty_reply(c.id, "OK");
        }
    }

    fn control_kitty_animation(&mut self, c: &KittyCtrl) {
        let Some(&data_id) = self.image_ids.get(&c.id) else {
            if c.id != 0 && c.quiet != 2 {
                self.kitty_reply(c.id, "ENOENT:Unknown image id");
            }
            return;
        };
        let now = self.anim_now_ms;
        let Some(anim) = self.kitty_anim_mut(data_id) else { return };
        if c.cols > 0 && !anim.frames.is_empty() {
            anim.current = (c.cols - 1).min(anim.frames.len() - 1);
            anim.start_ms = now;
        }
        if c.rows > 0 && c.gap != 0 {
            if let Some(g) = anim.gaps.get_mut(c.rows - 1) {
                *g = c.gap;
            }
        } else if c.gap != 0 {
            if let Some(g) = anim.gaps.get_mut(anim.current) {
                *g = c.gap;
            }
        }
        if c.width > 0 {
            match c.width {
                1 => {
                    anim.playing = false;
                    anim.loops_left = None;
                }
                2 => {
                    anim.playing = true;
                    anim.mode = 2;
                }
                3 => {
                    anim.playing = true;
                    anim.mode = 3;
                }
                _ => {}
            }
            anim.start_ms = now;
        }
        if c.height > 0 {
            anim.loops_left = match c.height {
                0 | 1 => None,
                n => Some((n - 1) as u32),
            };
        }
        self.image_revision = self.image_revision.wrapping_add(1);
        if c.id != 0 && c.quiet != 2 {
            self.kitty_reply(c.id, "OK");
        }
    }

    fn apply_kitty_graphics(&mut self, ctrl: &str, bytes: &[u8]) {
        let mut c = KittyCtrl::parse(ctrl);
        if c.id != 0 && c.image_number != 0 {
            if c.id != 0 && c.quiet != 2 {
                self.kitty_reply(c.id, "EINVAL:Cannot specify both i and I");
            }
            return;
        }
        if matches!(c.action, 'p' | 'd' | 'f' | 'a') && c.id == 0 && c.image_number != 0 {
            if let Some(&id) = self.image_numbers.get(&c.image_number) {
                c.id = id;
            }
        }
        match c.action {
            'q' => {
                self.kitty_query_reply(&c);
                return;
            }
            'd' => {
                self.delete_kitty(&c);
                return;
            }
            'f' => {
                self.upload_kitty_frame(&c, bytes);
                return;
            }
            'a' => {
                self.control_kitty_animation(&c);
                return;
            }
            't' | 'T' | 'p' => {}
            _ => return,
        }
        if c.action == 'p' {
            if c.unicode_query {
                self.place_kitty_virtual_placement(&c);
            } else {
                self.place_kitty_existing(&c);
            }
            return;
        }
        if bytes.len() > 16 * 1024 * 1024 {
            return;
        }
        let payload = match kitty_resolve_payload(&c, bytes) {
            Some(v) => v,
            None => {
                if c.id != 0 && c.quiet != 2 {
                    self.kitty_reply(c.id, "EBADF:Failed to read image data");
                }
                return;
            }
        };
        if payload.is_empty() || payload.len() > 16 * 1024 * 1024 {
            if c.id != 0 && c.quiet != 2 {
                self.kitty_reply(c.id, "EINVAL:Invalid image data");
            }
            return;
        }
        let Some((png, w, h)) = kitty_image_bytes(&c, &payload, &self.kitty_palette()) else {
            if c.id != 0 && c.quiet != 2 {
                self.kitty_reply(c.id, "EINVAL:Invalid image data");
            }
            return;
        };
        let mut created_number: Option<u32> = None;
        let (img_id, existing) = if c.id != 0 {
            let data_id = self.image_ids.get(&c.id).copied().map(|d| d as usize).filter(|&i| i > 0 && i <= self.image_data.len() && !self.image_data[i - 1].is_empty());
            (c.id, data_id)
        } else if c.image_number != 0 {
            let v = self.image_next_id;
            self.image_next_id += 1;
            self.image_numbers.insert(c.image_number, v);
            created_number = Some(c.image_number);
            (v, None)
        } else {
            let v = self.image_next_id;
            self.image_next_id += 1;
            (v, None)
        };
        let data_id = match existing {
            Some(idx) => {
                self.image_data[idx - 1] = png;
                self.image_anims.remove(&(idx as u32));
                idx as u32
            }
            None => {
                if self.image_data.len() >= 256 && !self.evict_transient_image() {
                    return;
                }
                self.image_data.push(png);
                self.image_data.len() as u32
            }
        };
        self.image_root_transient.insert(data_id, c.transient);
        self.image_ids.insert(img_id, data_id);
        self.image_revision = self.image_revision.wrapping_add(1);
        if let Some(num) = created_number {
            if c.quiet != 2 {
                let reply = format!("\x1b_Gi={},I={};OK\x1b\\", img_id, num);
                self.replies.extend_from_slice(reply.as_bytes());
            }
        } else if c.id != 0 && c.quiet != 2 {
            self.kitty_reply(c.id, "OK");
        }
        if c.unicode_query {
            self.place_kitty_virtual_for(img_id, &c, w, h);
            return;
        }
        if c.action == 't' {
            return;
        }
        let placement_id = c.placement_id;
        if placement_id != 0 {
            self.images.retain(|p| !(p.id == img_id && p.placement_id == placement_id));
        } else {
            self.images.retain(|p| p.id != img_id);
        }
        let sb = self.scrollback.len();
        let line = sb + self.cursor().1;
        let col = self.cursor().0;
        let (cell_w, cell_h) = kitty_cell_dims(&c, w, h);
        self.images.push(ImagePlacement {
            id: img_id,
            placement_id,
            data_id,
            line,
            col,
            cell_w,
            cell_h,
            z: c.z,
            src_x: c.src_x,
            src_y: c.src_y,
            src_w: c.src_w,
            src_h: c.src_h,
            parent_id: c.parent_id,
            parent_placement_id: c.parent_placement_id,
            rel_h: c.rel_h,
            rel_v: c.rel_v,
        });
    }

    fn evict_transient_image(&mut self) -> bool {
        let len = self.image_data.len() as u32;
        let victim = (1..=len).find(|&d| {
            self.image_is_transient(d) && !self.images.iter().any(|p| p.data_id == d)
        });
        let Some(d) = victim else { return false };
        self.image_ids.retain(|_, &mut v| v != d);
        self.image_anims.remove(&d);
        self.image_root_transient.remove(&d);
        self.image_virtual_dims.retain(|(img_id, _), _| self.image_ids.contains_key(img_id));
        if let Some(slot) = self.image_data.get_mut(d.saturating_sub(1) as usize) {
            slot.clear();
        }
        true
    }

    fn place_kitty_virtual_for(&mut self, img_id: u32, c: &KittyCtrl, w: usize, h: usize) {
        if img_id == 0 || !self.image_ids.contains_key(&img_id) {
            return;
        }
        let cols = if c.cols > 0 { c.cols } else { (w.max(1) / 8).max(1) };
        let rows = if c.rows > 0 { c.rows } else { (h.max(1) / 16).max(1) };
        self.image_virtual_dims.insert((img_id, c.placement_id), (cols.clamp(1, 4096), rows.clamp(1, 4096)));
        self.image_revision = self.image_revision.wrapping_add(1);
    }

    fn place_kitty_virtual_placement(&mut self, c: &KittyCtrl) {
        let Some(&data_id) = self.image_ids.get(&c.id) else { return };
        let Some(data) = self.image_data.get(data_id.saturating_sub(1) as usize) else { return };
        if data.is_empty() {
            return;
        }
        let Some((w, h)) = decoded_png_dims(data) else { return };
        if c.id != 0 && c.quiet != 2 {
            self.kitty_reply(c.id, "OK");
        }
        self.place_kitty_virtual_for(c.id, c, w, h);
    }

    /// Whether the current frame (or root) carries the kitty transient hint.
    pub fn image_is_transient(&self, data_id: u32) -> bool {
        if let Some(anim) = self.image_anims.get(&data_id) {
            if let Some(&tr) = anim.transient.get(anim.current.min(anim.transient.len().saturating_sub(1))) {
                return tr;
            }
        }
        self.image_root_transient.get(&data_id).copied().unwrap_or(false)
    }

    fn place_kitty_existing(&mut self, c: &KittyCtrl) {
        if c.id == 0 {
            return;
        }
        let Some(&data_id) = self.image_ids.get(&c.id) else { return };
        let Some(data) = self.image_data.get(data_id.saturating_sub(1) as usize) else { return };
        if data.is_empty() {
            return;
        }
        let Some((w, h)) = decoded_png_dims(data) else { return };
        if c.placement_id != 0 {
            self.images.retain(|p| !(p.id == c.id && p.placement_id == c.placement_id));
        }
        let sb = self.scrollback.len();
        let line = sb + self.cursor().1;
        let col = self.cursor().0;
        let (cell_w, cell_h) = kitty_cell_dims(c, w, h);
        self.images.push(ImagePlacement {
            id: c.id,
            placement_id: c.placement_id,
            data_id,
            line,
            col,
            cell_w,
            cell_h,
            z: c.z,
            src_x: c.src_x,
            src_y: c.src_y,
            src_w: c.src_w,
            src_h: c.src_h,
            parent_id: c.parent_id,
            parent_placement_id: c.parent_placement_id,
            rel_h: c.rel_h,
            rel_v: c.rel_v,
        });
        self.image_revision = self.image_revision.wrapping_add(1);
    }

    fn delete_kitty(&mut self, c: &KittyCtrl) {
        let lower = c.delete.to_ascii_lowercase();
        let delete_data = c.delete.is_ascii_uppercase();
        let before_imgs = self.images.len();
        let mut removed_data_ids: Vec<(u32, u32)> = Vec::new();
        match lower {
            'a' => {
                let all = c.id == 0 && c.placement_id == 0;
                let mut kept = Vec::with_capacity(self.images.len());
                for p in self.images.drain(..) {
                    let hit = all
                        || (c.id != 0 && p.id == c.id)
                        || (c.placement_id != 0 && p.placement_id == c.placement_id);
                    if hit {
                        removed_data_ids.push((p.id, p.data_id));
                    } else {
                        kept.push(p);
                    }
                }
                self.images = kept;
                if delete_data {
                    if c.id == 0 && c.placement_id == 0 {
                        self.image_ids.clear();
                        self.image_data.clear();
                        self.image_anims.clear();
                        self.image_root_transient.clear();
                        self.image_virtual_dims.clear();
                        self.image_numbers.clear();
                    } else {
                        let ids: Vec<u32> = removed_data_ids.iter().map(|(id, _)| *id).collect();
                        self.remove_kitty_data_ids(&ids);
                    }
                }
            }
            'i' => {
                let all = c.id == 0;
                let mut kept = Vec::with_capacity(self.images.len());
                for p in self.images.drain(..) {
                    let hit = all || p.id == c.id;
                    if hit {
                        removed_data_ids.push((p.id, p.data_id));
                    } else {
                        kept.push(p);
                    }
                }
                self.images = kept;
                if delete_data {
                    if all {
                        self.image_ids.clear();
                        self.image_data.clear();
                        self.image_anims.clear();
                        self.image_root_transient.clear();
                        self.image_virtual_dims.clear();
                        self.image_numbers.clear();
                    } else {
                        let ids = vec![c.id];
                        self.remove_kitty_data_ids(&ids);
                    }
                }
            }
            'p' => {
                if c.placement_id != 0 {
                    let mut kept = Vec::with_capacity(self.images.len());
                    for p in self.images.drain(..) {
                        let hit = p.placement_id == c.placement_id && (c.id == 0 || p.id == c.id);
                        if hit {
                            removed_data_ids.push((p.id, p.data_id));
                        } else {
                            kept.push(p);
                        }
                    }
                    self.images = kept;
                    if delete_data {
                        let ids: Vec<u32> = removed_data_ids.iter().map(|(id, _)| *id).collect();
                        self.remove_kitty_data_ids(&ids);
                    }
                }
            }
            'c' => {
                let sb = self.scrollback.len();
                let line = sb + self.cursor().1;
                let col = self.cursor().0;
                let mut kept = Vec::with_capacity(self.images.len());
                for p in self.images.drain(..) {
                    let hit = col >= p.col
                        && col < p.col.saturating_add(p.cell_w)
                        && line >= p.line
                        && line < p.line.saturating_add(p.cell_h);
                    if hit {
                        removed_data_ids.push((p.id, p.data_id));
                    } else {
                        kept.push(p);
                    }
                }
                self.images = kept;
                if delete_data && !removed_data_ids.is_empty() {
                    let ids: Vec<u32> = removed_data_ids.iter().map(|(id, _)| *id).collect();
                    self.remove_kitty_data_ids(&ids);
                }
            }
            _ => {}
        }
        self.prune_orphan_relative_placements();
        if self.images.len() != before_imgs || delete_data {
            self.image_revision = self.image_revision.wrapping_add(1);
        }
    }

    fn remove_kitty_data_ids(&mut self, ids: &[u32]) {
        for &id in ids {
            if let Some(data_id) = self.image_ids.remove(&id) {
                self.image_numbers.retain(|_, &mut v| v != id);
                self.image_anims.remove(&data_id);
                self.image_root_transient.remove(&data_id);
                self.image_virtual_dims.retain(|(img_id, _), _| *img_id != id);
                if let Some(data) = self.image_data.get_mut(data_id.saturating_sub(1) as usize) {
                    data.clear();
                }
            }
        }
    }

    /// Current frame PNG for an image data id (animated if frames exist).
    pub fn image_frame_bytes(&self, data_id: u32) -> Option<&[u8]> {
        if let Some(anim) = self.image_anims.get(&data_id) {
            if !anim.frames.is_empty() {
                let idx = anim.current.min(anim.frames.len() - 1);
                if let Some(f) = anim.frames.get(idx) {
                    if !f.is_empty() {
                        return Some(f.as_slice());
                    }
                }
            }
        }
        self.image_data
            .get(data_id.saturating_sub(1) as usize)
            .map(|v| v.as_slice())
            .filter(|v| !v.is_empty())
    }

    /// Advance terminal-driven animations to `now_ms`; returns true when a frame changed.
    pub fn tick_animations(&mut self, now_ms: u64) -> bool {
        self.anim_now_ms = now_ms;
        let mut changed = false;
        for anim in self.image_anims.values_mut() {
            if !anim.playing || anim.frames.len() <= 1 {
                continue;
            }
            let mut guard = anim.frames.len() * 4 + 16;
            while guard > 0 {
                guard -= 1;
                let idx = anim.current.min(anim.frames.len() - 1);
                let gap = anim.gaps.get(idx).copied().unwrap_or(0).max(0) as u64;
                if gap > 0 {
                    if now_ms.saturating_sub(anim.start_ms) < gap {
                        break;
                    }
                    anim.start_ms += gap;
                }
                if idx + 1 < anim.frames.len() {
                    anim.current = idx + 1;
                    changed = true;
                    if gap > 0 {
                        break;
                    }
                    continue;
                }
                if anim.mode == 2 {
                    anim.playing = false;
                    break;
                }
                if let Some(rem) = anim.loops_left {
                    if rem <= 1 {
                        anim.loops_left = Some(0);
                        anim.playing = false;
                        break;
                    }
                    anim.loops_left = Some(rem - 1);
                }
                anim.current = 0;
                changed = true;
                if gap > 0 {
                    break;
                }
            }
        }
        if changed {
            self.image_revision = self.image_revision.wrapping_add(1);
        }
        changed
    }

    pub fn next_animation_deadline(&self) -> Option<u64> {
        self.image_anims
            .values()
            .filter(|a| a.playing && a.frames.len() > 1)
            .map(|a| {
                let idx = a.current.min(a.frames.len() - 1);
                let gap = a.gaps.get(idx).copied().unwrap_or(40).max(1) as u64;
                a.start_ms.saturating_add(gap)
            })
            .min()
    }

    /// Build virtual placements from visible U+10EEEE unicode placeholder cells.
    /// Foreground color encodes the image id (indexed or truecolor), optional
    /// diacritics encode row/column/MSB, and underline color encodes placement id.
    pub fn placeholder_images(&self, top_line: usize, rows: usize) -> Vec<ImagePlacement> {
        let mut out_map: HashMap<(u32, u32, usize, usize), (usize, usize, usize, usize)> = HashMap::new();
        for ry in 0..rows {
            let line = top_line.saturating_add(ry);
            let Some(cells) = self.line_cells(line) else { continue };
            let mut prev: Option<(u32, u32, usize, usize, u32)> = None;
            for (cx, cell) in cells.iter().enumerate() {
                if cell.is_widecont() || cell.ch() != '\u{10EEEE}' {
                    prev = None;
                    continue;
                }
                let fg_id = placeholder_color_id(cell.fg);
                if fg_id == 0 && (cell.fg & C_KIND_MASK) == C_DEFAULT {
                    prev = None;
                    continue;
                }
                let ul_id = placeholder_color_id(cell.ul_color);
                let cluster = self.cluster_str(cell).unwrap_or("");
                let mut dvals: Vec<usize> = Vec::new();
                for ch in cluster.chars().skip(1) {
                    if let Some(idx) = KITTY_ROWCOL_DIACRITICS.iter().position(|&c| c == ch as u32) {
                        dvals.push(idx);
                        if dvals.len() == 3 {
                            break;
                        }
                    }
                }
                let same_prev = prev.filter(|p| p.0 == cell.fg && p.1 == ul_id);
                let (row, col, msb) = match dvals.len() {
                    0 => match same_prev {
                        Some(p) => (p.2, p.3 + 1, p.4),
                        None => (0, 0, 0),
                    },
                    1 => {
                        let row = dvals[0];
                        let col = match same_prev {
                            Some(p) if p.2 == row => p.3 + 1,
                            _ => 0,
                        };
                        let msb = same_prev.map(|p| p.4).unwrap_or(0);
                        (row, col, msb)
                    }
                    2 => {
                        let msb = same_prev.map(|p| p.4).unwrap_or(0);
                        (dvals[0], dvals[1], msb)
                    }
                    _ => (dvals[0], dvals[1], dvals[2] as u32),
                };
                prev = Some((cell.fg, ul_id, row, col, msb));
                let img_id = fg_id | (msb << 24);
                if !self.image_ids.contains_key(&img_id) {
                    continue;
                }
                if cx < col || line < row {
                    continue;
                }
                let anchor_col = cx - col;
                let anchor_line = line - row;
                let entry = out_map
                    .entry((img_id, ul_id, anchor_line, anchor_col))
                    .or_insert((row, col, row, col));
                entry.2 = entry.2.max(row);
                entry.3 = entry.3.max(col);
            }
        }
        let mut out = Vec::new();
        for ((id, pid, line, col), (_r0, _c0, max_row, max_col)) in out_map {
            let Some(&data_id) = self.image_ids.get(&id) else { continue };
            let (w, h) = self
                .image_virtual_dims
                .get(&(id, pid))
                .or_else(|| self.image_virtual_dims.get(&(id, 0)))
                .copied()
                .unwrap_or((max_col + 1, max_row + 1));
            let cell_w = w.max(max_col + 1);
            let cell_h = h.max(max_row + 1);
            out.push(ImagePlacement {
                id,
                placement_id: pid,
                data_id,
                line,
                col,
                cell_w,
                cell_h,
                z: 0,
                src_x: 0,
                src_y: 0,
                src_w: 0,
                src_h: 0,
                parent_id: 0,
                parent_placement_id: 0,
                rel_h: 0,
                rel_v: 0,
            });
        }
        out
    }

    /// Resolve explicit placements plus unicode placeholders, expanding relative
    /// placements (P/Q with H/V offsets) in chains up to depth 32.
    pub fn resolved_images(&self, top_line: usize, rows: usize) -> Vec<ImagePlacement> {
        let mut resolved: Vec<ImagePlacement> = self.images.iter().filter(|p| p.parent_id == 0).cloned().collect();
        resolved.extend(self.placeholder_images(top_line, rows));
        let mut pending: Vec<ImagePlacement> = self.images.iter().filter(|p| p.parent_id != 0).cloned().collect();
        for _ in 0..32 {
            if pending.is_empty() {
                break;
            }
            let mut next = Vec::new();
            let mut progress = false;
            for rel in pending {
                let parent = resolved.iter().find(|p| {
                    p.id == rel.parent_id
                        && (rel.parent_placement_id == 0 || p.placement_id == rel.parent_placement_id)
                });
                if let Some(parent) = parent {
                    let mut placed = rel;
                    let line = parent.line as isize + placed.rel_v as isize;
                    let col = parent.col as isize + placed.rel_h as isize;
                    if line >= 0 && col >= 0 {
                        placed.line = line as usize;
                        placed.col = col as usize;
                        resolved.push(placed);
                        progress = true;
                    }
                } else {
                    next.push(rel);
                }
            }
            pending = next;
            if !progress {
                break;
            }
        }
        resolved
    }

    fn prune_orphan_relative_placements(&mut self) {
        loop {
            let ids: Vec<(u32, u32)> = self.images.iter().map(|p| (p.id, p.placement_id)).collect();
            let before = self.images.len();
            self.images.retain(|p| {
                p.parent_id == 0
                    || ids.iter().any(|&(id, pid)| id == p.parent_id && (p.parent_placement_id == 0 || pid == p.parent_placement_id))
            });
            if self.images.len() == before {
                break;
            }
        }
    }

    /// Feed raw PTY bytes through the parser.
    pub fn feed(&mut self, parser: &mut vte::Parser, bytes: &[u8]) {
        for &b in bytes {
            if !self.apc_sixel.is_empty() {
                let prev_esc = self.apc_sixel.last() == Some(&0x1b);
                if b == 0x9c || (b == b'\\' && prev_esc) {
                    self.apc_sixel.push(b);
                    self.parse_apc_sixel();
                    continue;
                }
                if self.apc_sixel.len() > 16 * 1024 * 1024 {
                    self.apc_sixel.clear();
                } else {
                    self.apc_sixel.push(b);
                }
                continue;
            }
            if self.pending_esc {
                self.pending_esc = false;
                if b == b'_' {
                    self.apc_sixel.push(0x1b);
                    self.apc_sixel.push(b'_');
                    continue;
                }
                parser.advance(self, 0x1b);
                // fall through to process b normally
            }
            if b == 0x1b {
                self.pending_esc = true;
                continue;
            }
            parser.advance(self, b);
        }
    }

    fn parse_apc_sixel(&mut self) {
        let data = std::mem::take(&mut self.apc_sixel);
        if data.len() < 4 {
            return;
        }
        // vte path uses APC (ESC _ ... ESC \) and DCS; handle escaped prefix first.
        if data.starts_with(b"\x1b_") {
            let inner_end = if data.ends_with(b"\x1b\\") { data.len() - 2 } else { data.len() };
            let body = &data[2..inner_end];
            // Kitty graphics: "G<control keys>;<base64 payload>".
            if let Some(rest) = body.strip_prefix(b"G") {
                let (ctrl, payload) = match rest.iter().position(|&x| x == b';') {
                    Some(i) => (&rest[..i], &rest[i + 1..]),
                    None => (rest, &[][..]),
                };
                let ctrl = String::from_utf8_lossy(ctrl).into_owned();
                let payload = String::from_utf8_lossy(payload);
                let bytes = base64_decode(&payload).unwrap_or_default();
                self.handle_kitty_apc(&ctrl, &bytes);
                return;
            }
            if let Some(bytes) = base64_decode(&String::from_utf8_lossy(body)) {
                self.apply_kitty_graphics("", &bytes);
            }
            return;
        }
        if data.starts_with(b"\x1bP") {
            return;
        }
        self.apc_sixel = data;
    }

    fn handle_kitty_apc(&mut self, ctrl: &str, bytes: &[u8]) {
        let more = ctrl.split(',').any(|kv| matches!(kv.split_once('='), Some(("m", "1"))));
        if let Some(pending) = self.kitty_pending.as_mut() {
            if pending.bytes.len() + bytes.len() > 16 * 1024 * 1024 {
                self.kitty_pending = None;
                return;
            }
            pending.bytes.extend_from_slice(bytes);
            if !more {
                let done = self.kitty_pending.take().unwrap();
                self.apply_kitty_graphics(&done.ctrl, &done.bytes);
            }
            return;
        }
        if more {
            if bytes.len() <= 16 * 1024 * 1024 {
                self.kitty_pending = Some(KittyUpload { ctrl: ctrl.to_string(), bytes: bytes.to_vec() });
            }
            return;
        }
        self.apply_kitty_graphics(ctrl, bytes);
    }

    fn extract_cells_range(&self, start: (usize, usize), end: (usize, usize)) -> String {
        if start > end {
            return String::new();
        }
        let mut out = String::new();
        for line in start.0..=end.0 {
            let Some(cells) = self.line_cells(line) else { break };
            let c0 = if line == start.0 { start.1.min(cells.len()) } else { 0 };
            let c1 = if line == end.0 { (end.1 + 1).min(cells.len()) } else { cells.len() };
            if c0 >= c1 {
                continue;
            }
            let mut tmp = String::new();
            push_cells_trimmed(self, &mut tmp, &cells[c0..c1]);
            let trimmed = tmp.trim_end();
            if !out.is_empty() && !trimmed.is_empty() {
                out.push('\n');
            }
            out.push_str(trimmed);
        }
        out.trim().to_string()
    }

    /// Extract a rectangular/block selection (rows start..=end, columns min..=max).
    pub fn selection_text_block(&self, start: (usize, usize), end: (usize, usize)) -> String {
        let c0 = start.1.min(end.1);
        let c1 = start.1.max(end.1);
        let mut out = String::new();
        let (l0, l1) = if start.0 <= end.0 { (start.0, end.0) } else { (end.0, start.0) };
        for line in l0..=l1 {
            let Some(cells) = self.line_cells(line) else { break };
            if c0 >= cells.len() { continue; }
            let b = (c1 + 1).min(cells.len());
            let mut tmp = String::new();
            push_cells(self, &mut tmp, &cells[c0..b]);
            out.push_str(tmp.trim_end_matches(' '));
            if line < l1 {
                out.push('\n');
            }
        }
        out
    }

    /// Extract text between two linear cell positions (history coordinates).
    /// start <= end, both inclusive. Line breaks are inserted at row ends unless wrapped.
    pub fn selection_text(&self, start: (usize, usize), end: (usize, usize)) -> String {
        let mut out = String::new();
        let (mut line, mut col) = start;
        while let Some(cells) = self.line_cells(line) {
            let last_col = cells.len().saturating_sub(1);
            if line == end.0 {
                let stop = end.1.min(last_col);
                push_cells_trimmed(self, &mut out, &cells[col.min(cells.len())..=stop]);
                break;
            }
            let slice = if col < cells.len() { &cells[col..] } else { &cells[cells.len()..] };
            // trim trailing spaces on hard-wrapped-free lines
            push_cells_trimmed(self, &mut out, slice);
            if !slice.last().map(|c| c.is_wrapped()).unwrap_or(false) {
                out.push('\n');
            }
            line += 1;
            col = 0;
            if line > end.0 || self.line_cells(line).is_none() {
                break;
            }
        }
        out
    }

    /// Extract all scrollback and screen text, preserving soft-wrap joins.
    pub fn scrollback_text(&self) -> String {
        let mut out = String::new();
        let total = self.scrollback.len() + self.rows();
        for line in 0..total {
            let Some(cells) = self.line_cells(line) else { break };
            push_cells_trimmed(self, &mut out, cells);
            if !cells.last().map(|c| c.is_wrapped()).unwrap_or(false) {
                out.push('\n');
            }
        }
        let trimmed = out.trim_end_matches('\n');
        if trimmed.is_empty() {
            String::new()
        } else {
            format!("{}\n", trimmed)
        }
    }
}

fn decode_png_rgba_full(data: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let w = info.width as usize;
    let h = info.height as usize;
    if w == 0 || h == 0 || w > 8192 || h > 8192 || w.checked_mul(h)? > 16_000_000 {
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
    Some((w, h, rgba))
}

/// Resolve a kitty transmission medium into raw image payload bytes.
/// t=d: direct payload; t=f: regular file path; t=s: POSIX shared memory.
fn kitty_resolve_payload(c: &KittyCtrl, bytes: &[u8]) -> Option<Vec<u8>> {
    const LIMIT: usize = 16 * 1024 * 1024;
    match c.medium {
        'd' => Some(bytes.to_vec()),
        'f' => {
            if bytes.contains(&0) || bytes.is_empty() || bytes.len() > 4096 {
                return None;
            }
            let raw_path = String::from_utf8_lossy(bytes).into_owned();
            let path = std::fs::canonicalize(&raw_path).ok()?;
            let path = path.to_string_lossy().into_owned();
            for bad in ["/proc", "/sys", "/dev", "/run"] {
                if path == bad || path.starts_with(&format!("{}/", bad)) {
                    return None;
                }
            }
            let meta = std::fs::metadata(&path).ok()?;
            if !meta.is_file() {
                return None;
            }
            let size = if c.payload_size > 0 { c.payload_size } else { meta.len().saturating_sub(c.payload_offset as u64) as usize };
            if size == 0 || size > LIMIT || c.payload_offset > LIMIT {
                return None;
            }
            if c.payload_offset as u64 + size as u64 > meta.len() {
                return None;
            }
            use std::io::{Read, Seek, SeekFrom};
            let mut f = std::fs::File::open(&path).ok()?;
            f.seek(SeekFrom::Start(c.payload_offset as u64)).ok()?;
            let mut out = vec![0u8; size];
            let mut got = 0usize;
            while got < size {
                let n = f.read(&mut out[got..]).ok()?;
                if n == 0 {
                    break;
                }
                got += n;
            }
            if got != size {
                return None;
            }
            Some(out)
        }
        't' => {
            if bytes.contains(&0) || bytes.is_empty() || bytes.len() > 4096 {
                return None;
            }
            let raw_path = String::from_utf8_lossy(bytes).into_owned();
            if !raw_path.contains("tty-graphics-protocol") {
                return None;
            }
            let temp_roots = {
                let mut roots = vec!["/tmp".to_string(), "/dev/shm".to_string(), "/var/tmp".to_string()];
                if let Ok(t) = std::env::var("TMPDIR") {
                    if !t.is_empty() && t != "/tmp" {
                        roots.push(t);
                    }
                }
                roots
            };
            let in_temp = |p: &str| temp_roots.iter().any(|root| p == root || p.starts_with(&format!("{}/", root.trim_end_matches('/'))));
            if !in_temp(&raw_path) {
                return None;
            }
            let canonical = std::fs::canonicalize(&raw_path).ok()?;
            let canonical_s = canonical.to_string_lossy().into_owned();
            if !in_temp(&canonical_s) || !canonical_s.contains("tty-graphics-protocol") {
                return None;
            }
            let meta = std::fs::metadata(&canonical).ok()?;
            if !meta.is_file() {
                return None;
            }
            let size = if c.payload_size > 0 { c.payload_size } else { meta.len().saturating_sub(c.payload_offset as u64) as usize };
            if size == 0 || size > LIMIT || c.payload_offset > LIMIT || c.payload_offset as u64 + size as u64 > meta.len() {
                return None;
            }
            use std::io::{Read, Seek, SeekFrom};
            let mut f = std::fs::File::open(&canonical).ok()?;
            f.seek(SeekFrom::Start(c.payload_offset as u64)).ok()?;
            let mut out = vec![0u8; size];
            let mut got = 0usize;
            while got < size {
                let n = f.read(&mut out[got..]).ok()?;
                if n == 0 {
                    break;
                }
                got += n;
            }
            let _ = std::fs::remove_file(&raw_path);
            if got != size {
                return None;
            }
            Some(out)
        }
        's' => {
            if bytes.is_empty() || bytes.contains(&0) || bytes.len() > 255 {
                return None;
            }
            let name = std::ffi::CString::new(bytes).ok()?;
            let size = if c.payload_size > 0 { c.payload_size } else { 0 };
            let off = c.payload_offset;
            if size > LIMIT || off > LIMIT {
                return None;
            }
            unsafe {
                let fd = libc::shm_open(name.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC, 0);
                if fd < 0 {
                    return None;
                }
                libc::shm_unlink(name.as_ptr());
                let mut st: libc::stat = std::mem::zeroed();
                if libc::fstat(fd, &mut st) != 0 || (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                    libc::close(fd);
                    return None;
                }
                let total = st.st_size.max(0) as usize;
                if off > total {
                    libc::close(fd);
                    return None;
                }
                let want = if size > 0 { size } else { total - off };
                if want == 0 || want > LIMIT || off + want > total {
                    libc::close(fd);
                    return None;
                }
                if libc::lseek(fd, off as libc::off_t, libc::SEEK_SET) < 0 {
                    libc::close(fd);
                    return None;
                }
                let mut out = vec![0u8; want];
                let mut got = 0usize;
                while got < want {
                    let n = libc::read(fd, out[got..].as_mut_ptr() as *mut libc::c_void, want - got);
                    if n <= 0 {
                        break;
                    }
                    got += n as usize;
                }
                libc::close(fd);
                if got != want {
                    return None;
                }
                Some(out)
            }
        }
        _ => None,
    }
}

fn decoded_png_dims(data: &[u8]) -> Option<(usize, usize)> {
    let dec = png::Decoder::new(std::io::Cursor::new(data));
    let reader = dec.read_info().ok()?;
    let info = reader.info();
    Some((info.width as usize, info.height as usize))
}

/// Validate/convert kitty graphics payload into a PNG buffer plus source
/// dimensions. Supports f=100 (PNG), f=24 (RGB), f=32 (RGBA), f=8 (indexed)
/// and f=16 (indexed + alpha).
fn kitty_image_bytes(c: &KittyCtrl, bytes: &[u8], palette: &[u32; 256]) -> Option<(Vec<u8>, usize, usize)> {
    match c.fmt {
        100 => {
            if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                return None;
            }
            let (w, h) = decoded_png_dims(bytes)?;
            if w == 0 || h == 0 || w > 8192 || h > 8192 {
                return None;
            }
            Some((bytes.to_vec(), w, h))
        }
        24 | 32 => {
            let (w, h) = (c.width, c.height);
            let channels = if c.fmt == 32 { 4 } else { 3 };
            if w == 0 || h == 0 || w > 8192 || h > 8192 || w.checked_mul(h)?.checked_mul(channels)? > 16_000_000 {
                return None;
            }
            let pixels = w * h;
            if bytes.len() < pixels * channels {
                return None;
            }
            let mut rgba = Vec::with_capacity(pixels * 4);
            if channels == 4 {
                rgba.extend_from_slice(&bytes[..pixels * 4]);
            } else {
                for px in bytes[..pixels * 3].chunks_exact(3) {
                    rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
            let png = encode_png_rgba(w, h, &rgba)?;
            Some((png, w, h))
        }
        8 | 16 => {
            let (w, h) = (c.width, c.height);
            let channels = if c.fmt == 16 { 2 } else { 1 };
            if w == 0 || h == 0 || w > 8192 || h > 8192 || w.checked_mul(h)?.checked_mul(channels)? > 16_000_000 {
                return None;
            }
            let pixels = w * h;
            if bytes.len() < pixels * channels {
                return None;
            }
            let mut rgba = Vec::with_capacity(pixels * 4);
            for i in 0..pixels {
                let idx = bytes[i * channels] as usize;
                let c = palette[idx];
                let a = if channels == 2 { bytes[i * 2 + 1] } else { 255 };
                rgba.extend_from_slice(&[((c >> 16) & 0xff) as u8, ((c >> 8) & 0xff) as u8, (c & 0xff) as u8, a]);
            }
            let png = encode_png_rgba(w, h, &rgba)?;
            Some((png, w, h))
        }
        _ => None,
    }
}

/// Destination cell dimensions for a kitty placement, defaulting from the
/// effective (optionally cropped) source rectangle.
fn kitty_cell_dims(c: &KittyCtrl, w: usize, h: usize) -> (usize, usize) {
    let sx = c.src_x.min(w);
    let sy = c.src_y.min(h);
    let sw = if c.src_w == 0 { w.saturating_sub(sx) } else { c.src_w.min(w.saturating_sub(sx)) };
    let sh = if c.src_h == 0 { h.saturating_sub(sy) } else { c.src_h.min(h.saturating_sub(sy)) };
    let cols = if c.cols > 0 { c.cols } else { (sw.max(1) / 8).max(1) };
    let rows = if c.rows > 0 { c.rows } else { (sh.max(1) / 16).max(1) };
    (cols.clamp(1, 4096), rows.clamp(1, 4096))
}

fn encode_png_rgba(w: usize, h: usize, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w as u32, h as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().ok()?;
        writer.write_image_data(rgba).ok()?;
    }
    Some(out)
}

fn hls_to_rgb(h: f32, l: f32, s: f32) -> (u8, u8, u8) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = ((h % 360.0) + 360.0) % 360.0 / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r1, g1, b1) = match hp as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    (
        ((r1 + m).clamp(0.0, 1.0) * 255.0).round() as u8,
        ((g1 + m).clamp(0.0, 1.0) * 255.0).round() as u8,
        ((b1 + m).clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

fn decode_sixel(body: &[u8]) -> Option<Vec<u8>> {
    const MAX_W: usize = 2048;
    const MAX_H: usize = 2048;
    let mut palette = [0xffffffu32; 256];
    let base = [
        0x000000, 0xcd0000, 0x00cd00, 0xcdcd00, 0x0000ee, 0xcd00cd, 0x00cdcd, 0xe5e5e5,
        0x7f7f7f, 0xff0000, 0x00ff00, 0xffff00, 0x5c5cff, 0xff00ff, 0x00ffff, 0xffffff,
    ];
    palette[..16].copy_from_slice(&base);
    let mut canvas: Vec<u32> = Vec::new();
    let mut w = 0usize;
    let mut h = 0usize;
    let set_px = |canvas: &mut Vec<u32>, w: &mut usize, h: &mut usize, x: usize, y: usize, c: u32| {
        if x >= MAX_W || y >= MAX_H { return; }
        let nw = (*w).max(x + 1);
        let nh = (*h).max(y + 1);
        if *w != nw || *h != nh {
            let ow = *w;
            let oh = *h;
            let mut nc = vec![0u32; nw * nh];
            for yy in 0..oh.min(nh) {
                for xx in 0..ow.min(nw) {
                    nc[yy * nw + xx] = canvas[yy * ow + xx];
                }
            }
            *canvas = nc;
        }
        *w = nw;
        *h = nh;
        canvas[y * nw + x] = c;
    };
    let mut x = 0usize;
    let mut y = 0usize;
    let mut color = 0usize;
    let mut i = 0usize;
    let num = |i: &mut usize, b: &[u8]| -> Option<u32> {
        let mut n = 0u32;
        let mut any = false;
        while *i < b.len() && b[*i].is_ascii_digit() {
            n = n.saturating_mul(10).saturating_add((b[*i] - b'0') as u32);
            *i += 1;
            any = true;
        }
        if any { Some(n) } else { None }
    };
    while i < body.len() {
        let b = body[i];
        match b {
            b'"' => {
                i += 1;
                while i < body.len() && (body[i].is_ascii_digit() || body[i] == b';') {
                    i += 1;
                }
            }
            b'#' => {
                i += 1;
                let n = num(&mut i, body).unwrap_or(0).min(255) as usize;
                color = n;
                if i < body.len() && body[i] == b';' {
                    i += 1;
                    let kind = num(&mut i, body).unwrap_or(0);
                    let mut vals = [0f32; 3];
                    for v in &mut vals {
                        if i < body.len() && body[i] == b';' {
                            i += 1;
                        }
                        *v = num(&mut i, body).unwrap_or(0) as f32;
                    }
                    if kind == 2 {
                        let full24 = vals.iter().any(|v| *v > 100.0);
                        let conv = |v: f32| -> u8 {
                            if full24 {
                                v.clamp(0.0, 255.0) as u8
                            } else {
                                (v * 255.0 / 100.0).clamp(0.0, 255.0) as u8
                            }
                        };
                        let r = conv(vals[0]);
                        let g = conv(vals[1]);
                        let bl = conv(vals[2]);
                        palette[n] = ((r as u32) << 16) | ((g as u32) << 8) | bl as u32;
                    } else if kind == 1 {
                        let (r, g, bl) = hls_to_rgb(vals[0], vals[1] / 100.0, vals[2] / 100.0);
                        palette[n] = ((r as u32) << 16) | ((g as u32) << 8) | bl as u32;
                    }
                }
            }
            b'!' => {
                i += 1;
                let cnt = num(&mut i, body).unwrap_or(1).max(1) as usize;
                if i < body.len() {
                    let ch = body[i];
                    i += 1;
                    if (0x3f..=0x7e).contains(&ch) {
                        let bits = ch - 0x3f;
                        for _ in 0..cnt.min(MAX_W) {
                            for bit in 0..6 {
                                if bits & (1 << bit) != 0 {
                                    set_px(&mut canvas, &mut w, &mut h, x, y + bit as usize, palette[color]);
                                }
                            }
                            x += 1;
                        }
                    }
                }
            }
            b'$' => {
                x = 0;
                i += 1;
            }
            b'-' => {
                x = 0;
                y += 6;
                i += 1;
            }
            b'?' | b'@'..=b'~' => {
                let bits = b - 0x3f;
                for bit in 0..6 {
                    if bits & (1 << bit) != 0 {
                        set_px(&mut canvas, &mut w, &mut h, x, y + bit as usize, palette[color]);
                    }
                }
                x += 1;
                i += 1;
            }
            b'\n' | b'\r' | b' ' | b'\t' => i += 1,
            _ => i += 1,
        }
        if x >= MAX_W || y >= MAX_H {
            break;
        }
    }
    if w == 0 || h == 0 {
        return None;
    }
    let mut rgba = vec![0u8; w * h * 4];
    // Fill transparent canvas properly and copy assigned pixels.
    for yy in 0..h {
        for xx in 0..w {
            let c = canvas.get(yy * w + xx).copied().unwrap_or(0);
            let off = (yy * w + xx) * 4;
            rgba[off] = ((c >> 16) & 0xff) as u8;
            rgba[off + 1] = ((c >> 8) & 0xff) as u8;
            rgba[off + 2] = (c & 0xff) as u8;
            rgba[off + 3] = 255;
        }
    }
    encode_png_rgba(w, h, &rgba)
}

pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

pub fn base64_encode(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn push_cells(term: &Terminal, out: &mut String, cells: &[Cell]) {
    for c in cells {
        if c.is_widecont() || c.is_pad() {
            continue;
        }
        out.push_str(&term.cluster_text(c));
    }
}

fn push_cells_trimmed(term: &Terminal, out: &mut String, cells: &[Cell]) {
    let mut tmp = String::new();
    push_cells(term, &mut tmp, cells);
    let trimmed = tmp.trim_end_matches(' ');
    out.push_str(trimmed);
}

fn is_regional_indicator(c: char) -> bool {
    crate::unicode_tables::is_gcb_regional_indicator(c)
}

fn is_variation_selector(c: char) -> bool {
    matches!(c, '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}')
}

fn is_emoji_tag(c: char) -> bool {
    ('\u{E0020}'..='\u{E007F}').contains(&c)
}

/// Combining marks and format extenders that attach to the preceding cell
/// even when a font/width table reports a non-zero width.
fn is_grapheme_extend(c: char) -> bool {
    crate::unicode_tables::is_gcb_extend(c)
        || crate::unicode_tables::is_gcb_zwj(c)
        || is_variation_selector(c)
        || is_emoji_tag(c)
        || c == '\u{200C}'
}

/// UAX #29 Prepend characters: join to the following character, not the previous one.
fn is_grapheme_prepend(c: char) -> bool {
    crate::unicode_tables::is_gcb_prepend(c)
}

fn hangul_joins(prev: char, next: char) -> bool {
    let (a, b) = (crate::unicode_tables::hangul_class(prev), crate::unicode_tables::hangul_class(next));
    matches!((a, b), (1, 1 | 2 | 4 | 5) | (2 | 4, 2 | 3) | (3 | 5, 3))
}

fn is_extended_pictographic(c: char) -> bool {
    crate::unicode_tables::is_extended_pictographic(c)
}

fn is_indic_consonant(c: char) -> bool {
    crate::unicode_tables::is_incb_consonant(c)
}

fn cluster_last_base(prev: &str) -> Option<char> {
    prev.chars()
        .rev()
        .find(|c| !is_grapheme_extend(*c) && !is_spacing_mark(*c))
}

fn prev_ends_ep_zwj(prev: &str) -> bool {
    let mut it = prev.chars().rev();
    if it.next() != Some('\u{200D}') {
        return false;
    }
    for c in it {
        if is_grapheme_extend(c)
            || is_spacing_mark(c)
            || is_emoji_tag(c)
            || matches!(c, '\u{1F3FB}'..='\u{1F3FF}')
        {
            continue;
        }
        return is_extended_pictographic(c);
    }
    false
}

fn prev_has_indic_linker_context(prev: &str) -> bool {
    let mut saw_linker = false;
    let mut saw_consonant = false;
    for c in prev.chars().rev() {
        if c == '\u{200C}' {
            return false;
        }
        if crate::unicode_tables::is_incb_linker(c) {
            saw_linker = true;
            continue;
        }
        if c == '\u{200D}'
            || is_grapheme_extend(c)
            || is_spacing_mark(c)
            || crate::unicode_tables::is_incb_extend(c)
            || c.width() == Some(0)
        {
            continue;
        }
        if is_indic_consonant(c) {
            saw_consonant = true;
        }
        break;
    }
    saw_linker && saw_consonant
}

/// Whether `c` continues the previous cluster according to the UAX #29 rules
/// that apply to cell storage (except Prepend/Control/CR/LF handled elsewhere).
fn should_join_prev(prev: &str, c: char) -> bool {
    if is_grapheme_extend(c) || is_spacing_mark(c) || c == '\u{20E3}' {
        return true;
    }
    if matches!(c, '\u{1F3FB}'..='\u{1F3FF}') {
        return true;
    }
    if is_regional_indicator(c) {
        let tail = prev.chars().rev().take_while(|ch| is_regional_indicator(*ch)).count();
        if tail % 2 == 1 {
            return true;
        }
    }
    let Some(last) = cluster_last_base(prev) else { return false };
    if hangul_joins(last, c) {
        return true;
    }
    if is_extended_pictographic(c) && prev_ends_ep_zwj(prev) {
        return true;
    }
    if is_indic_consonant(c) && prev_has_indic_linker_context(prev) {
        return true;
    }
    false
}

fn is_spacing_mark(c: char) -> bool {
    crate::unicode_tables::is_gcb_spacing_mark(c)
}

/// Split a string into extended grapheme clusters (for UI width/truncation).
pub fn split_graphemes(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    if s.is_ascii() {
        return s.char_indices().map(|(i, c)| &s[i..i + c.len_utf8()]).collect();
    }
    let boundaries: Vec<usize> = s.char_indices().map(|(i, _)| i).skip(1).collect();
    let mut out = Vec::new();
    let mut start = 0usize;
    for boundary in boundaries {
        let prev = &s[start..boundary];
        let next_ch = s[boundary..].chars().next().unwrap();
        let joins = prev.chars().all(is_grapheme_prepend) || should_join_prev(prev, next_ch);
        if !joins {
            out.push(&s[start..boundary]);
            start = boundary;
        }
    }
    out.push(&s[start..]);
    out
}

/// Cell width for one grapheme cluster (wide emoji/ZWJ/keycap/RI/Hangul).
pub fn grapheme_width(cluster: &str) -> usize {
    use unicode_width::UnicodeWidthChar;
    if cluster.is_ascii() {
        return cluster
            .chars()
            .map(|c| if c.is_ascii_control() { 0 } else { 1 })
            .sum();
    }
    let chars: Vec<char> = cluster.chars().collect();
    let base = chars
        .iter()
        .copied()
        .find(|c| !is_grapheme_prepend(*c) && c.width().unwrap_or(0) > 0);
    let has_zwj = chars.contains(&'\u{200D}');
    let has_keycap = chars.contains(&'\u{20E3}');
    let has_vs16 = chars.contains(&'\u{FE0F}');
    let ri_count = chars.iter().filter(|c| is_regional_indicator(**c)).count();
    if let Some(b) = base {
        if (has_zwj && is_extended_pictographic(b)) || has_keycap || ri_count >= 2 {
            return 2;
        }
        if has_vs16 && is_extended_pictographic(b) {
            return 2;
        }
        if crate::unicode_tables::hangul_class(b) != 0 {
            return 2;
        }
        return b.width().unwrap_or(1).max(1).min(2);
    }
    1
}

fn compose_mark(base: char, mark: char) -> Option<char> {
    let lower = base.to_ascii_lowercase();
    let pairs: &[(char, char)] = match mark {
        '\u{0300}' => &[('a', 'à'), ('e', 'è'), ('i', 'ì'), ('o', 'ò'), ('u', 'ù'), ('ă', 'ằ'), ('â', 'ầ'), ('ê', 'ề'), ('ô', 'ồ'), ('ơ', 'ờ'), ('ư', 'ừ')],
        '\u{0301}' => &[('a', 'á'), ('c', 'ć'), ('e', 'é'), ('i', 'í'), ('n', 'ń'), ('o', 'ó'), ('s', 'ś'), ('u', 'ú'), ('y', 'ý'), ('z', 'ź'), ('ă', 'ắ'), ('â', 'ấ'), ('ê', 'ế'), ('ô', 'ố'), ('ơ', 'ớ'), ('ư', 'ứ')],
        '\u{0302}' => &[('a', 'â'), ('c', 'ĉ'), ('e', 'ê'), ('g', 'ĝ'), ('h', 'ĥ'), ('i', 'î'), ('j', 'ĵ'), ('o', 'ô'), ('s', 'ŝ'), ('u', 'û'), ('w', 'ŵ'), ('y', 'ŷ')],
        '\u{0303}' => &[('a', 'ã'), ('n', 'ñ'), ('o', 'õ'), ('ă', 'ẵ'), ('â', 'ẫ'), ('ê', 'ễ'), ('ô', 'ỗ'), ('ơ', 'ỡ'), ('ư', 'ữ')],
        '\u{0308}' => &[('a', 'ä'), ('e', 'ë'), ('i', 'ï'), ('o', 'ö'), ('u', 'ü'), ('y', 'ÿ')],
        '\u{0327}' => &[('c', 'ç'), ('s', 'ş'), ('t', 'ţ')],
        '\u{030C}' => &[('c', 'č'), ('d', 'ď'), ('e', 'ě'), ('n', 'ň'), ('r', 'ř'), ('s', 'š'), ('t', 'ť'), ('z', 'ž')],
        '\u{030A}' => &[('a', 'å'), ('u', 'ů')],
        '\u{0304}' => &[('a', 'ā'), ('e', 'ē'), ('i', 'ī'), ('o', 'ō'), ('u', 'ū')],
        '\u{0306}' => &[('a', 'ă'), ('e', 'ĕ'), ('g', 'ğ'), ('i', 'ĭ'), ('o', 'ŏ'), ('u', 'ŭ')],
        '\u{0309}' => &[('a', 'ả'), ('ă', 'ẳ'), ('â', 'ẩ'), ('e', 'ẻ'), ('ê', 'ể'), ('i', 'ỉ'), ('o', 'ỏ'), ('ô', 'ổ'), ('ơ', 'ở'), ('u', 'ủ'), ('ư', 'ử'), ('y', 'ỷ')],
        '\u{0323}' => &[('a', 'ạ'), ('ă', 'ặ'), ('â', 'ậ'), ('e', 'ẹ'), ('ê', 'ệ'), ('i', 'ị'), ('o', 'ọ'), ('ô', 'ộ'), ('ơ', 'ợ'), ('u', 'ụ'), ('ư', 'ự'), ('y', 'ỵ')],
        _ => &[],
    };
    let ch = pairs.iter().find(|(b, _)| *b == base || *b == lower).map(|(_, c)| *c)?;
    if base.is_uppercase() {
        ch.to_uppercase().next()
    } else {
        Some(ch)
    }
}

fn parse_osc_rgb(s: &str) -> Option<u32> {
    if s.starts_with('#') || s.starts_with("rgb:") {
        crate::config::parse_color(s)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(cols: usize, rows: usize) -> (Terminal, vte::Parser) {
        (Terminal::new(cols, rows, 1 << 20), vte::Parser::new())
    }
    fn run(t: &mut Terminal, p: &mut vte::Parser, s: &str) {
        for &b in s.as_bytes() {
            p.advance(t, b);
        }
    }
    fn row_text(t: &Terminal, y: usize) -> String {
        t.screen().row(y).iter().filter(|c| !c.is_widecont()).map(|c| c.ch()).collect()
    }

    #[test]
    fn prints_and_wraps() {
        let (mut t, mut p) = term(5, 3);
        run(&mut t, &mut p, "abcdefg");
        assert_eq!(row_text(&t, 0), "abcde");
        assert_eq!(row_text(&t, 1), "fg   ");
        assert!(t.screen().row(0)[4].is_wrapped());
        assert_eq!(t.cursor(), (2, 1));
    }

    #[test]
    fn crlf_and_scrollback() {
        let (mut t, mut p) = term(4, 2);
        run(&mut t, &mut p, "aa\r\nbb\r\ncc");
        assert_eq!(t.scrollback.len(), 1);
        assert_eq!(row_text(&t, 0), "bb  ");
        assert_eq!(row_text(&t, 1), "cc  ");
    }

    #[test]
    fn cursor_moves_and_erase() {
        let (mut t, mut p) = term(10, 4);
        run(&mut t, &mut p, "hello\x1b[2;3Hxy\x1b[1;1H\x1b[K");
        assert_eq!(row_text(&t, 0), "          ");
        assert_eq!(row_text(&t, 1), "  xy      ");
    }

    #[test]
    fn sgr_colors() {
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "\x1b[31mR\x1b[1;38;2;1;2;3mT\x1b[0mN");
        let r = t.screen().cell(0, 0);
        assert_eq!(r.fg, color_indexed(1));
        let x = t.screen().cell(1, 0);
        assert_eq!(x.fg, color_rgb(1, 2, 3));
        assert_ne!(x.attrs() & A_BOLD, 0);
        assert_eq!(t.screen().cell(2, 0).fg, C_DEFAULT);
    }

    #[test]
    fn alt_screen_roundtrip() {
        let (mut t, mut p) = term(5, 3);
        run(&mut t, &mut p, "main");
        run(&mut t, &mut p, "\x1b[?1049hALT");
        assert_eq!(row_text(&t, 0), "ALT  ");
        run(&mut t, &mut p, "\x1b[?1049l");
        assert_eq!(row_text(&t, 0), "main ");
        assert_eq!(t.cursor(), (4, 0));
    }

    #[test]
    fn wide_chars() {
        let (mut t, mut p) = term(6, 2);
        run(&mut t, &mut p, "a\u{4e2d}b");
        let c = t.screen().cell(1, 0);
        assert!(c.is_wide());
        let cont = t.screen().cell(2, 0);
        assert!(cont.is_widecont());
        assert_eq!(t.screen().cell(3, 0).ch(), 'b');
        assert_eq!(row_text(&t, 0), "a\u{4e2d}b  ");
    }

    #[test]
    fn resize_and_scrollback_cap() {
        let mut t = Terminal::new(10, 2, 10 * 12 * 2);
        let mut p = vte::Parser::new();
        run(&mut t, &mut p, "1\r\n2\r\n3\r\n4\r\n5");
        assert!(t.scrollback.len() <= 2);
        assert_eq!(row_text(&t, 1), "5         ");
        t.resize(20, 4);
        assert_eq!(t.cols(), 20);
        assert_eq!(t.rows(), 4);
    }

    #[test]
    fn selection_across_lines() {
        let (mut t, mut p) = term(5, 3);
        run(&mut t, &mut p, "abcde12345");
        let txt = t.selection_text((0, 0), (0, 4));
        assert_eq!(txt, "abcde");
        let txt = t.selection_text((0, 1), (1, 2));
        assert_eq!(txt, "bcde123");
    }

    #[test]
    fn selection_block_extracts_columns() {
        let (mut t, mut p) = term(6, 3);
        run(&mut t, &mut p, "abcde\r\nfghij\r\nklmno");
        let txt = t.selection_text_block((0, 1), (2, 3));
        assert_eq!(txt, "bcd\nghi\nlmn");
        assert_eq!(t.selection_text_block((2, 3), (0, 1)), "bcd\nghi\nlmn");
    }

    #[test]
    fn osc_title() {
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "\x1b]2;hello\x07\x1b]52;c;aGk=\x07");
        assert_eq!(t.title, "hello");
    }

    #[test]
    fn reflow_widening() {
        let (mut t, mut p) = term(10, 4);
        run(&mut t, &mut p, "abcdefghijKLMNO");
        assert_eq!(row_text(&t, 0), "abcdefghij");
        assert_eq!(row_text(&t, 1), "KLMNO     ");
        t.resize(20, 4);
        assert_eq!(row_text(&t, 0), "abcdefghijKLMNO     ");
        assert_eq!(row_text(&t, 1), "                    ");
        assert_eq!(t.cursor(), (15, 0));
    }

    #[test]
    fn reflow_narrowing_and_cursor() {
        let (mut t, mut p) = term(20, 4);
        run(&mut t, &mut p, "ABCDEFGHIJKLMNOPQRSTUVWXY");
        assert_eq!(t.cursor(), (5, 1));
        t.resize(10, 4);
        assert_eq!(row_text(&t, 0), "ABCDEFGHIJ");
        assert_eq!(row_text(&t, 1), "KLMNOPQRST");
        assert_eq!(row_text(&t, 2), "UVWXY     ");
        assert!(t.screen().row(0)[9].is_wrapped());
        assert!(t.screen().row(1)[9].is_wrapped());
        assert!(!t.screen().row(2)[9].is_wrapped());
        assert_eq!(t.cursor(), (5, 2));
    }

    #[test]
    fn reflow_scrollback_lines() {
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "0123456789abcdefghij\r\nlast");
        // Wrapped logical line 20 chars + explicit newline + "last".
        t.resize(20, 3);
        assert_eq!(row_text(&t, 0), "0123456789abcdefghij");
        assert_eq!(row_text(&t, 1), "last                ");
    }

    #[test]
    fn mouse_modes() {
        let (mut t, mut p) = term(10, 2);
        assert!(!t.mouse_tracking());
        run(&mut t, &mut p, "\x1b[?1000h\x1b[?1006h");
        assert!(t.mouse_tracking());
        assert!(t.mouse_sgr);
        assert!(!t.mouse_button_motion());
        run(&mut t, &mut p, "\x1b[?1002h");
        assert!(t.mouse_button_motion());
        run(&mut t, &mut p, "\x1b[?1003h");
        assert!(t.mouse_any_motion());
        run(&mut t, &mut p, "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l");
        assert!(!t.mouse_tracking());
        assert!(!t.mouse_sgr);
    }

    #[test]
    fn reflow_streaming_large_scrollback_cap_and_visible_tail() {
        let mut t = Terminal::new(24, 4, 24 * 12 * 16);
        let mut p = vte::Parser::new();
        for i in 0..200 {
            if i > 0 {
                run(&mut t, &mut p, "\r\n");
            }
            run(&mut t, &mut p, &format!("line {:03} abcdefghijklmnop", i));
        }
        assert!(t.scrollback.len() <= 16);
        t.resize(12, 4);
        assert_eq!((t.cols(), t.rows()), (12, 4));
        assert!(t.scrollback.len() <= 16);
        let visible: String = t
            .screen()
            .cells
            .chunks(t.cols())
            .map(|r| r.iter().map(|c| c.ch()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(visible.contains("line 199"), "visible tail: {}", visible);
        t.resize(48, 6);
        assert_eq!((t.cols(), t.rows()), (48, 6));
        let visible: String = t
            .screen()
            .cells
            .chunks(t.cols())
            .map(|r| r.iter().map(|c| c.ch()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(visible.contains("line 199"), "visible tail: {}", visible);
    }

    #[test]
    fn fuzz_parser_and_reflow_invariants() {
        let mut seed: u64 = 0x9e3779b97f4a7c15;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let alphabet: &[u8] = b"\x1b[]()#;?0123456789hlmABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz \r\n\t\x08\x07\x0c\x00\x7f\x9b\x9d\xc2\xa0\xe2\x80\x80\xf0\x9f\x93\xa6\xff";
        let mut t = Terminal::new(40, 12, 64 * 1024);
        let mut p = vte::Parser::new();
        for step in 0..2500u32 {
            let n = (rnd() % 72 + 1) as usize;
            let mut chunk = Vec::with_capacity(n);
            for _ in 0..n {
                chunk.push(alphabet[(rnd() as usize) % alphabet.len()]);
            }
            t.feed(&mut p, &chunk);
            assert!(t.cols() >= 1 && t.rows() >= 1);
            let (cx, cy) = t.cursor();
            assert!(cx < t.cols() && cy < t.rows());
            assert_eq!(t.screen().cells.len(), t.cols() * t.rows());
            let sb = t.scrollback.len();
            assert!(t.line_cells(sb + t.rows() - 1).is_some());
            if step % 29 == 0 {
                let cols = (rnd() % 90 + 1) as usize;
                let rows = (rnd() % 32 + 1) as usize;
                t.resize(cols, rows);
                assert_eq!((t.cols(), t.rows()), (cols, rows));
                let (cx, cy) = t.cursor();
                assert!(cx < cols && cy < rows);
                let sb = t.scrollback.len();
                assert!(t.line_cells(sb + rows - 1).is_some());
            }
        }
        let flood = "\x1b[".repeat(500);
        t.feed(&mut p, flood.as_bytes());
        let (cx, cy) = t.cursor();
        assert!(cx < t.cols() && cy < t.rows());
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;
    use vte::Parser;

    fn term(cols: usize, rows: usize) -> (Terminal, Parser) {
        (Terminal::new(cols, rows, 4096), Parser::new())
    }
    fn run(t: &mut Terminal, p: &mut Parser, s: &str) {
        t.feed(p, s.as_bytes());
    }
    fn dump_text(t: &Terminal) -> String {
        let mut out = String::new();
        for y in 0..t.rows() {
            if let Some(cells) = t.line_cells(y) {
                for c in cells {
                    if !c.is_widecont() && !c.is_pad() {
                        out.push(c.ch());
                    }
                }
            }
        }
        out
    }

    #[test]
    fn osc7_cwd_and_color_queries() {
        let mut t = Terminal::new(20, 3, 4096);
        let mut p = Parser::new();
        t.query_fg = 0x112233;
        t.query_bg = 0x445566;
        t.feed(&mut p, b"\x1b]7;file://host/tmp/a%20b\x07");
        assert_eq!(t.cwd.as_deref(), Some("/tmp/a b"));
        t.feed(&mut p, b"\x1b]10;?\x07\x1b]11;?\x07");
        let replies = String::from_utf8_lossy(&t.replies);
        assert!(replies.contains("]10;rgb:1111/2222/3333"), "{}", replies);
        assert!(replies.contains("]11;rgb:4444/5555/6666"), "{}", replies);
        t.feed(&mut p, b"\x1b]11;rgb:ff/00/80\x07");
        assert_eq!(t.query_bg, 0xff0080);
    }

    #[test]
    fn osc_110_111_reset_and_title_query() {
        let mut t = Terminal::new(20, 3, 4096);
        let mut p = Parser::new();
        t.feed(&mut p, b"\x1b]10;#abcdef\x07\x1b]11;#123456\x07");
        assert_eq!((t.query_fg, t.query_bg), (0xabcdef, 0x123456));
        t.feed(&mut p, b"\x1b]110\x07\x1b]111\x07");
        assert_eq!((t.query_fg, t.query_bg), (0xd7dae0, 0x1b1e24));
        t.replies.clear();
        t.feed(&mut p, b"\x1b]10;?\x07\x1b]11;?\x07");
        let r = String::from_utf8_lossy(&t.replies);
        assert!(r.contains("]10;rgb:d7d7/dada/e0e0"), "{}", r);
        assert!(r.contains("]11;rgb:1b1b/1e1e/2424"), "{}", r);

        t.feed(&mut p, b"\x1b]0;hello\x07");
        assert_eq!(t.title, "hello");
        t.replies.clear();
        t.feed(&mut p, b"\x1b]0;?\x07");
        assert_eq!(t.title, "hello");
        assert!(String::from_utf8_lossy(&t.replies).contains("]lhello\x1b\\"));
    }

    #[test]
    fn osc_reset_uses_theme_colors_and_xtwinops_cell_metrics() {
        let mut t = Terminal::new(20, 5, 4096);
        let mut p = Parser::new();
        t.set_theme_colors(0x112233, 0x445566);
        t.set_cell_pixels(9, 17);
        t.feed(&mut p, b"\x1b]10;#abcdef\x07\x1b]11;#010203\x07\x1b]110\x07\x1b]111\x07");
        assert_eq!((t.query_fg, t.query_bg), (0x112233, 0x445566));
        t.replies.clear();
        t.feed(&mut p, b"\x1b[14t\x1b[18t");
        let r = String::from_utf8_lossy(&t.replies);
        assert!(r.contains("\x1b[4;85;180t"), "{}", r);
        assert!(r.contains("\x1b[8;5;20t"), "{}", r);
    }

    #[test]
    fn decscusr_cursor_styles() {
        let mut t = Terminal::new(10, 2, 4096);
        let mut p = Parser::new();
        t.feed(&mut p, b"\x1b[4 q");
        assert_eq!((t.cursor_style, t.cursor_shape(), t.cursor_blink()), (4, 1, false));
        t.feed(&mut p, b"\x1b[6 q");
        assert_eq!((t.cursor_style, t.cursor_shape(), t.cursor_blink()), (6, 2, false));
        t.feed(&mut p, b"\x1b[1 q");
        assert_eq!((t.cursor_style, t.cursor_shape(), t.cursor_blink()), (1, 0, true));
        t.feed(&mut p, b"\x1b[0 q");
        assert_eq!(t.cursor_style, 0);
    }

    #[test]
    fn wide_reflow_repeated_resize_keeps_copy_text() {
        let mut t = Terminal::new(12, 4, 4096);
        let mut p = Parser::new();
        t.feed(&mut p, "a界b界c界d".as_bytes());
        let before = dump_text(&t);
        for (c, r) in [(5, 6), (12, 4), (4, 6), (12, 4), (2, 6), (12, 4)] {
            t.resize(c, r);
            assert!(!dump_text(&t).contains("a 界"), "collapse space after resize {}x{}", c, r);
        }
        let after = dump_text(&t);
        assert_eq!(after.replace(' ', ""), before.replace(' ', ""), "before={before:?} after={after:?}");
        // Very narrow width keeps wide glyph intact where feasible.
        let mut t = Terminal::new(1, 4, 4096);
        let mut p = Parser::new();
        t.feed(&mut p, "界".as_bytes());
        t.resize(2, 4);
        assert!(t.line_cells(0).unwrap().iter().find(|c| c.ch() == '界').is_some());
    }

    #[test]
    fn modern_modes_and_grapheme_marks() {
        let mut t = Terminal::new(10, 2, 4096);
        let mut p = Parser::new();
        t.feed(&mut p, b"\x1b[?2026h");
        assert!(t.sync_output);
        t.feed(&mut p, b"\x1b[?2026l");
        assert!(!t.sync_output);
        t.feed(&mut p, b"\x1b[>5u");
        assert_eq!((t.kitty_flags, t.kitty_stack.len()), (5, 1));
        t.feed(&mut p, b"\x1b[=3;2u");
        assert_eq!(t.kitty_flags, 7);
        t.feed(&mut p, b"\x1b[<u");
        assert_eq!((t.kitty_flags, t.kitty_stack.len()), (0, 0));
        t.feed(&mut p, b"\x1b[?1000h\x1b[?1005h\x1b[?1015h\x1b[?1016h");
        assert!(t.mouse_utf8 && t.mouse_urxvt && t.mouse_pixels);
        t.feed(&mut p, "e\u{301}".as_bytes());
        assert_eq!(t.screen().row(0)[0].ch(), 'é');
        assert_eq!(t.cursor(), (1, 0));

        // Combining mark arriving while wrap_pending attaches to the last cell.
        let (mut t, mut p) = term(1, 3);
        run(&mut t, &mut p, "a\u{301}");
        assert_eq!(t.line_cells(0).unwrap()[0].ch(), 'á');

        // Indic conjunct: consonant after a virama joins the previous cell.
        let (mut t, mut p) = term(4, 2);
        run(&mut t, &mut p, "\u{915}\u{94D}\u{937}");
        assert_eq!(t.cursor(), (1, 0));
        let cell = t.line_cells(0).unwrap()[0];
        assert_eq!(t.cluster_text(&cell), "\u{915}\u{94D}\u{937}");
    }

    #[test]
    fn wide_char_edits_keep_pairs_valid() {
        // 1-column pane in insert mode must not panic or corrupt cells.
        let (mut t, mut p) = term(1, 3);
        run(&mut t, &mut p, "\x1b[4h界A");
        assert_eq!(t.line_cells(0).unwrap()[0].ch(), '界');

        // Overwriting a continuation cell clears its wide lead.
        let (mut t, mut p) = term(4, 2);
        run(&mut t, &mut p, "界a\x1b[1;2HX");
        let row = t.line_cells(0).unwrap();
        assert_eq!(row[0].ch(), ' ');
        assert_eq!(row[1].ch(), 'X');
        assert_eq!(row[2].ch(), 'a');
        assert!(!row.iter().any(|c| c.is_wide() || c.is_widecont()));

        // DCH removing half a wide pair leaves no orphan continuation cell,
        // and removing both cells shifts the remaining text left.
        let (mut t, mut p) = term(4, 2);
        run(&mut t, &mut p, "界ab\x1b[1;1H\x1b[1P");
        let row = t.line_cells(0).unwrap();
        assert!(!row.iter().any(|c| c.is_wide() || c.is_widecont()));
        assert_eq!(row[1].ch(), 'a');
        assert_eq!(row[2].ch(), 'b');
        let (mut t, mut p) = term(4, 2);
        run(&mut t, &mut p, "界ab\x1b[1;1H\x1b[2P");
        let row = t.line_cells(0).unwrap();
        assert_eq!(row[0].ch(), 'a');
        assert_eq!(row[1].ch(), 'b');

        // ECH erasing half a wide pair clears the other half.
        let (mut t, mut p) = term(4, 2);
        run(&mut t, &mut p, "界a\x1b[1;2H\x1b[1X");
        let row = t.line_cells(0).unwrap();
        assert!(!row.iter().any(|c| c.is_wide() || c.is_widecont()));
        assert_eq!(row[2].ch(), 'a');

        // Insert mode shifting through a wide pair keeps pairing normal.
        let (mut t, mut p) = term(5, 2);
        run(&mut t, &mut p, "界ab\x1b[1;2H\x1b[4hZ");
        let row = t.line_cells(0).unwrap();
        let leads = row.iter().filter(|c| c.is_wide()).count();
        let conts = row.iter().filter(|c| c.is_widecont()).count();
        assert_eq!(leads, conts);
    }

    #[test]
    fn protocol_replies_and_guards() {
        let (mut t, mut p) = term(10, 5);
        // LNM (mode 20) must not disable autowrap.
        run(&mut t, &mut p, "\x1b[?20l");
        run(&mut t, &mut p, "x");
        assert_eq!(t.cursor(), (1, 0));
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[?6n");
        assert_eq!(t.replies, b"\x1b[?1;2R");
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[c");
        assert_eq!(t.replies, b"\x1b[?62;22c");
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[>c");
        assert_eq!(t.replies, b"\x1b[>0;95;0c");
        // SGR with an intermediate byte is ignored.
        run(&mut t, &mut p, "\x1b[1$mY");
        let row = t.line_cells(0).unwrap();
        assert_eq!(row[1].ch(), 'Y');
        assert_eq!(row[1].attrs() & A_BOLD, 0);
        // DECSTBM homes to the top margin when origin mode is set.
        run(&mut t, &mut p, "\x1b[?6h\x1b[2;4r");
        assert_eq!(t.cursor(), (0, 1));
        assert!(t.screen().origin);
    }

    #[test]
    fn osc_palette_and_color_overrides() {
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "\x1b]4;1;rgb:ff/00/00\x07");
        assert_eq!(t.palette_override[1], Some(0xff0000));
        t.replies.clear();
        run(&mut t, &mut p, "\x1b]4;1;?\x07");
        assert!(String::from_utf8_lossy(&t.replies).contains("]4;1;rgb:ffff/0000/0000"));
        run(&mut t, &mut p, "\x1b]104;1\x07");
        assert_eq!(t.palette_override[1], None);
        run(&mut t, &mut p, "\x1b]10;#112233\x07\x1b]11;#445566\x07\x1b]12;#778899\x07");
        assert!(t.fg_explicit && t.bg_explicit);
        assert_eq!((t.query_fg, t.query_bg, t.cursor_override), (0x112233, 0x445566, Some(0x778899)));
        t.replies.clear();
        run(&mut t, &mut p, "\x1b]10;?\x07\x1b]12;?\x07");
        let r = String::from_utf8_lossy(&t.replies);
        assert!(r.contains("]10;rgb:1111/2222/3333"));
        assert!(r.contains("]12;rgb:7777/8888/9999"));
    }

    #[test]
    fn scrollback_text_joins_wraps_and_trims_blank_rows() {
        let (mut t, mut p) = term(5, 3);
        run(&mut t, &mut p, "abcdeFGH\r\n");
        assert_eq!(t.scrollback_text(), "abcdeFGH\n");
        let (mut t, mut p) = term(20, 4);
        run(&mut t, &mut p, "one\r\ntwo\r\n");
        assert_eq!(t.scrollback_text(), "one\ntwo\n");
    }

    #[test]
    fn selection_trims_trailing_spaces_on_last_line() {
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "ab   \r\ncd  ");
        assert_eq!(t.selection_text((0, 0), (1, 3)), "ab\ncd");
        assert_eq!(t.selection_text((0, 0), (0, 4)), "ab");
    }

    #[test]
    fn osc52_clipboard_set_and_query() {
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(t.clipboard_writes.len(), 1);
        assert_eq!(t.clipboard_writes[0].0, 'c');
        assert_eq!(t.clipboard_writes[0].1, b"hello");
        run(&mut t, &mut p, "\x1b]52;p;?\x07");
        assert_eq!(t.clipboard_queries, vec!['p']);
    }

    #[test]
    fn osc8_links_under_text() {
        let (mut t, mut p) = term(20, 2);
        run(&mut t, &mut p, "\x1b]8;;https://example.com\x07link\x1b]8;;\x07");
        assert_eq!(t.link_at(0, 0), Some("https://example.com"));
        assert_eq!(t.link_at(0, 3), Some("https://example.com"));
        assert_eq!(t.link_at(0, 4), None);
        let spans = crate::url::find_link_spans(&t, 0, 2);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].url, "https://example.com");
    }

    #[test]
    fn extended_grapheme_clusters() {
        // Spacing vowel sign attaches to the consonant cell.
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "\u{915}\u{93E}");
        assert_eq!(t.cursor(), (1, 0));
        let cell = t.line_cells(0).unwrap()[0];
        assert_eq!(t.cluster_text(&cell), "\u{915}\u{93E}");

        // Indic conjunct with nukta, virama and ZWJ stays one cluster.
        let (mut t, mut p) = term(10, 2);
        let seq = "\u{915}\u{93C}\u{94D}\u{200D}\u{937}";
        run(&mut t, &mut p, seq);
        assert_eq!(t.cursor(), (1, 0));
        let cell = t.line_cells(0).unwrap()[0];
        assert_eq!(t.cluster_text(&cell), seq);

        // ZWNJ breaks the conjunct: the next consonant starts a new cell.
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "\u{915}\u{94D}\u{200C}\u{937}");
        assert_eq!(t.cursor(), (2, 0));

        // Keycap and emoji tag sequences attach extenders to the base cell.
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "1\u{FE0F}\u{20E3}");
        let cell = t.line_cells(0).unwrap()[0];
        assert_eq!(t.cluster_text(&cell), "1\u{FE0F}\u{20E3}");
        assert_eq!(t.cursor(), (2, 0));

        let (mut t, mut p) = term(10, 2);
        let tag = "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}";
        run(&mut t, &mut p, tag);
        let cell = t.line_cells(0).unwrap()[0];
        assert_eq!(t.cluster_text(&cell), tag);

        // Regional indicators pair into flag clusters, then start a new pair.
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "\u{1F1FA}\u{1F1F8}\u{1F1EC}\u{1F1E7}");
        let clusters: Vec<String> = t
            .line_cells(0)
            .unwrap()
            .iter()
            .filter(|c| !c.is_widecont() && (c.cluster != 0 || c.ch() != ' '))
            .map(|c| t.cluster_text(c))
            .collect();
        assert_eq!(clusters, vec!["\u{1F1FA}\u{1F1F8}", "\u{1F1EC}\u{1F1E7}"]);
    }

    #[test]
    fn wide_cluster_upgrade_preserves_neighbors() {
        // Emoji presentation selector widens a narrow heart cell and shifts 'b'.
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "a\u{2764}\u{FE0F}b");
        assert_eq!(t.cursor(), (4, 0));
        let cells = t.line_cells(0).unwrap();
        assert_eq!(cells[0].ch(), 'a');
        assert!(cells[1].is_wide());
        assert_eq!(t.cluster_text(&cells[1]), "\u{2764}\u{FE0F}");
        assert!(cells[2].is_widecont());
        assert_eq!(cells[3].ch(), 'b');

        // Keycap sequence upgrades the digit cell to wide.
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "1\u{FE0F}\u{20E3}x");
        assert_eq!(t.cursor(), (3, 0));
        let cells = t.line_cells(0).unwrap();
        assert!(cells[0].is_wide());
        assert!(cells[1].is_widecont());
        assert_eq!(cells[2].ch(), 'x');

        // Regional indicator pair becomes a 2-cell flag cluster.
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "\u{1F1FA}\u{1F1F8}x");
        assert_eq!(t.cursor(), (3, 0));
        let cells = t.line_cells(0).unwrap();
        assert!(cells[0].is_wide());
        assert!(cells[1].is_widecont());
        assert_eq!(cells[2].ch(), 'x');

        // Combining accent stays narrow.
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "e\u{301}x");
        assert_eq!(t.cursor(), (2, 0));
        let cells = t.line_cells(0).unwrap();
        assert!(!cells[0].is_wide());
        assert_eq!(cells[1].ch(), 'x');
    }

    #[test]
    fn osc133_prompt_marks() {
        let (mut t, mut p) = term(20, 4);
        run(&mut t, &mut p, "\x1b]133;A\x07$ ls\r\n\x1b]133;D;1\x07");
        assert!(t.prompt_marks.iter().any(|m| m.kind == 'A'));
        assert!(t.prompt_marks.iter().any(|m| m.kind == 'D'));
        assert_eq!(t.prompt_marks.iter().find(|m| m.kind == 'D').unwrap().exit_code, Some(1));
        let before = t.prompt_marks.len();
        t.clear_scrollback();
        assert!(t.prompt_marks.len() <= before);
    }

    #[test]
    fn osc133_failed_command_navigation() {
        let (mut t, mut p) = term(30, 6);
        run(
            &mut t,
            &mut p,
            "\x1b]133;A\x07$ true\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ false\r\n\x1b]133;D;127\x07\x1b]133;A\x07$ ok\r\n\x1b]133;D;0\x07",
        );
        let d_lines: Vec<(usize, Option<i32>)> = t
            .prompt_marks
            .iter()
            .filter(|m| m.kind == 'D')
            .map(|m| (m.line, m.exit_code))
            .collect();
        assert_eq!(d_lines.len(), 3);
        assert_eq!(d_lines[0].1, Some(0));
        assert_eq!(d_lines[1].1, Some(127));
        assert_eq!(d_lines[2].1, Some(0));
        let a_lines: Vec<usize> = t.prompt_marks.iter().filter(|m| m.kind == 'A').map(|m| m.line).collect();
        let failed_prompt = a_lines[1];
        let entries = t.prompt_entries();
        assert_eq!(prompt_entry_target(&entries, 0, true, true).map(|e| e.prompt_line), Some(failed_prompt));
        assert_eq!(prompt_entry_target(&entries, usize::MAX, false, true).map(|e| e.prompt_line), Some(failed_prompt));
        assert_eq!(prompt_entry_target(&entries, 0, true, false).map(|e| e.prompt_line), Some(a_lines[1]));
    }

    #[test]
    fn decaln_decstr_xtversion_and_xtgettcap() {
        let (mut t, mut p) = term(12, 3);
        run(&mut t, &mut p, "hello");
        t.feed(&mut p, b"\x1b#8");
        assert_eq!(t.screen().row(0)[0].ch(), 'E');
        assert_eq!(t.cursor(), (0, 0));
        t.feed(&mut p, b"\x1b[?1h\x1b[4h\x1b[2;3r\x1b[1;31mX");
        t.feed(&mut p, b"\x1b[!p");
        assert!(!t.screen().origin && !t.screen().insert && t.screen().autowrap);
        assert_eq!((t.screen().scroll_top, t.screen().scroll_bottom), (0, 2));
        t.replies.clear();
        t.feed(&mut p, b"\x1b[>q");
        let r = String::from_utf8_lossy(&t.replies).into_owned();
        assert!(r.contains("\x1bP>|vesper "), "{:?}", r);
        t.replies.clear();
        // XTGETTCAP TN -> hex 544E, reply hex "vesper" = 766573706572
        t.feed(&mut p, b"\x1bP+q544E\x1b\\");
        let r = String::from_utf8_lossy(&t.replies).into_owned();
        assert!(r.contains("1+r544E=766573706572"), "{:?}", r);
        t.replies.clear();
        t.feed(&mut p, b"\x1bP+q4E4F\x1b\\");
        let r = String::from_utf8_lossy(&t.replies).into_owned();
        assert!(r.contains("0+r4E4F"), "{:?}", r);
    }

    #[test]
    fn marks_progress_iterm2_inline_and_notifications() {
        let (mut t, mut p) = term(20, 6);
        run(&mut t, &mut p, "\x1b]9;4;1;42\x07");
        assert_eq!(t.progress, Some((1, 42)));
        run(&mut t, &mut p, "\x1b]1337;SetMark\x07");
        assert_eq!(t.marks.len(), 1);
        assert_eq!(mark_jump_target(&t.marks, 0, true), None);
        assert_eq!(mark_jump_target(&t.marks, 1, false), Some(t.marks[0]));
        run(&mut t, &mut p, "\x1b]1337;Notify=title;body\x07");
        assert!(t.notifications.iter().any(|(a, b)| a == "title" && b == "body"));
        let rgba = [255u8, 0, 0, 255].repeat(4);
        let png = encode_png_rgba(2, 2, &rgba).unwrap();
        let seq = format!("\x1b]1337;File=inline=1;width=32;height=32:{}\x07", base64_encode(&png));
        run(&mut t, &mut p, &seq);
        assert_eq!(t.images.len(), 1);
        assert_eq!((t.images[0].cell_w, t.images[0].cell_h), (4, 2));
        run(&mut t, &mut p, "\x1b]9;4;0\x07");
        assert_eq!(t.progress, None);
    }

    #[test]
    fn dcs_decrqss_and_styled_underline_state() {
        let (mut t, mut p) = term(20, 6);
        run(&mut t, &mut p, "\x1b[2;5r");
        t.feed(&mut p, b"\x1bP$qr\x1b\\");
        assert!(String::from_utf8_lossy(&t.replies).contains("\x1bP1$r2;5r\x1b\\"));
        t.replies.clear();
        t.feed(&mut p, b"\x1bP$qm\x1b\\");
        assert!(String::from_utf8_lossy(&t.replies).contains("\x1bP1$r0m\x1b\\"));
        t.replies.clear();
        t.feed(&mut p, b"\x1bP$qZ\x1b\\");
        assert_eq!(t.replies, b"\x1bP0$r\x1b\\");
        run(&mut t, &mut p, "\x1b[4:3;58;2;1;2;3mX");
        let cell = t.line_cells(t.scrollback.len()).unwrap()[t.cursor().1.min(19)];
        assert!(cell.attrs() & A_UNDERLINE != 0);
        assert_eq!((cell.ul_color >> UL_STYLE_SHIFT) & 0xF, 3);
        assert_eq!(cell.ul_color & 0x00ff_ffff, 0x010203);
    }

    #[test]
    fn osc9_progress_is_not_a_notification() {
        let mut t = Terminal::new(20, 2, 4096);
        let mut p = Parser::new();
        t.feed(&mut p, b"\x1b]9;4;3\x07\x1b]9;4;1;50\x07");
        assert!(t.notifications.is_empty());
        t.feed(&mut p, b"\x1b]9;hello\x07");
        assert_eq!(t.notifications.len(), 1);
        assert_eq!(t.notifications[0].1, "hello");
    }

    #[test]
    fn focus_blink_modify_modes() {
        let mut t = Terminal::new(10, 2, 4096);
        let mut p = Parser::new();
        t.feed(&mut p, b"\x1b[?1004h\x1b[?12l");
        assert!(t.focus_report);
        assert!(!t.cursor_blink());
        t.feed(&mut p, b"\x1b[?12h\x1b[>4;2m");
        assert!(t.cursor_blink());
        assert_eq!(t.modify_other_keys, 2);
    }

    #[test]
    fn uax29_hangul_prepend_and_zwj_boundaries() {
        let (mut t, mut p) = term(10, 2);
        let hangul = "\u{1100}\u{1161}\u{11A8}";
        run(&mut t, &mut p, hangul);
        let clusters: Vec<String> = t
            .line_cells(0)
            .unwrap()
            .iter()
            .filter(|c| !c.is_widecont() && (c.cluster != 0 || c.ch() != ' '))
            .map(|c| t.cluster_text(c))
            .collect();
        assert_eq!(clusters, vec![hangul]);
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "\u{AC00}\u{11A8}");
        let cell = t.line_cells(0).unwrap()[0];
        assert_eq!(t.cluster_text(&cell), "\u{AC00}\u{11A8}");

        // Prepend joins the following visible character, keeping its width.
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "\u{0600}1");
        assert_eq!(t.cursor(), (1, 0));
        let cell = t.line_cells(0).unwrap()[0];
        assert_eq!(t.cluster_text(&cell), "\u{0600}1");
        assert_eq!(cell.ch(), '1');

        // ZWJ joins the previous cluster, but a following non-pictographic
        // character starts a new cluster (GB11).
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "a\u{200D}b");
        assert_eq!(t.cursor(), (2, 0));
        let clusters: Vec<String> = t
            .line_cells(0)
            .unwrap()
            .iter()
            .filter(|c| !c.is_widecont() && (c.cluster != 0 || c.ch() != ' '))
            .map(|c| t.cluster_text(c))
            .collect();
        assert_eq!(clusters, vec!["a\u{200D}", "b"]);

        // Emoji ZWJ sequence still joins after ZWJ because the base is Extended_Pictographic.
        let (mut t, mut p) = term(10, 2);
        let fam = "\u{1F468}\u{200D}\u{1F469}";
        run(&mut t, &mut p, fam);
        let clusters: Vec<String> = t
            .line_cells(0)
            .unwrap()
            .iter()
            .filter(|c| !c.is_widecont() && (c.cluster != 0 || c.ch() != ' '))
            .map(|c| t.cluster_text(c))
            .collect();
        assert_eq!(clusters, vec![fam]);
    }

    #[test]
    fn osc133_output_blocks_and_navigation() {
        let (mut t, mut p) = term(30, 8);
        run(
            &mut t,
            &mut p,
            "\x1b]133;A\x07$ \x1b]133;B\x07echo hi\r\n\x1b]133;C\x07hello one\r\nhello two\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07false\r\n\x1b]133;C\x07err line\r\n\x1b]133;D;1\x07",
        );
        let entries = t.prompt_entries();
        assert_eq!(entries.len(), 2);
        let out0 = t.prompt_output_text(&entries[0]);
        assert_eq!(out0, "hello one\nhello two");
        let out1 = t.prompt_output_text(&entries[1]);
        assert_eq!(out1, "err line");
        let first = prompt_output_target(&entries, 0, true).unwrap();
        assert_eq!(first.output_line, entries[0].output_line);
        let next = prompt_output_target(&entries, entries[0].output_line.unwrap(), true).unwrap();
        assert_eq!(next.output_line, entries[1].output_line);
        let prev = prompt_output_target(&entries, entries[1].output_line.unwrap(), false).unwrap();
        assert_eq!(prev.output_line, entries[0].output_line);
    }

    #[test]
    fn osc133_rich_prompt_metadata_and_entries() {
        let (mut t, mut p) = term(30, 6);
        t.tick_animations(100);
        run(
            &mut t,
            &mut p,
            "\x1b]133;A;aid=7;cwd=/home/u/proj;user=alice;host=box\x07$ \x1b]133;B\x07ls -la\r\n\x1b]133;C\x07out\r\n",
        );
        t.tick_animations(350);
        run(&mut t, &mut p, "\x1b]133;D;0\x07");
        let entries = t.prompt_entries();
        assert_eq!(entries.len(), 1);
        let e = &entries[0];
        assert_eq!(e.aid, Some(7));
        assert_eq!(e.cwd.as_deref(), Some("/home/u/proj"));
        assert_eq!(e.user.as_deref(), Some("alice"));
        assert_eq!(e.host.as_deref(), Some("box"));
        assert_eq!(e.cmdline.as_deref(), Some("ls -la"));
        assert_eq!(e.exit_code, Some(0));
        assert!(!e.failed());
        assert_eq!(e.duration_ms(), Some(250));
        assert!(e.output_line.is_some());
        assert!(e.end_line.is_some());

        // Explicit cmdline metadata, failed exit and navigation helpers.
        t.tick_animations(400);
        run(
            &mut t,
            &mut p,
            "\x1b]133;A;aid=8\x07$ \x1b]133;B\x07false\x1b]133;C;cmdline=false\x07\x1b]133;D;2\x07",
        );
        let entries = t.prompt_entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].aid, Some(8));
        assert_eq!(entries[1].cmdline.as_deref(), Some("false"));
        assert_eq!(entries[1].exit_code, Some(2));
        assert!(entries[1].failed());
        let failed = prompt_entry_target(&entries, 0, true, true).unwrap();
        assert_eq!(failed.prompt_line, entries[1].prompt_line);
        assert_eq!(failed.cmdline.as_deref(), Some("false"));
        let next = prompt_entry_target(&entries, entries[0].prompt_line, true, false).unwrap();
        assert_eq!(next.prompt_line, entries[1].prompt_line);
        let prev = prompt_entry_target(&entries, entries[1].prompt_line, false, false).unwrap();
        assert_eq!(prev.prompt_line, entries[0].prompt_line);
        assert_eq!(
            prompt_entry_target(&entries, 0, true, true).map(|e| e.prompt_line),
            Some(entries[1].prompt_line)
        );
    }

    #[test]
    fn zwj_and_emoji_cluster_storage() {
        let mut t = Terminal::new(10, 2, 4096);
        let mut p = Parser::new();
        let fam = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        t.feed(&mut p, fam.as_bytes());
        let cell = t.screen().cells[0];
        assert!(cell.cluster != 0);
        assert_eq!(t.cluster_text(&cell), fam);
        assert_eq!(t.cursor(), (2, 0));
    }

    #[test]
    fn kitty_graphics_chunked_raw_crops_placements_and_delete() {
        let rgba = [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255];
        let png = encode_png_rgba(2, 2, &rgba).unwrap();
        let b64 = base64_encode(&png);
        let mut split = (b64.len() / 8) * 4;
        if split == 0 || split >= b64.len() {
            split = b64.len() / 2;
        }
        let mut t = Terminal::new(20, 8, 4096);
        let mut p = Parser::new();
        let seq = format!(
            "\x1b_Ga=t,f=100,i=7,m=1;{}\x1b\\\x1b_Gm=0;{}\x1b\\",
            &b64[..split],
            &b64[split..]
        );
        t.feed(&mut p, seq.as_bytes());
        assert_eq!(t.images.len(), 0);
        assert_eq!(t.image_data.len(), 1);
        assert_eq!(t.image_ids.get(&7), Some(&1));

        // Place existing image with crop, custom size, placement id and z.
        t.feed(&mut p, b"\x1b_Ga=p,i=7,p=9,c=4,r=2,x=1,y=0,w=1,h=1,z=-3;\x1b\\");
        assert_eq!(t.images.len(), 1);
        let img = &t.images[0];
        assert_eq!((img.id, img.placement_id, img.data_id), (7, 9, 1));
        assert_eq!((img.cell_w, img.cell_h, img.z), (4, 2, -3));
        assert_eq!((img.src_x, img.src_y, img.src_w, img.src_h), (1, 0, 1, 1));

        // Second placement without p gets default cells from the image.
        t.feed(&mut p, b"\x1b_Ga=p,i=7,p=10;\x1b\\");
        assert_eq!(t.images.len(), 2);
        assert_eq!(t.images[1].cell_w, 1);

        // Delete one placement by placement id.
        t.feed(&mut p, b"\x1b_Ga=d,d=p,i=7,p=10;\x1b\\");
        assert_eq!(t.images.len(), 1);

        // Raw RGB upload (transmit only) converts to PNG.
        let raw = [255u8, 0, 0, 0, 0, 255];
        let seq = format!("\x1b_Ga=t,f=24,i=8,s=2,v=1;{}\x1b\\", base64_encode(&raw));
        t.feed(&mut p, seq.as_bytes());
        assert_eq!(t.image_data.len(), 2);
        assert_eq!(decoded_png_dims(&t.image_data[1]), Some((2, 1)));
        assert_eq!(t.image_ids.get(&8), Some(&2));

        // Uppercase delete specifier removes image data too.
        t.feed(&mut p, b"\x1b_Ga=d,d=I,i=8;\x1b\\");
        assert!(!t.image_ids.contains_key(&8));
        assert!(t.image_data[1].is_empty());

        // d=a removes placements while keeping transmitted data.
        t.feed(&mut p, b"\x1b_Ga=d,d=a;\x1b\\");
        assert!(t.images.is_empty());
        assert_eq!(t.image_data.len(), 2);
        assert!(!t.image_data[0].is_empty());
    }

    #[test]
    fn kitty_graphics_cursor_delete_and_rgba() {
        let mut t = Terminal::new(20, 8, 4096);
        let mut p = Parser::new();
        let seq = format!(
            "\x1b_Ga=T,f=32,i=12,s=1,v=1,c=2,r=1;{}\x1b\\",
            base64_encode(&[10, 20, 30, 128])
        );
        t.feed(&mut p, seq.as_bytes());
        assert_eq!(t.images.len(), 1);
        assert_eq!(decoded_png_dims(&t.image_data[0]), Some((1, 1)));
        t.feed(&mut p, b"\x1b_Ga=d,d=c;\x1b\\");
        assert!(t.images.is_empty());
        assert_eq!(t.image_ids.get(&12), Some(&1));
    }

    #[test]
    fn kitty_animation_frames_control_and_query() {
        let mut t = Terminal::new(20, 8, 4096);
        let mut p = Parser::new();
        let red = [255u8, 0, 0, 255].repeat(4);
        t.feed(&mut p, format!("\x1b_Ga=t,f=32,i=20,s=2,v=2;{}\x1b\\", base64_encode(&red)).as_bytes());
        assert_eq!(t.image_ids.get(&20), Some(&1));
        t.replies.clear();
        t.feed(&mut p, b"\x1b_Ga=q,i=20,e=f,r=1,X=1;\x1b\\");
        let reply = String::from_utf8_lossy(&t.replies).into_owned();
        assert!(reply.contains("e=f") && reply.contains("r=1") && reply.contains(";OK"), "{:?}", reply);
        t.replies.clear();
        t.feed(&mut p, b"\x1b_Ga=q,i=20,e=T,U=1;\x1b\\");
        let reply = String::from_utf8_lossy(&t.replies).into_owned();
        assert!(reply.contains("e=T") && reply.contains("U=1"), "{:?}", reply);

        // Frame 2: 1x1 green rectangle at (1,0) composed over transparent root.
        let green = [0u8, 255, 0, 255];
        t.feed(&mut p, format!("\x1b_Ga=f,i=20,f=32,s=1,v=1,x=1,y=0,z=100;{}\x1b\\", base64_encode(&green)).as_bytes());
        let anim = t.image_anims.get(&1).expect("animation");
        assert_eq!(anim.frames.len(), 2);
        assert_eq!(anim.gaps[1], 100);
        let (fw, fh, rgba) = decode_png_rgba_full(&anim.frames[1]).unwrap();
        assert_eq!((fw, fh), (2, 2));
        assert_eq!((rgba[4], rgba[5], rgba[6]), (0, 255, 0));
        assert_eq!(rgba[7], 255);

        // Frame 3 composed over previous frame c=2 keeps green at (1,0), sets blue at (0,0).
        let blue = [0u8, 0, 255, 255];
        t.feed(&mut p, format!("\x1b_Ga=f,i=20,f=32,s=1,v=1,x=0,y=0,c=2,z=100;{}\x1b\\", base64_encode(&blue)).as_bytes());
        let anim = t.image_anims.get(&1).unwrap();
        assert_eq!(anim.frames.len(), 3);
        let (_, _, rgba) = decode_png_rgba_full(&anim.frames[2]).unwrap();
        assert_eq!((rgba[0], rgba[1], rgba[2]), (0, 0, 255));
        assert_eq!((rgba[4], rgba[5], rgba[6]), (0, 255, 0));

        // Client-driven current frame + terminal-driven loop with gaps.
        t.feed(&mut p, b"\x1b_Ga=a,i=20,c=2;\x1b\\");
        assert_eq!(t.image_anims[&1].current, 1);
        t.feed(&mut p, b"\x1b_Ga=a,i=20,r=2,z=100;\x1b\\");
        t.feed(&mut p, b"\x1b_Ga=a,i=20,s=3;\x1b\\");
        assert!(t.image_anims[&1].playing);
        assert!(!t.tick_animations(50));
        assert_eq!(t.image_anims[&1].current, 1);
        assert!(t.tick_animations(150));
        assert_eq!(t.image_anims[&1].current, 2);
        assert!(t.next_animation_deadline().is_some());
        assert!(t.tick_animations(260));
        assert_eq!(t.image_anims[&1].current, 0);
        t.feed(&mut p, b"\x1b_Ga=a,i=20,s=1;\x1b\\");
        assert!(!t.image_anims[&1].playing);
        let (_, _, root_zero) = decode_png_rgba_full(t.image_frame_bytes(1).unwrap()).unwrap();
        assert_eq!((root_zero[0], root_zero[1], root_zero[2]), (255, 0, 0));

        // Deleting data drops animation state too.
        t.feed(&mut p, b"\x1b_Ga=d,d=I,i=20;\x1b\\");
        assert!(!t.image_anims.contains_key(&1));
    }

    #[test]
    fn kitty_indexed_tempfile_numbers_relative_and_msb_placeholders() {
        let mut t = Terminal::new(20, 8, 4096);
        let mut p = Parser::new();
        // Indexed formats f=8 and f=16 use the terminal palette.
        t.feed(&mut p, format!("\x1b_Ga=t,f=8,i=1,s=2,v=1;{}\x1b\\", base64_encode(&[1u8, 15])).as_bytes());
        t.feed(&mut p, format!("\x1b_Ga=t,f=16,i=2,s=1,v=1;{}\x1b\\", base64_encode(&[1u8, 128])).as_bytes());
        let (_, _, px8) = decode_png_rgba_full(&t.image_data[0]).unwrap();
        let pal1 = default_palette_rgb(1);
        assert_eq!((px8[0], px8[1], px8[2], px8[3]), (((pal1 >> 16) & 0xff) as u8, ((pal1 >> 8) & 0xff) as u8, (pal1 & 0xff) as u8, 255));
        let (_, _, px16) = decode_png_rgba_full(&t.image_data[1]).unwrap();
        assert_eq!(px16[3], 128);

        // Temporary-file medium t=t: only known temp dirs + marker path, then unlinked.
        let rgba = [255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255];
        let png = encode_png_rgba(2, 2, &rgba).unwrap();
        let path = std::env::temp_dir().join(format!("vesper-tty-graphics-protocol-{}.png", std::process::id()));
        std::fs::write(&path, &png).unwrap();
        let path_bytes = path.to_string_lossy().as_bytes().to_vec();
        t.feed(&mut p, format!("\x1b_Gf=100,i=3,t=t;{}\x1b\\", base64_encode(&path_bytes)).as_bytes());
        assert_eq!(t.image_ids.get(&3), Some(&3));
        assert!(!path.exists(), "temporary file should be deleted");
        let bad = std::env::temp_dir().join(format!("vesper-not-allowed-{}.png", std::process::id()));
        std::fs::write(&bad, &png).unwrap();
        let bad_bytes = bad.to_string_lossy().as_bytes().to_vec();
        t.feed(&mut p, format!("\x1b_Gf=100,i=4,t=t;{}\x1b\\", base64_encode(&bad_bytes)).as_bytes());
        assert!(!t.image_ids.contains_key(&4));
        assert!(bad.exists(), "non-marker temp file must not be deleted");
        let _ = std::fs::remove_file(&bad);

        // Image numbers: creation returns i=<new id>,I=<num>, later commands target newest.
        t.replies.clear();
        let px = [10u8, 20, 30, 255];
        t.feed(&mut p, format!("\x1b_Ga=t,f=32,I=99,s=1,v=1;{}\x1b\\", base64_encode(&px)).as_bytes());
        let reply = String::from_utf8_lossy(&t.replies).into_owned();
        assert!(reply.contains("I=99") && reply.contains(";OK"), "{:?}", reply);
        let num_id = t.image_numbers[&99];
        assert!(reply.contains(&format!("i={}", num_id)), "{:?}", reply);
        t.feed(&mut p, b"\x1b_Ga=p,I=99,c=2,r=1;\x1b\\");
        assert_eq!(t.images.last().map(|i| i.id), Some(num_id));
        t.feed(&mut p, format!("\x1b_Ga=t,f=32,I=99,s=1,v=1;{}\x1b\\", base64_encode(&px)).as_bytes());
        let num_id2 = t.image_numbers[&99];
        assert_ne!(num_id, num_id2);
        t.feed(&mut p, b"\x1b_Ga=d,d=p,I=99;\x1b\\");
        assert!(!t.images.iter().any(|i| i.id == num_id2));

        // Relative placements: P/Q parent lookup + H/V cell offsets, cascade delete.
        t.feed(&mut p, format!("\x1b_Ga=T,f=32,i=50,p=1,s=1,v=1,c=1,r=1;{}\x1b\\", base64_encode(&px)).as_bytes());
        t.feed(&mut p, format!("\x1b_Ga=t,f=32,i=60,s=1,v=1;{}\x1b\\", base64_encode(&px)).as_bytes());
        t.feed(&mut p, b"\x1b_Ga=p,i=60,p=2,P=50,Q=1,H=3,V=2,c=1,r=1;\x1b\\");
        let rel = t.images.iter().find(|i| i.id == 60 && i.placement_id == 2).unwrap();
        let parent = t.images.iter().find(|i| i.id == 50 && i.placement_id == 1).unwrap();
        let resolved = t.resolved_images(0, t.rows());
        let rimg = resolved.iter().find(|i| i.id == 60 && i.placement_id == 2).unwrap();
        assert_eq!(rimg.line, parent.line + 2);
        assert_eq!(rimg.col, parent.col + 3);
        assert_eq!(rel.rel_h, 3);
        t.feed(&mut p, b"\x1b_Ga=d,d=p,i=50,p=1;\x1b\\");
        assert!(!t.images.iter().any(|i| i.id == 60 && i.placement_id == 2));

        // Placeholder MSB third diacritic plus virtual placement dimensions.
        let big_id = 42u32 + (2 << 24);
        t.feed(&mut p, format!("\x1b_Ga=t,f=32,i={},s=1,v=1;{}\x1b\\", big_id, base64_encode(&px)).as_bytes());
        t.feed(&mut p, format!("\x1b_Ga=p,U=1,i={};\x1b\\", big_id).as_bytes());
        let d0 = char::from_u32(KITTY_ROWCOL_DIACRITICS[0]).unwrap();
        let d1 = char::from_u32(KITTY_ROWCOL_DIACRITICS[1]).unwrap();
        let d2 = char::from_u32(KITTY_ROWCOL_DIACRITICS[2]).unwrap();
        t.feed(&mut p, b"\x1b[2J\x1b[H\x1b[38;2;0;0;42m");
        let seq = format!("\u{10EEEE}{d0}{d0}{d2}\u{10EEEE}{d0}{d1}{d2}");
        t.feed(&mut p, seq.as_bytes());
        let ph = t.placeholder_images(0, t.rows());
        assert!(ph.iter().any(|i| i.id == big_id && i.cell_w == 2 && i.cell_h == 1), "{:?}", ph);
    }

    #[test]
    fn kitty_file_shm_and_unicode_placeholders() {
        let rgba = [255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255];
        let png = encode_png_rgba(2, 2, &rgba).unwrap();
        let mut t = Terminal::new(12, 4, 4096);
        let mut p = Parser::new();

        // File transmission (regular PNG under temp dir).
        let path = std::env::temp_dir().join(format!("vesper-kitty-test-{}.png", std::process::id()));
        std::fs::write(&path, &png).unwrap();
        let path_bytes = path.to_string_lossy().as_bytes().to_vec();
        t.feed(&mut p, format!("\x1b_Gf=100,i=30,t=f;{}\x1b\\", base64_encode(&path_bytes)).as_bytes());
        assert_eq!(t.image_ids.get(&30), Some(&1));
        assert_eq!(decoded_png_dims(&t.image_data[0]), Some((2, 2)));

        // Sensitive device/sys paths are refused.
        t.feed(&mut p, format!("\x1b_Gf=100,i=31,t=f;{}\x1b\\", base64_encode(b"/proc/self/cmdline")).as_bytes());
        assert!(!t.image_ids.contains_key(&31));

        // Shared-memory transmission.
        let shm_name = format!("/vesper-kitty-test-{}", std::process::id());
        let cname = std::ffi::CString::new(shm_name.as_str()).unwrap();
        unsafe {
            let fd = libc::shm_open(cname.as_ptr(), libc::O_CREAT | libc::O_RDWR, 0o600);
            assert!(fd >= 0);
            let mut off = 0usize;
            while off < png.len() {
                let n = libc::write(fd, png[off..].as_ptr() as *const libc::c_void, png.len() - off);
                assert!(n > 0);
                off += n as usize;
            }
            libc::close(fd);
        }
        t.feed(&mut p, format!("\x1b_Gf=100,i=32,t=s;{}\x1b\\", base64_encode(shm_name.as_bytes())).as_bytes());
        assert_eq!(t.image_ids.get(&32), Some(&2));
        unsafe {
            let fd = libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0);
            assert!(fd < 0, "terminal should unlink shm object");
        }
        let _ = std::fs::remove_file(&path);

        // Unicode placeholder grid with virtual placement, diacritics and underline placement id.
        t.feed(&mut p, b"\x1b_Ga=p,U=1,i=30,p=9,c=2,r=2;\x1b\\");
        let d0 = char::from_u32(KITTY_ROWCOL_DIACRITICS[0]).unwrap();
        let d1 = char::from_u32(KITTY_ROWCOL_DIACRITICS[1]).unwrap();
        let seq = format!(
            "\x1b[H\x1b[38;2;0;0;30m\x1b[58;2;0;0;9m\
             \u{10EEEE}{d0}{d0}\u{10EEEE}{d0}{d1}\r\n\
             \u{10EEEE}{d1}{d0}\u{10EEEE}{d1}{d1}"
        );
        t.feed(&mut p, seq.as_bytes());
        let cells = t.line_cells(0).unwrap();
        assert_eq!(cells[0].ch(), '\u{10EEEE}');
        let ph = t.placeholder_images(0, t.rows());
        assert_eq!(ph.len(), 1);
        assert_eq!((ph[0].id, ph[0].placement_id, ph[0].data_id), (30, 9, 1));
        assert_eq!((ph[0].line, ph[0].col, ph[0].cell_w, ph[0].cell_h), (0, 0, 2, 2));
    }

    #[test]
    fn kitty_transient_hints_and_24bit_sixel_palette() {
        let mut t = Terminal::new(20, 8, 4096);
        let mut p = Parser::new();
        let px = [1u8, 2, 3, 255];
        t.feed(&mut p, format!("\x1b_Ga=t,f=32,i=40,s=1,v=1,N=1;{}\x1b\\", base64_encode(&px)).as_bytes());
        assert!(t.image_is_transient(1));
        t.feed(&mut p, format!("\x1b_Ga=f,i=40,f=32,s=1,v=1,N=1;{}\x1b\\", base64_encode(&px)).as_bytes());
        t.feed(&mut p, b"\x1b_Ga=a,i=40,c=2;\x1b\\");
        assert!(t.image_is_transient(1));

        // Non-transient root, frame composed over non-transient frame stays non-transient,
        // then editing that frame with N=1 propagates the hint.
        t.feed(&mut p, format!("\x1b_Ga=t,f=32,i=41,s=1,v=1;{}\x1b\\", base64_encode(&px)).as_bytes());
        assert!(!t.image_is_transient(2));
        t.feed(&mut p, format!("\x1b_Ga=f,i=41,f=32,s=1,v=1,x=0,y=0,c=1;{}\x1b\\", base64_encode(&px)).as_bytes());
        t.feed(&mut p, b"\x1b_Ga=a,i=41,c=2;\x1b\\");
        assert!(!t.image_is_transient(2));
        t.feed(&mut p, format!("\x1b_Ga=f,i=41,f=32,s=1,v=1,x=0,y=0,r=2,N=1;{}\x1b\\", base64_encode(&px)).as_bytes());
        assert!(t.image_is_transient(2));

        // 24-bit sixel palette values (>100 are treated as raw 0..255).
        let mut s = Terminal::new(20, 8, 4096);
        let mut sp = Parser::new();
        s.feed(&mut sp, b"\x1bPq#0;2;255;128;0#0~\x1b\\");
        let png = &s.image_data[0];
        let (_, _, rgba) = decode_png_rgba_full(png).unwrap();
        assert_eq!((rgba[0], rgba[1], rgba[2], rgba[3]), (255, 128, 0, 255));
    }

    #[test]
    fn sixel_decodes_to_image_png() {
        let mut t = Terminal::new(20, 10, 4096);
        let mut p = Parser::new();
        t.feed(&mut p, b"\x1bPq#0;2;100;0;0#0~~~-\x1b\\");
        assert_eq!(t.images.len(), 1);
        let data = &t.image_data[0];
        assert_eq!(&data[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn utf8_continuation_byte_0x90_passes_through() {
        let mut t = Terminal::new(20, 3, 4096);
        let mut p = Parser::new();
        // U+0410 CYRILLIC CAPITAL LETTER A is D0 90; 0x90 must not start APC capture.
        t.feed(&mut p, "АB".as_bytes());
        let row: String = (0..2).map(|x| t.screen().cell(x, 0).ch()).collect();
        assert_eq!(row, "АB");
    }

    #[test]
    fn apc_terminator_does_not_swallow_following_output() {
        let mut t = Terminal::new(20, 3, 4096);
        let mut p = Parser::new();
        t.feed(&mut p, b"A\x1b_G;hello\x1b\\B\r\nC");
        let row0: String = (0..3).map(|x| t.screen().cell(x, 0).ch()).collect();
        assert_eq!(&row0[..1], "A");
        assert!(row0.contains('B'), "row0={:?}", row0);
        let row1: String = (0..3).map(|x| t.screen().cell(x, 1).ch()).collect();
        assert!(row1.starts_with('C'), "row1={:?}", row1);
    }

    #[test]
    fn private_csi_u_does_not_restore_cursor() {
        let mut t = Terminal::new(20, 5, 4096);
        let mut p = Parser::new();
        t.feed(&mut p, b"prompt$ hx\r\n\x1b[?1049h\x1b[HALT\x1b[?1049l\x1b[?u");
        assert_eq!(t.cursor(), (0, 1));
        t.feed(&mut p, b"\x1b[?u\x1b[?1u");
        assert_eq!(t.cursor(), (0, 1));
    }

    #[test]
    fn duplicate_alt_leave_keeps_cursor() {
        let mut t = Terminal::new(10, 4, 4096);
        let mut p = Parser::new();
        t.feed(&mut p, b"one\r\ntwo\r\n\x1b[?1049h\x1b[HALT\x1b[?1049l");
        let saved = t.cursor();
        assert_eq!(saved, (0, 2));
        t.feed(&mut p, b"three\r\n");
        let moved = t.cursor();
        assert_ne!(moved, saved);
        // Helix (crossterm) emits a second 1049l on exit; it must be a no-op.
        t.feed(&mut p, b"\x1b[?1049l");
        assert_eq!(t.cursor(), moved);
    }

    #[test]
    fn custom_tab_stops_export_and_use() {
        let (mut t, mut p) = term(24, 3);
        run(&mut t, &mut p, "\t");
        assert_eq!(t.cursor().0, 8);
        run(&mut t, &mut p, "\t");
        assert_eq!(t.cursor().0, 16);
        run(&mut t, &mut p, "\x1b[Z");
        assert_eq!(t.cursor().0, 8);
        run(&mut t, &mut p, "\x1b[2Z");
        assert_eq!(t.cursor().0, 0);

        // Clear all stops and install a custom one at column 5.
        run(&mut t, &mut p, "\x1b[3g\x1b[1;5H\x1bH\x1b[1;1H\t");
        assert_eq!(t.cursor().0, 4);
        run(&mut t, &mut p, "\x1b[1;5H\x1b[g\x1b[1;1H\t");
        assert_eq!(t.cursor().0, 23);
    }

    #[test]
    fn rectangular_erase_fill_copy() {
        let (mut t, mut p) = term(6, 4);
        run(&mut t, &mut p, "abcdef\r\nghijkl\r\nmnopqr\r\nstuvwx");
        run(&mut t, &mut p, "\x1b[2;2;3;4$z");
        let row = |t: &Terminal, y: usize| -> String {
            (0..6).map(|x| t.screen().cell(x, y).ch()).collect()
        };
        assert_eq!(row(&t, 0), "abcdef");
        assert_eq!(row(&t, 1), "g   kl");
        assert_eq!(row(&t, 2), "m   qr");
        assert_eq!(row(&t, 3), "stuvwx");

        run(&mut t, &mut p, "\x1b[35;1;5;1;6$x");
        assert_eq!(row(&t, 0), "abcd##");

        run(&mut t, &mut p, "\x1b[1;1;1;2;1;1;4;5;0$v");
        assert_eq!(row(&t, 3), "stuvab");

        // Erasing one half of a wide glyph removes the orphaned partner.
        let (mut t, mut p) = term(6, 2);
        run(&mut t, &mut p, "a界bc");
        run(&mut t, &mut p, "\x1b[1;2;1;2$z");
        let cells: Vec<char> = (0..6).map(|x| t.screen().cell(x, 0).ch()).collect();
        assert_eq!(cells[0], 'a');
        assert_eq!(cells[1], ' ');
        assert_eq!(cells[2], ' ');
        assert_eq!(cells[3], 'b');
    }

    #[test]
    fn overline_and_decrqss_report() {
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "\x1b[53;58;2;1;2;3mA\x1b[55mB");
        let a = t.screen().cell(0, 0);
        let b = t.screen().cell(1, 0);
        assert_ne!(a.ul_color & UL_OVERLINE, 0);
        assert_eq!(a.ul_color & 0x00ff_ffff, 0x010203);
        assert_eq!(b.ul_color & UL_OVERLINE, 0);
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[53m\x1bP$qm\x1b\\");
        let r = String::from_utf8_lossy(&t.replies);
        assert!(r.contains("1$r") && r.contains(";53m"), "{:?}", r);
        run(&mut t, &mut p, "\x1b[55m");
        t.replies.clear();
        run(&mut t, &mut p, "\x1bP$qm\x1b\\");
        let r = String::from_utf8_lossy(&t.replies);
        assert!(!r.contains(";53m"), "{:?}", r);
    }

    #[test]
    fn modes_decbkm_lnm_decnkm_and_decrqm() {
        let (mut t, mut p) = term(10, 3);
        run(&mut t, &mut p, "\x1b[?67h\x1b[20h\x1b[?66h");
        assert!(t.backspace_bs && t.newline_mode && t.app_keypad);
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[?67$p\x1b[?66$p\x1b[20$p");
        let r = String::from_utf8_lossy(&t.replies);
        assert!(r.contains("\x1b[?67;1$y"), "{:?}", r);
        assert!(r.contains("\x1b[?66;1$y"), "{:?}", r);
        assert!(r.contains("\x1b[20;1$y"), "{:?}", r);
        run(&mut t, &mut p, "\x1b[?67l\x1b[20l\x1b[?66l");
        assert!(!t.backspace_bs && !t.newline_mode && !t.app_keypad);
        run(&mut t, &mut p, "\x1b[?67h\x1b[!p");
        assert!(!t.backspace_bs);
    }

    #[test]
    fn osc22_pointer_shapes() {
        let (mut t, mut p) = term(10, 3);
        assert_eq!(t.pointer_shape, PointerShape::Default);
        run(&mut t, &mut p, "\x1b]22;pointer\x1b\\");
        assert_eq!(t.pointer_shape, PointerShape::Pointer);
        run(&mut t, &mut p, "\x1b]22;xterm\x1b\\");
        assert_eq!(t.pointer_shape, PointerShape::Text);
        run(&mut t, &mut p, "\x1b]22;bogus\x1b\\");
        assert_eq!(t.pointer_shape, PointerShape::Text);
        run(&mut t, &mut p, "\x1b]22;crosshair\x1b\\");
        assert_eq!(t.pointer_shape, PointerShape::Crosshair);
        run(&mut t, &mut p, "\x1bc");
        assert_eq!(t.pointer_shape, PointerShape::Default);
    }

    #[test]
    fn title_stack_push_pop() {
        let (mut t, mut p) = term(20, 3);
        run(&mut t, &mut p, "\x1b]2;one\x07\x1b[22t\x1b]2;two\x07\x1b[22t\x1b]2;three\x07");
        assert_eq!(t.title, "three");
        run(&mut t, &mut p, "\x1b[23t");
        assert_eq!(t.title, "two");
        run(&mut t, &mut p, "\x1b[23t");
        assert_eq!(t.title, "one");
        run(&mut t, &mut p, "\x1b[23t");
        assert_eq!(t.title, "one");
        for i in 0..12 {
            let seq = format!("\x1b]2;t{}\x07\x1b[22t", i);
            run(&mut t, &mut p, &seq);
        }
        assert!(t.title_stack.len() <= 10);
    }

    #[test]
    fn decrqcra_rect_checksum() {
        let (mut t, mut p) = term(6, 3);
        run(&mut t, &mut p, "ABC\r\nDEF");
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[1;1;1;1;2;3*y");
        let r = String::from_utf8_lossy(&t.replies);
        assert_eq!(r, "\x1bP1!~0195\x1b\\");
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[2;1;1;1;1;1*y");
        let r = String::from_utf8_lossy(&t.replies);
        assert_eq!(r, "\x1bP2!~0041\x1b\\");
    }

    #[test]
    fn decsca_protection_selective_erase_and_decrqss() {
        let (mut t, mut p) = term(10, 3);
        run(&mut t, &mut p, "\x1b[1\"qAB\x1b[0m\x1b[0\"qCD");
        assert_ne!(t.screen().cell(0, 0).ul_color & UL_PROTECTED, 0);
        assert_ne!(t.screen().cell(1, 0).ul_color & UL_PROTECTED, 0);
        assert_eq!(t.screen().cell(2, 0).ul_color & UL_PROTECTED, 0);
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[1\"q\x1bP$q\"q\x1b\\");
        let r = String::from_utf8_lossy(&t.replies);
        assert!(r.contains("1$r1\"q"), "{:?}", r);

        run(&mut t, &mut p, "\x1b[0\"q\x1b[2D\x1b[K");
        let row0: String = (0..10).map(|x| t.screen().cell(x, 0).ch()).collect();
        assert_eq!(&row0[..4], "AB  ");
        run(&mut t, &mut p, "\r\nhello\x1b[2J");
        let row0: String = (0..10).map(|x| t.screen().cell(x, 0).ch()).collect();
        let row1: String = (0..10).map(|x| t.screen().cell(x, 1).ch()).collect();
        assert_eq!(&row0[..2], "AB");
        assert!(row1.chars().all(|c| c == ' '), "{:?}", row1);
    }

    #[test]
    fn xtsave_xtrestore_private_modes() {
        let (mut t, mut p) = term(10, 3);
        run(&mut t, &mut p, "\x1b[?7h\x1b[?67h\x1b[?2004h\x1b[?7;67;2004s");
        run(&mut t, &mut p, "\x1b[?7l\x1b[?67l\x1b[?2004l");
        assert!(!t.screen().autowrap && !t.backspace_bs && !t.bracketed_paste);
        run(&mut t, &mut p, "\x1b[?7;67;2004r");
        assert!(t.screen().autowrap && t.backspace_bs && t.bracketed_paste);
        run(&mut t, &mut p, "\x1b[?7l\x1b[?7s\x1b[?7h\x1b[?7r");
        assert!(!t.screen().autowrap);
    }

    #[test]
    fn charsets_designation_shift_and_dec_graphics() {
        let (mut t, mut p) = term(20, 2);
        run(&mut t, &mut p, "\x1b(0lqk");
        run(&mut t, &mut p, "\x0eAB");
        run(&mut t, &mut p, "\x0fq");
        run(&mut t, &mut p, "\x1b)Ax");
        run(&mut t, &mut p, "\x0e#\x0f");
        run(&mut t, &mut p, "\x1b*0\x1bNqZ");
        let row: String = (0..10).map(|x| t.screen().cell(x, 0).ch()).collect();
        assert_eq!(row, "┌─┐AB─│£─Z");
        run(&mut t, &mut p, "\x1b(A\x1b7\x1b(B#\x1b8#");
        assert_eq!(t.screen().cell(10, 0).ch(), '£');
        run(&mut t, &mut p, "\x1bc#");
        assert_eq!(t.screen().cell(0, 0).ch(), '#');
    }

    #[test]
    fn decsera_preserves_protected_cells() {
        let (mut t, mut p) = term(6, 2);
        run(&mut t, &mut p, "\x1b[1\"qAB\x1b[0\"qCD\r\nEFGH");
        run(&mut t, &mut p, "\x1b[1;1;2;6${");
        let row0: String = (0..6).map(|x| t.screen().cell(x, 0).ch()).collect();
        let row1: String = (0..6).map(|x| t.screen().cell(x, 1).ch()).collect();
        assert_eq!(&row0[..2], "AB");
        assert!(row0[2..].chars().all(|c| c == ' '), "{:?}", row0);
        assert!(row1.chars().all(|c| c == ' '), "{:?}", row1);
    }

    #[test]
    fn osc633_shell_integration_aliases() {
        let (mut t, mut p) = term(30, 4);
        run(&mut t, &mut p, "\x1b]633;A\x07$ \x1b]633;B\x07echo hi\r\n\x1b]633;C\x07ok\r\n\x1b]633;D;0\x07");
        let kinds: Vec<char> = t.prompt_marks.iter().map(|m| m.kind).collect();
        assert_eq!(kinds, vec!['A', 'B', 'C', 'D']);
        let entries = t.prompt_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].cmdline.as_deref(), Some("echo hi"));
        assert_eq!(entries[0].exit_code, Some(0));
    }

    #[test]
    fn xtqmodkeys_query() {
        let (mut t, mut p) = term(10, 2);
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[?4m");
        assert_eq!(String::from_utf8_lossy(&t.replies), "\x1b[>4;0m");
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[>4;2m\x1b[?4m");
        assert_eq!(String::from_utf8_lossy(&t.replies), "\x1b[>4;2m");
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[>4;0m\x1b[?4m");
        assert_eq!(String::from_utf8_lossy(&t.replies), "\x1b[>4;0m");
    }

    #[test]
    fn iterm2_user_vars_and_badge_format() {
        let (mut t, mut p) = term(12, 2);
        run(&mut t, &mut p, "\x1b]1337;SetUserVar=foo=aGVsbG8=\x07");
        assert_eq!(t.user_vars, vec![("foo".to_string(), "hello".to_string())]);
        assert_eq!(t.user_vars_text(), "foo=hello\n");
        run(&mut t, &mut p, "\x1b]2;work\x07\x1b]7;file:///tmp\x07");
        run(&mut t, &mut p, "\x1b]1337;SetBadgeFormat=W1wodXNlci5mb28pQFwoc2Vzc2lvbi5uYW1lKV0=\x07");
        assert_eq!(t.badge_text().as_deref(), Some("[hello@work]"));
        run(&mut t, &mut p, "\x1b]1337;SetUserVar=foo=d29ybGQ=\x07");
        assert_eq!(t.badge_text().as_deref(), Some("[world@work]"));
        run(&mut t, &mut p, "\x1b]1337;SetBadgeFormat=\x07");
        assert_eq!(t.badge_text(), None);
    }

    #[test]
    fn left_right_margins_declrmm_decslrm() {
        let (mut t, mut p) = term(10, 3);
        run(&mut t, &mut p, "ABCDEFGHIJ\x1b[1;1H\x1b[?69h\x1b[2;8s");
        assert_eq!(t.cursor(), (1, 0));
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[?69$p");
        assert_eq!(String::from_utf8_lossy(&t.replies), "\x1b[?69;1$y");
        run(&mut t, &mut p, "\r");
        assert_eq!(t.cursor(), (1, 0));
        run(&mut t, &mut p, "\t");
        assert_eq!(t.cursor(), (7, 0));
        run(&mut t, &mut p, "\x1b[99C");
        assert_eq!(t.cursor(), (7, 0));
        run(&mut t, &mut p, "\x1b[99D");
        assert_eq!(t.cursor(), (1, 0));
        run(&mut t, &mut p, "\x1b[3G");
        assert_eq!(t.cursor(), (2, 0));
        run(&mut t, &mut p, "\x1b[1;2H\x1b[K");
        assert_eq!(t.screen().cell(0, 0).ch(), 'A');
        for x in 1..=7 {
            assert_eq!(t.screen().cell(x, 0).ch(), ' ', "x={}", x);
        }
        assert_eq!(t.screen().cell(8, 0).ch(), 'I');
        assert_eq!(t.screen().cell(9, 0).ch(), 'J');
        run(&mut t, &mut p, "\x1b[!p\x1b[1;1Habc\r");
        assert_eq!(t.cursor(), (0, 0));
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[?69$p");
        assert_eq!(String::from_utf8_lossy(&t.replies), "\x1b[?69;2$y");
    }

    #[test]
    fn reverse_video_reverse_wrap_and_alt_scroll_modes() {
        let (mut t, mut p) = term(4, 2);
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[?1007$p");
        assert_eq!(String::from_utf8_lossy(&t.replies), "\x1b[?1007;1$y");
        run(&mut t, &mut p, "\x1b[?1007l");
        assert!(!t.alternate_scroll);
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[?1007$p\x1b[?5h\x1b[?45h");
        assert!(t.reverse_video && t.reverse_wrap);
        assert_eq!(String::from_utf8_lossy(&t.replies), "\x1b[?1007;2$y");
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[?5$p\x1b[?45$p");
        assert_eq!(String::from_utf8_lossy(&t.replies), "\x1b[?5;1$y\x1b[?45;1$y");
        run(&mut t, &mut p, "ab\r\ncd\x1b[2;1H\x08");
        assert_eq!(t.cursor(), (3, 0));
        run(&mut t, &mut p, "\x1b[?45l\x1b[2;1H\x08");
        assert_eq!(t.cursor(), (0, 1));
        run(&mut t, &mut p, "\x1b[!p");
        assert!(!t.reverse_video && !t.reverse_wrap && t.alternate_scroll);
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[?1007$p\x1b[?5$p");
        assert!(String::from_utf8_lossy(&t.replies).contains("?1007;1$y"));
        assert!(String::from_utf8_lossy(&t.replies).contains("?5;2$y"));
    }

    #[test]
    fn xtwinops_extended_reports_and_window_title() {
        let (mut t, mut p) = term(20, 5);
        t.set_cell_pixels(9, 17);
        run(&mut t, &mut p, "\x1b]2;My Window\x07");
        t.replies.clear();
        run(&mut t, &mut p, "\x1b[15t\x1b[16t\x1b[19t\x1b[20t\x1b[21t");
        let r = String::from_utf8_lossy(&t.replies);
        assert!(r.contains("\x1b[5;85;180t"), "{:?}", r);
        assert!(r.contains("\x1b[6;17;9t"), "{:?}", r);
        assert!(r.contains("\x1b[9;5;20t"), "{:?}", r);
        assert!(r.contains("\x1b]LMy Window\x1b\\"), "{:?}", r);
        assert!(r.contains("\x1b]lMy Window\x1b\\"), "{:?}", r);
    }
}
