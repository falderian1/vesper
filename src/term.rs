//! Terminal state model: cell grid, VT parsing, scrollback. No I/O here.

use std::collections::{HashMap, VecDeque};
use unicode_width::UnicodeWidthChar;
use vte::{Params, Perform};

// Cell layout: 20 bytes (5 x u32). Low 21 bits of ch_attrs hold the codepoint, upper bits attrs.
pub const CH_MASK: u32 = 0x1F_FFFF;
pub const A_BOLD: u32 = 1 << 21;
pub const A_DIM: u32 = 1 << 22;
pub const A_ITALIC: u32 = 1 << 23;
pub const A_UNDERLINE: u32 = 1 << 24;
pub const A_BLINK: u32 = 1 << 25;
pub const A_REVERSE: u32 = 1 << 26;
pub const A_HIDDEN: u32 = 1 << 27;
pub const A_STRIKE: u32 = 1 << 28;
pub const A_WIDE: u32 = 1 << 29; // leading half of wide char
pub const A_WIDECONT: u32 = 1 << 30; // continuation cell
pub const A_WRAPPED: u32 = 1 << 31; // last cell of a soft-wrapped row
/// Sentinel stored in Cell.cluster marking reflow padding (non-content).
pub const PAD_CLUSTER: u32 = 1 << 31;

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

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Cell {
    pub ch_attrs: u32,
    pub fg: u32,
    pub bg: u32,
    pub link: u32,
    pub cluster: u32,
}

impl Cell {
    #[inline]
    pub fn blank(bg: u32) -> Self {
        Cell { ch_attrs: b' ' as u32, fg: C_DEFAULT, bg, link: 0, cluster: 0 }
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
        Cell { ch_attrs: b' ' as u32, fg: C_DEFAULT, bg, link: 0, cluster: PAD_CLUSTER }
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
    pub image_revision: u64,
    dcs_kind: u8,
    graphics_capture: Vec<u8>,
    apc_sixel: Vec<u8>,
    pending_esc: bool,
    last_printed: Option<Cell>,
}

#[derive(Clone, Debug)]
pub struct ImagePlacement {
    pub id: u32,
    pub data_id: u32,
    pub line: usize,
    pub col: usize,
    pub cell_w: usize,
    pub cell_h: usize,
    pub z: i32,
}

#[derive(Clone, Copy, Debug)]
pub struct PromptMark {
    pub line: usize,
    pub kind: char,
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
            mouse_mode: 0,
            mouse_sgr: false,
            title: String::new(),
            replies: Vec::new(),
            bell: false,
            clipboard_writes: Vec::new(),
            clipboard_queries: Vec::new(),
            notifications: Vec::new(),
            prompt_marks: Vec::new(),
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
            image_revision: 0,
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
        self.reflow_main(cols, rows);
        if let Some(alt) = self.alt.as_mut() {
            let bg = self.bg;
            resize_screen(alt, cols, rows, bg);
            alt.scroll_top = 0;
            alt.scroll_bottom = alt.rows - 1;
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
        let id = self.cluster_id_for(text);
        let s = self.screen_mut();
        if idx < s.cells.len() {
            s.cells[idx].cluster = id;
        }
        true
    }

    fn line_cells_mut_cell(&self, idx: usize) -> Option<Cell> {
        self.screen().cells.get(idx).copied()
    }

    // ---- screen helpers ----

    fn erase_rows(&mut self, y0: usize, y1: usize) {
        let bg = self.bg;
        if self.alt_active {
            let alt = self.alt.as_mut().unwrap();
            for y in y0..y1 {
                alt.clear_row(y, bg);
            }
        } else {
            for y in y0..y1 {
                self.main.clear_row(y, bg);
            }
        }
    }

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
        let is_joiner = matches!(mark, '\u{200D}' | '\u{FE0E}' | '\u{FE0F}');
        if !is_joiner {
            if let Some(ch) = compose_mark(cell.ch(), mark) {
                self.screen_mut().cells[idx].ch_attrs = (cell.ch_attrs & !CH_MASK) | (ch as u32);
                return;
            }
        }
        let mut text = cell.ch().to_string();
        text.push(mark);
        let id = self.cluster_id_for(text);
        self.screen_mut().cells[idx].cluster = id;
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

    fn puts(&mut self, c: char) {
        // ZWJ sequence continuation: append to the previous cell's cluster.
        if let Some(prev) = self.prev_cluster() {
            let join = prev.ends_with('\u{200D}')
                || prev.chars().last().map(is_virama).unwrap_or(false)
                || matches!(c, '\u{1F3FB}'..='\u{1F3FF}')
                || (is_regional_indicator(c) && prev.chars().count() == 1 && prev.chars().next().map(is_regional_indicator).unwrap_or(false));
            if join {
                if let Some(idx) = self.prev_cell_idx() {
                    self.append_cluster(idx, c);
                    return;
                }
            }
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
        let mut cell = Cell { ch_attrs: c as u32 | attrs, fg, bg, link, cluster: 0 };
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
            let cont = Cell { ch_attrs: A_WIDECONT | (b' ' as u32) | attrs, fg, bg, link, cluster: 0 };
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
    }

    fn carriage_return(&mut self) {
        let s = self.screen_mut();
        s.cx = 0;
        s.wrap_pending = false;
    }

    fn tab(&mut self) {
        let cols = self.cols();
        let s = self.screen_mut();
        let mut x = (s.cx / 8 + 1) * 8;
        if x >= cols {
            x = cols - 1;
        }
        s.cx = x;
        s.wrap_pending = false;
    }

    fn backspace(&mut self) {
        let s = self.screen_mut();
        s.wrap_pending = false;
        if s.cx > 0 {
            s.cx -= 1;
        }
    }

    fn save_cursor(&mut self) {
        let (fg, bg, attrs) = (self.fg, self.bg, self.attrs);
        let s = self.screen_mut();
        s.saved = Some(SavedCursor {
            cx: s.cx,
            cy: s.cy,
            fg,
            bg,
            attrs,
            origin: s.origin,
            wrap_pending: s.wrap_pending,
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
                4 => self.attrs |= A_UNDERLINE,
                5 | 6 => self.attrs |= A_BLINK,
                7 => self.attrs |= A_REVERSE,
                8 => self.attrs |= A_HIDDEN,
                9 => self.attrs |= A_STRIKE,
                21 | 22 => self.attrs &= !(A_BOLD | A_DIM),
                23 => self.attrs &= !A_ITALIC,
                24 => self.attrs &= !A_UNDERLINE,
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
                90..=97 => self.fg = color_indexed((code - 90 + 8) as u8),
                100..=107 => self.bg = color_indexed((code - 100 + 8) as u8),
                _ => {}
            }
            i += 1;
        }
    }

    // ---- CSI ----

    fn mode(&mut self, params: &Params, private: bool, enable: bool) {
        if !private {
            for p in params.iter() {
                if p[0] == 4 {
                    self.screen_mut().insert = enable;
                }
            }
            return;
        }
        for p in params.iter() {
            match p[0] {
                1 => self.app_cursor = enable,
                6 => {
                    let s = self.screen_mut();
                    s.origin = enable;
                    s.cx = 0;
                    s.cy = if enable { s.scroll_top } else { 0 };
                    s.wrap_pending = false;
                }
                7 => self.screen_mut().autowrap = enable,
                25 => self.cursor_visible = enable,
                47 | 1047 => {
                    if enable {
                        self.enter_alt(false, p[0] == 1047);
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
                12 => {
                    self.blink_enabled = enable;
                }
                1004 => self.focus_report = enable,
                2004 => self.bracketed_paste = enable,
                2026 => self.sync_output = enable,
                1005 => self.mouse_utf8 = enable,
                1015 => self.mouse_urxvt = enable,
                1016 => self.mouse_pixels = enable,
                9 | 1000 => set_flag(&mut self.mouse_mode, 1, enable),
                1002 => set_flag(&mut self.mouse_mode, 2, enable),
                1003 => set_flag(&mut self.mouse_mode, 4, enable),
                1006 => self.mouse_sgr = enable,
                _ => {}
            }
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
        if action == 'q' && intermediates == b" " {
            let style = n(0, 0) as u8;
            self.cursor_style = if style <= 6 { style } else { 0 };
            return;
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
                let s = self.screen_mut();
                s.cx = (s.cx + count(0)).min(cols - 1);
                s.wrap_pending = false;
            }
            'D' => {
                let s = self.screen_mut();
                s.cx = s.cx.saturating_sub(count(0));
                s.wrap_pending = false;
            }
            'E' => {
                let s = self.screen_mut();
                s.cy = (s.cy + count(0)).min(rows - 1);
                s.cx = 0;
                s.wrap_pending = false;
            }
            'F' => {
                let s = self.screen_mut();
                s.cy = s.cy.saturating_sub(count(0));
                s.cx = 0;
                s.wrap_pending = false;
            }
            'G' | '`' => {
                let s = self.screen_mut();
                s.cx = (n(0, 1) - 1).min(cols - 1);
                s.wrap_pending = false;
            }
            'd' => {
                let base = if self.screen().origin { self.screen().scroll_top } else { 0 };
                let s = self.screen_mut();
                s.cy = (base + n(0, 1) - 1).min(rows - 1);
                s.wrap_pending = false;
            }
            'H' | 'f' => {
                let base = if self.screen().origin { self.screen().scroll_top } else { 0 };
                let r = n(0, 1) - 1;
                let c = n(1, 1) - 1;
                let s = self.screen_mut();
                s.cy = (base + r).min(rows - 1);
                s.cx = c.min(cols - 1);
                s.wrap_pending = false;
            }
            'J' => {
                let mode = n(0, 0);
                let (cx, cy) = self.cursor();
                let bg = self.bg;
                match mode {
                    0 => {
                        // cursor to end
                        let s = self.screen_mut();
                        for x in cx..cols {
                            let i = s.idx(x, cy);
                            s.cells[i] = Cell::blank(bg);
                        }
                        s.normalize_row(cy, bg);
                        self.erase_rows(cy + 1, rows);
                    }
                    1 => {
                        self.erase_rows(0, cy);
                        let s = self.screen_mut();
                        for x in 0..=cx.min(cols - 1) {
                            let i = s.idx(x, cy);
                            s.cells[i] = Cell::blank(bg);
                        }
                        s.normalize_row(cy, bg);
                    }
                    2 => self.erase_rows(0, rows),
                    3 => self.clear_scrollback(),
                    _ => {}
                }
            }
            'K' => {
                let mode = n(0, 0);
                let (cx, cy) = self.cursor();
                let bg = self.bg;
                let s = self.screen_mut();
                let start = cy * cols;
                match mode {
                    0 => {
                        for x in cx..cols {
                            s.cells[start + x] = Cell::blank(bg);
                        }
                    }
                    1 => {
                        for x in 0..=cx {
                            s.cells[start + x] = Cell::blank(bg);
                        }
                    }
                    2 => s.clear_row(cy, bg),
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
                let cnt = count(0).min(cols);
                let (cx, cy) = self.cursor();
                let bg = self.bg;
                let s = self.screen_mut();
                let start = cy * cols;
                let tail = cols - cx;
                let cnt = cnt.min(tail);
                if cnt < tail {
                    s.cells.copy_within(start + cx + cnt..start + cols, start + cx);
                }
                for x in (cols - cnt)..cols {
                    s.cells[start + x] = Cell::blank(bg);
                }
                s.normalize_row(cy, bg);
                s.wrap_pending = false;
            }
            '@' => {
                let cnt = count(0).min(cols);
                let (cx, cy) = self.cursor();
                let bg = self.bg;
                let s = self.screen_mut();
                let start = cy * cols;
                let tail = cols - cx;
                let cnt = cnt.min(tail);
                if cnt < tail {
                    s.cells.copy_within(start + cx..start + cols - cnt, start + cx + cnt);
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
                let s = self.screen_mut();
                let start = cy * cols;
                for x in cx..(cx + cnt).min(cols) {
                    s.cells[start + x] = Cell::blank(bg);
                }
                s.normalize_row(cy, bg);
            }
            'Z' => {
                // Cursor backward tab.
                let s = self.screen_mut();
                for _ in 0..count(0) {
                    if s.cx == 0 {
                        break;
                    }
                    s.cx = (s.cx - 1) / 8 * 8;
                }
                s.wrap_pending = false;
            }
            'I' => {
                for _ in 0..count(0) {
                    self.tab();
                }
            }
            'S' => self.scroll_up_region_only(count(0)),
            'T' => self.scroll_down_region_only(count(0)),
            'r' => {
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
            's' if intermediates.is_empty() => self.save_cursor(),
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
                    _ => {}
                }
            }
            'g' | 'q' | 't' | 'p' | '!' | '~' => {}
            _ => {}
        }
    }

    fn decrqm_status(&self, private: bool, mode: u16) -> u8 {
        if private {
            match mode {
                1 => return if self.app_cursor { 1 } else { 2 },
                6 => return if self.main.origin { 1 } else { 2 },
                7 => return if self.main.autowrap { 1 } else { 2 },
                12 => return if self.blink_enabled { 1 } else { 2 },
                25 => return if self.cursor_visible { 1 } else { 2 },
                47 | 1047 => return if self.alt_active { 1 } else { 2 },
                1048 | 1049 => return 2,
                9 | 1000 | 1002 | 1003 => {
                    let bit = match mode {
                        1002 => 2,
                        1003 => 4,
                        _ => 1,
                    };
                    return if self.mouse_mode & bit != 0 { 1 } else { 2 };
                }
                1004 => return if self.focus_report { 1 } else { 2 },
                1005 => return if self.mouse_utf8 { 1 } else { 2 },
                1006 => return if self.mouse_sgr { 1 } else { 2 },
                1015 => return if self.mouse_urxvt { 1 } else { 2 },
                1016 => return if self.mouse_pixels { 1 } else { 2 },
                2004 => return if self.bracketed_paste { 1 } else { 2 },
                2026 => return if self.sync_output { 1 } else { 2 },
                _ => return 0,
            }
        }
        match mode {
            4 => if self.main.insert { 1 } else { 2 },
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
                // OSC 9;4;state[;progress] is a ConEmu/Windows Terminal progress
                // report, not a notification. Ignore it so progress bars do not
                // spam the desktop with "4;<state>" notifications.
                let progress = params.get(1).map(|p| *p == b"4").unwrap_or(false);
                if !progress {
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
            b"133" => {
                // FinalTerm / iTerm2 shell integration prompt marks.
                let sub = params.get(1).map(|p| String::from_utf8_lossy(p)).unwrap_or_default();
                if let Some(kind) = sub.chars().next() {
                    if matches!(kind, 'A' | 'B' | 'C' | 'D') && !self.alt_active {
                        let line = self.scrollback.len() + self.cursor().1;
                        self.prompt_marks.push(PromptMark { line, kind });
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
        if !intermediates.is_empty() {
            return;
        }
        match byte {
            b'7' => self.save_cursor(),
            b'8' => self.restore_cursor(),
            b'D' => self.linefeed(),
            b'E' => {
                self.carriage_return();
                self.linefeed();
            }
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
        // DCS w : kitty graphics-compatible PNG/raw passthrough (very small subset).
        self.graphics_capture.clear();
        if intermediates.is_empty() {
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
                    data_id,
                    line: sb + cy,
                    col: cx,
                    cell_w: (w / 8).max(1),
                    cell_h: (h / 16).max(1),
                    z: 0,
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
                    data_id,
                    line,
                    col,
                    cell_w: cw.clamp(1, 4096),
                    cell_h: ch.clamp(1, 4096),
                    z: 0,
                });
            }
            b'c' => {
                if a == 0 {
                    self.images.clear();
                    if b == 1 {
                        self.image_data.clear();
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
    fn apply_kitty_graphics(&mut self, ctrl: &str, bytes: &[u8]) {
        if self.image_data.len() > 256 {
            return;
        }
        let mut action = 'T';
        let mut id: u32 = 0;
        let mut cols: usize = 0;
        let mut rows: usize = 0;
        let mut z: i32 = 0;
        let mut fmt: u32 = 100;
        for kv in ctrl.split(',') {
            let Some((k, v)) = kv.split_once('=') else { continue };
            match k {
                "a" => action = v.chars().next().unwrap_or('T'),
                "i" => id = v.parse().unwrap_or(0),
                "c" => cols = v.parse().unwrap_or(0),
                "r" => rows = v.parse().unwrap_or(0),
                "z" => z = v.parse().unwrap_or(0),
                "f" => fmt = v.parse().unwrap_or(100),
                _ => {}
            }
        }
        match action {
            'q' => return,
            'd' => {
                if id == 0 {
                    self.images.clear();
                } else {
                    self.images.retain(|p| p.id != id);
                }
                return;
            }
            't' | 'T' => {}
            _ => return,
        }
        if bytes.is_empty() || bytes.len() > 8 * 1024 * 1024 {
            return;
        }
        if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") || fmt != 100 {
            return;
        }
        let Some((w, h)) = decoded_png_dims(bytes) else { return };
        let data_id = self.image_data.len() as u32 + 1;
        self.image_data.push(bytes.to_vec());
        self.image_revision = self.image_revision.wrapping_add(1);
        if action == 't' {
            return;
        }
        let sb = self.scrollback.len();
        let line = sb + self.cursor().1;
        let col = self.cursor().0;
        let img_id = if id != 0 {
            id
        } else {
            let v = self.image_next_id;
            self.image_next_id += 1;
            v
        };
        self.images.retain(|p| p.id != img_id);
        let cell_w = if cols > 0 { cols } else { (w / 8).max(1) };
        let cell_h = if rows > 0 { rows } else { (h / 16).max(1) };
        self.images.push(ImagePlacement {
            id: img_id,
            data_id,
            line,
            col,
            cell_w: cell_w.clamp(1, 4096),
            cell_h: cell_h.clamp(1, 4096),
            z,
        });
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
                self.apply_kitty_graphics(&ctrl, &bytes);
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

fn decoded_png_dims(data: &[u8]) -> Option<(usize, usize)> {
    let dec = png::Decoder::new(std::io::Cursor::new(data));
    let reader = dec.read_info().ok()?;
    let info = reader.info();
    Some((info.width as usize, info.height as usize))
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
                        let r = (vals[0] * 255.0 / 100.0).clamp(0.0, 255.0) as u8;
                        let g = (vals[1] * 255.0 / 100.0).clamp(0.0, 255.0) as u8;
                        let bl = (vals[2] * 255.0 / 100.0).clamp(0.0, 255.0) as u8;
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
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&c)
}

/// Indic virama/linker marks: a consonant following one joins the previous
/// cell's cluster (conjunct), instead of starting a new cell.
fn is_virama(c: char) -> bool {
    matches!(
        c,
        '\u{094D}' // Devanagari
            | '\u{09CD}' // Bengali
            | '\u{0A4D}' // Gurmukhi
            | '\u{0ACD}' // Gujarati
            | '\u{0B4D}' // Oriya
            | '\u{0BCD}' // Tamil
            | '\u{0C4D}' // Telugu
            | '\u{0CCD}' // Kannada
            | '\u{0D4D}' // Malayalam
            | '\u{0F84}' // Tibetan halanta
            | '\u{11046}' // Brahmi virama
            | '\u{11133}' // Chakma virama
            | '\u{111C0}' // Sharada virama
            | '\u{11241}' // Grantha virama
            | '\u{11722}' // Ahom virama
            | '\u{1BAA}' // Balinese adeg adeg
            | '\u{A98B}' // Javanese pangkon
    )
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
    fn osc133_prompt_marks() {
        let (mut t, mut p) = term(20, 4);
        run(&mut t, &mut p, "\x1b]133;A\x07$ ls\r\n\x1b]133;D;1\x07");
        assert!(t.prompt_marks.iter().any(|m| m.kind == 'A'));
        assert!(t.prompt_marks.iter().any(|m| m.kind == 'D'));
        let before = t.prompt_marks.len();
        t.clear_scrollback();
        assert!(t.prompt_marks.len() <= before);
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
}
