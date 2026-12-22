//! Terminal state model: cell grid, VT parsing, scrollback. No I/O here.

use std::collections::VecDeque;
use unicode_width::UnicodeWidthChar;
use vte::{Params, Perform};

// Cell layout: 12 bytes. Low 21 bits of ch_attrs hold the codepoint, upper bits attrs.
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
}

impl Cell {
    #[inline]
    pub fn blank(bg: u32) -> Self {
        Cell { ch_attrs: b' ' as u32, fg: C_DEFAULT, bg }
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
    pub dirty: bool,
    last_printed: Option<Cell>,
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
            dirty: true,
            last_printed: None,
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
        matches!(self.cursor_style, 0 | 1 | 3 | 5)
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
        self.dirty = true;
    }

    /// Rebuild the main screen and scrollback at a new size, reflowing soft-wrapped lines.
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
        let sb_len = self.scrollback.len();
        let total_source_rows = sb_len + old_main.rows;
        let cursor_source_row = sb_len + old_main.cy;
        let cursor_cx = old_main.cx;
        let cursor_active = !self.alt_active;

        // 1. Merge soft-wrapped rows into logical lines.
        let mut logicals: Vec<Vec<Cell>> = Vec::with_capacity(sb_len + 4);
        let mut cur: Vec<Cell> = Vec::with_capacity(new_cols);
        let mut prev_wrapped = false;
        let mut cursor_map: Option<(usize, usize)> = None; // (logical line index, cell offset)
        for idx in 0..total_source_rows {
            let row: &[Cell] = if idx < sb_len { &self.scrollback[idx] } else { old_main.row(idx - sb_len) };
            if !prev_wrapped && !cur.is_empty() {
                logicals.push(std::mem::take(&mut cur));
            }
            let wrapped = row.last().map(|c| c.is_wrapped()).unwrap_or(false);
            let contains_cursor = cursor_active && idx == cursor_source_row;
            let mut end = row.len();
            if !wrapped {
                let min_end = if contains_cursor { (cursor_cx + 1).min(row.len()) } else { 0 };
                while end > min_end && is_trim_blank(&row[end - 1]) {
                    end -= 1;
                }
            }
            let base = cur.len();
            for c in &row[..end] {
                let mut c = *c;
                c.ch_attrs &= !A_WRAPPED;
                cur.push(c);
            }
            if contains_cursor {
                let off = if end == 0 { base } else { base + cursor_cx.min(end - 1) };
                cursor_map = Some((logicals.len(), off));
            }
            prev_wrapped = wrapped;
        }
        if !cur.is_empty() || logicals.is_empty() {
            logicals.push(cur);
        }

        // 2. Re-split logical lines at the new width.
        let mut out_rows: Vec<Vec<Cell>> = Vec::with_capacity(total_source_rows.max(new_rows));
        let mut new_cursor: Option<(usize, usize)> = None;
        for (li, line) in logicals.iter().enumerate() {
            let base_row = out_rows.len();
            let mut chunk: Vec<Cell> = Vec::with_capacity(new_cols);
            let mut i = 0;
            while i < line.len() {
                let cell = line[i];
                let wide = cell.is_wide() && i + 1 < line.len() && line[i + 1].is_widecont();
                if wide && chunk.len() + 2 > new_cols {
                    chunk.resize(new_cols, Cell::blank(C_DEFAULT));
                    out_rows.push(std::mem::take(&mut chunk));
                    chunk = Vec::with_capacity(new_cols);
                    if new_cols < 2 {
                        i += 2; // degenerate 1-column grid cannot hold wide pairs
                    }
                    continue;
                }
                chunk.push(cell);
                if wide {
                    chunk.push(line[i + 1]);
                    i += 2;
                } else {
                    i += 1;
                }
                if chunk.len() >= new_cols {
                    out_rows.push(std::mem::take(&mut chunk));
                    chunk = Vec::with_capacity(new_cols);
                }
            }
            if !chunk.is_empty() || out_rows.len() == base_row {
                chunk.resize(new_cols, Cell::blank(C_DEFAULT));
                out_rows.push(chunk);
            }
            let nchunks = out_rows.len() - base_row;
            let wrapped_end = out_rows.len().saturating_sub(1);
            for ch in &mut out_rows[base_row..wrapped_end] {
                if let Some(last) = ch.last_mut() {
                    last.ch_attrs |= A_WRAPPED;
                }
            }
            if let Some((cl, off)) = cursor_map {
                if cl == li {
                    let ci = (off / new_cols).min(nchunks.saturating_sub(1));
                    let cx = (off % new_cols).min(new_cols - 1);
                    new_cursor = Some((base_row + ci, cx));
                }
            }
        }

        // 3. Split overflow into scrollback and install the new visible screen.
        let total = out_rows.len();
        let overflow = total.saturating_sub(new_rows);
        self.scrollback.clear();
        self.scrollback_bytes = 0;
        self.scrollback_evicted = 0;
        let mut iter = out_rows.into_iter();
        for _ in 0..overflow {
            if let Some(row) = iter.next() {
                let bytes = row.len() * std::mem::size_of::<Cell>();
                self.scrollback_bytes += bytes;
                self.scrollback.push_back(row);
            }
        }
        self.evict_scrollback();
        let mut cells: Vec<Cell> = Vec::with_capacity(new_cols * new_rows);
        let mut filled = 0usize;
        for row in iter {
            cells.extend_from_slice(&row);
            filled += 1;
        }
        for _ in filled..new_rows {
            cells.extend(std::iter::repeat(Cell::blank(C_DEFAULT)).take(new_cols));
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
        while self.scrollback_bytes > self.scrollback_cap {
            match self.scrollback.pop_front() {
                Some(row) => {
                    self.scrollback_bytes = self.scrollback_bytes.saturating_sub(row.len() * cell);
                    self.scrollback_evicted = self.scrollback_evicted.saturating_add(1);
                }
                None => break,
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
        self.scrollback.clear();
        self.scrollback_bytes = 0;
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
        let s = self.screen_mut();
        let (mut cx, cy) = (s.cx.min(s.cols - 1), s.cy.min(s.rows - 1));
        if s.wrap_pending {
            // The base character sits in the last column of the current row.
            cx = s.cols - 1;
        } else if cx == 0 {
            return;
        } else {
            cx -= 1;
        }
        // Attach to the wide lead cell, not its continuation cell.
        let mut idx = s.idx(cx, cy);
        if s.cells[idx].is_widecont() && cx > 0 {
            cx -= 1;
            idx = s.idx(cx, cy);
        }
        let base = s.cells[idx].ch();
        if let Some(ch) = compose_mark(base, mark) {
            s.cells[idx].ch_attrs = (s.cells[idx].ch_attrs & !CH_MASK) | (ch as u32);
            self.dirty = true;
        }
    }

    fn puts(&mut self, c: char) {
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

        let mut cell = Cell { ch_attrs: c as u32 | attrs, fg, bg };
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
            let cont = Cell { ch_attrs: A_WIDECONT | (b' ' as u32) | attrs, fg, bg };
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
        self.dirty = true;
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
        self.dirty = true;
    }

    fn leave_alt(&mut self, restore_cursor: bool) {
        if !self.alt_active {
            return;
        }
        self.alt_active = false;
        if restore_cursor {
            self.restore_cursor();
        }
        self.dirty = true;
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
                match p[0] {
                    4 => self.screen_mut().insert = enable,
                    // LNM (20) is not implemented; ignore it rather than toggling autowrap.
                    _ => {}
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
        self.dirty = true;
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
            self.dirty = true;
            return;
        }
        if action == 'u' {
            let first = slices.first().and_then(|s| s.first()).copied().unwrap_or(0) as u32;
            match intermediates.first() {
                Some(b'>') => {
                    self.kitty_stack.push(self.kitty_flags);
                    self.kitty_flags = first;
                    self.dirty = true;
                    return;
                }
                Some(b'<') => {
                    let num = if first == 0 { 1 } else { first };
                    for _ in 0..num {
                        if let Some(f) = self.kitty_stack.pop() {
                            self.kitty_flags = f;
                        }
                    }
                    self.dirty = true;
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
                    self.dirty = true;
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
                self.dirty = true;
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
                self.dirty = true;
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
                self.dirty = true;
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
                self.dirty = true;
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
                self.dirty = true;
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
            's' => self.save_cursor(),
            'u' => self.restore_cursor(),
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
            'g' | 'q' | 't' | 'p' | '!' | '~' => {}
            _ => {}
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
        self.dirty = true;
    }

    fn scroll_down_region_only(&mut self, n: usize) {
        let bg = self.bg;
        let s = if self.alt_active { self.alt.as_mut().unwrap() } else { &mut self.main };
        scroll_region(s, n as isize, bg, false);
        self.dirty = true;
    }

    fn osc(&mut self, params: &[&[u8]]) {
        let Some(&cmd) = params.first() else { return };
        match cmd {
            b"0" | b"1" | b"2" => {
                if params.len() > 1 {
                    let mut s = String::new();
                    for (i, part) in params[1..].iter().enumerate() {
                        if i > 0 {
                            s.push(';');
                        }
                        s.push_str(&String::from_utf8_lossy(part));
                    }
                    self.title = s.chars().filter(|c| !c.is_control()).collect();
                    self.dirty = true;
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
                            self.dirty = true;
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
                self.dirty = true;
            }
            b"7" => {
                if params.len() > 1 {
                    let s = String::from_utf8_lossy(params[1]);
                    if let Some(rest) = s.strip_prefix("file://") {
                        if let Some(i) = rest.find('/') {
                            self.cwd = Some(percent_decode(&rest[i..]));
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
                            if self.fg_explicit { self.query_fg } else { self.query_fg }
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
                        self.dirty = true;
                    }
                }
            }
            b"112" => {
                self.cursor_override = None;
                self.dirty = true;
            }
            _ => {}
        }
    }
}

fn is_trim_blank(c: &Cell) -> bool {
    c.ch() == ' '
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
            0x0A | 0x0B | 0x0C => self.linefeed(),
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
        self.dirty = true;
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        self.osc(params);
    }
}

impl Terminal {
    /// Feed raw PTY bytes through the parser.
    pub fn feed(&mut self, parser: &mut vte::Parser, bytes: &[u8]) {
        for &b in bytes {
            parser.advance(self, b);
        }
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
            push_cells(&mut tmp, &cells[c0..b]);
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
        loop {
            let Some(cells) = self.line_cells(line) else { break };
            let last_col = cells.len().saturating_sub(1);
            if line == end.0 {
                let stop = end.1.min(last_col);
                push_cells_trimmed(&mut out, &cells[col.min(cells.len())..=stop]);
                break;
            }
            let slice = if col < cells.len() { &cells[col..] } else { &cells[cells.len()..] };
            // trim trailing spaces on hard-wrapped-free lines
            push_cells_trimmed(&mut out, slice);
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
}

fn push_cells(out: &mut String, cells: &[Cell]) {
    for c in cells {
        if c.is_widecont() {
            continue;
        }
        out.push(c.ch());
    }
}

fn push_cells_trimmed(out: &mut String, cells: &[Cell]) {
    let mut tmp = String::new();
    push_cells(&mut tmp, cells);
    let trimmed = tmp.trim_end_matches(' ');
    out.push_str(trimmed);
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

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hv = |c: u8| match c {
                b'0'..=b'9' => Some(c - b'0'),
                b'a'..=b'f' => Some(c - b'a' + 10),
                b'A'..=b'F' => Some(c - b'A' + 10),
                _ => None,
            };
            if let (Some(h), Some(l)) = (hv(b[i + 1]), hv(b[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_osc_rgb(s: &str) -> Option<u32> {
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return u32::from_str_radix(hex, 16).ok();
        }
        return None;
    }
    let rest = s.strip_prefix("rgb:")?;
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 3 { return None; }
    let comp = |p: &str| -> Option<u32> {
        if p.is_empty() || p.len() > 4 || !p.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
        let v = u32::from_str_radix(p, 16).ok()?;
        let max = (1u32 << (4 * p.len() as u32)) - 1;
        Some((v * 255 + max / 2) / max)
    };
    Some((comp(parts[0])? << 16) | (comp(parts[1])? << 8) | comp(parts[2])?)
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
    fn selection_trims_trailing_spaces_on_last_line() {
        let (mut t, mut p) = term(10, 2);
        run(&mut t, &mut p, "ab   \r\ncd  ");
        assert_eq!(t.selection_text((0, 0), (1, 3)), "ab\ncd");
        assert_eq!(t.selection_text((0, 0), (0, 4)), "ab");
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
