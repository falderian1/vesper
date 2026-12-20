//! Wayland client layer: window, buffers, input, tabs/splits, clipboard, event loop.

use crate::input::{self, KeyEvent, KeyModes, Keyboard};
use crate::pty::{self, Pty};
use crate::render::{self, Rect, Renderer, Selection, View};
use crate::term::Terminal;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, RawFd};
use std::ptr;
use std::time::{Duration, Instant};
use wayland_client::backend::ObjectId;
use wayland_client::{
    delegate_noop,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{
        wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
        wl_data_source, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    },
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1, zwp_primary_selection_device_v1,
    zwp_primary_selection_offer_v1, zwp_primary_selection_source_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use xkbcommon::xkb::keysyms::*;

pub struct Config {
    pub font_px: f32,
    pub alpha: u8,
    pub scrollback_cap: usize,
    pub init_w: i32,
    pub init_h: i32,
    pub padding: i32,
    pub light: bool,
    pub force_scale: Option<f32>,
}

impl Config {
    fn from_env() -> Config {
        let font_px = std::env::var("WISP_FONT_SIZE")
            .ok()
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(18.0)
            .clamp(6.0, 96.0);
        let alpha_f = std::env::var("WISP_ALPHA")
            .ok()
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(0.92)
            .clamp(0.1, 1.0);
        let scrollback_kb = std::env::var("WISP_SCROLLBACK_KB")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1024);
        let padding = std::env::var("WISP_PADDING")
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(8)
            .clamp(0, 64);
        let light = std::env::var("WISP_THEME").map(|s| s.eq_ignore_ascii_case("light")).unwrap_or(false);
        let force_scale = std::env::var("WISP_SCALE")
            .ok()
            .and_then(|s| s.parse::<f32>().ok())
            .map(|v| v.clamp(0.5, 4.0));
        Config {
            font_px,
            alpha: (alpha_f * 255.0).round() as u8,
            scrollback_cap: scrollback_kb.saturating_mul(1024),
            init_w: 1200,
            init_h: 720,
            padding,
            light,
            force_scale,
        }
    }
}

fn content_rect(rect: Rect, pad: i32) -> Rect {
    let p = pad.min(rect.w / 2).min(rect.h / 2).max(0);
    Rect::new(rect.x + p, rect.y + p, (rect.w - 2 * p).max(0), (rect.h - 2 * p).max(0))
}

struct ShmBuffer {
    buffer: wl_buffer::WlBuffer,
    _file: File,
    ptr: *mut u32,
    len: usize,
    width: i32,
    height: i32,
    busy: bool,
}

impl ShmBuffer {
    fn pixels(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len / 4) }
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

struct Pane {
    pty: Pty,
    term: Terminal,
    parser: vte::Parser,
    out: Vec<u8>,
    dirty: bool,
    scroll_offset: usize,
    selection: Option<Selection>,
    selecting: bool,
    sel_anchor: (usize, usize),
    title: String,
}

impl Pane {
    fn new(cols: usize, rows: usize, cell_w: u16, cell_h: u16, cfg: &Config) -> io::Result<Pane> {
        let pty = Pty::spawn(cols as u16, rows as u16, cell_w, cell_h)?;
        let term = Terminal::new(cols, rows, cfg.scrollback_cap);
        Ok(Pane {
            pty,
            term,
            parser: vte::Parser::new(),
            out: Vec::new(),
            dirty: true,
            scroll_offset: 0,
            selection: None,
            selecting: false,
            sel_anchor: (0, 0),
            title: "wisp".into(),
        })
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.term.feed(&mut self.parser, bytes);
        self.dirty = true;
        if self.scroll_offset > self.term.scrollback.len() {
            self.scroll_offset = self.term.scrollback.len();
        }
    }

    fn queue_write(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.out.extend_from_slice(data);
        self.flush_out();
        self.drain_replies();
    }

    fn flush_out(&mut self) {
        while !self.out.is_empty() {
            match self.pty.write(&self.out) {
                Ok(0) => break,
                Ok(n) => {
                    self.out.drain(..n);
                }
                Err(_) => {
                    self.out.clear();
                    break;
                }
            }
        }
    }

    fn drain_replies(&mut self) {
        if !self.term.replies.is_empty() {
            let r = std::mem::take(&mut self.term.replies);
            self.out.extend_from_slice(&r);
            self.flush_out();
        }
    }

    fn write_paste(&mut self, text: &str) {
        if self.term.bracketed_paste {
            let mut buf = Vec::with_capacity(text.len() + 12);
            buf.extend_from_slice(b"\x1b[200~");
            buf.extend_from_slice(text.as_bytes());
            buf.extend_from_slice(b"\x1b[201~");
            self.queue_write(&buf);
        } else {
            self.queue_write(text.as_bytes());
        }
    }

    fn word_at(&self, line: usize, col: usize) -> Option<((usize, usize), (usize, usize))> {
        let cells = self.term.line_cells(line)?;
        if cells.is_empty() {
            return None;
        }
        let col = col.min(cells.len() - 1);
        let is_word = |c: char| !c.is_whitespace() && !"()[]{}<>\"'`|;&,".contains(c);
        let ch_at = |x: usize| -> char {
            let c = cells[x];
            if c.is_widecont() { ' ' } else { c.ch() }
        };
        if !is_word(ch_at(col)) {
            return Some(((line, col), (line, col)));
        }
        let mut a = col;
        while a > 0 && is_word(ch_at(a - 1)) {
            a -= 1;
        }
        let mut b = col;
        while b + 1 < cells.len() && is_word(ch_at(b + 1)) {
            b += 1;
        }
        Some(((line, a), (line, b)))
    }

    fn line_at(&self, line: usize) -> Option<((usize, usize), (usize, usize))> {
        let cells = self.term.line_cells(line)?;
        if cells.is_empty() {
            return None;
        }
        let mut last = cells.len() - 1;
        while last > 0 && cells[last].ch() == ' ' && !cells[last].is_wrapped() {
            last -= 1;
        }
        Some(((line, 0), (line, last)))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Axis {
    LeftRight,
    TopBottom,
}

#[derive(Clone)]
enum Node {
    Leaf(u64),
    Split { axis: Axis, ratio: f32, a: Box<Node>, b: Box<Node> },
}

#[derive(Clone)]
struct Tab {
    root: Node,
    focus: u64,
}

fn node_contains(node: &Node, id: u64) -> bool {
    match node {
        Node::Leaf(x) => *x == id,
        Node::Split { a, b, .. } => node_contains(a, id) || node_contains(b, id),
    }
}

fn leaves_of(node: &Node, out: &mut Vec<u64>) {
    match node {
        Node::Leaf(x) => out.push(*x),
        Node::Split { a, b, .. } => {
            leaves_of(a, out);
            leaves_of(b, out);
        }
    }
}

fn remove_leaf(node: Node, id: u64) -> Option<Node> {
    match node {
        Node::Leaf(x) => {
            if x == id { None } else { Some(Node::Leaf(x)) }
        }
        Node::Split { axis, ratio, a, b } => {
            if node_contains(&a, id) {
                match remove_leaf(*a, id) {
                    Some(na) => Some(Node::Split { axis, ratio, a: Box::new(na), b }),
                    None => Some(*b),
                }
            } else if node_contains(&b, id) {
                match remove_leaf(*b, id) {
                    Some(nb) => Some(Node::Split { axis, ratio, a, b: Box::new(nb) }),
                    None => Some(*a),
                }
            } else {
                Some(Node::Split { axis, ratio, a, b })
            }
        }
    }
}

fn layout_node(node: &Node, rect: Rect, out: &mut HashMap<u64, Rect>) {
    match node {
        Node::Leaf(id) => {
            out.insert(*id, rect);
        }
        Node::Split { axis, ratio, a, b } => {
            let gap = 1;
            match axis {
                Axis::LeftRight => {
                    let usable = (rect.w - gap).max(2);
                    let wa = ((usable as f32 * ratio).round() as i32).clamp(1, usable - 1);
                    layout_node(a, Rect::new(rect.x, rect.y, wa, rect.h), out);
                    layout_node(b, Rect::new(rect.x + wa + gap, rect.y, usable - wa, rect.h), out);
                }
                Axis::TopBottom => {
                    let usable = (rect.h - gap).max(2);
                    let ha = ((usable as f32 * ratio).round() as i32).clamp(1, usable - 1);
                    layout_node(a, Rect::new(rect.x, rect.y, rect.w, ha), out);
                    layout_node(b, Rect::new(rect.x, rect.y + ha + gap, rect.w, usable - ha), out);
                }
            }
        }
    }
}

fn split_leaf(node: &mut Node, id: u64, axis: Axis, new_id: u64) -> bool {
    match node {
        Node::Leaf(x) => {
            if *x == id {
                let old = *x;
                *node = Node::Split {
                    axis,
                    ratio: 0.5,
                    a: Box::new(Node::Leaf(old)),
                    b: Box::new(Node::Leaf(new_id)),
                };
                true
            } else {
                false
            }
        }
        Node::Split { a, b, .. } => split_leaf(a, id, axis, new_id) || split_leaf(b, id, axis, new_id),
    }
}

fn adjust_parent_split(node: &mut Node, id: u64, axis: Axis, delta: f32) -> bool {
    match node {
        Node::Leaf(_) => false,
        Node::Split { axis: sax, ratio, a, b } => {
            let a_direct = matches!(&**a, Node::Leaf(x) if *x == id);
            let b_direct = matches!(&**b, Node::Leaf(x) if *x == id);
            if a_direct || b_direct {
                if *sax == axis {
                    let sign = if a_direct { 1.0 } else { -1.0 };
                    *ratio = (*ratio + delta * sign).clamp(0.1, 0.9);
                    return true;
                }
                return false;
            }
            adjust_parent_split(a, id, axis, delta) || adjust_parent_split(b, id, axis, delta)
        }
    }
}

struct HeldKey {
    evdev: u32,
    ev: KeyEvent,
    next: u64,
}

struct TabHit {
    idx: usize,
    tab: Rect,
    close: Rect,
}

pub struct App {
    conn: Connection,
    qh: QueueHandle<App>,
    _compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    surface: wl_surface::WlSurface,
    _xdg_surface: xdg_surface::XdgSurface,
    toplevel: xdg_toplevel::XdgToplevel,
    _decoration: Option<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1>,
    decor_server_side: bool,
    decor_configured: bool,
    // Window state
    width: i32,
    height: i32,
    scale: f32,
    configured: bool,
    pending_size: Option<(i32, i32)>,
    buffer: Option<ShmBuffer>,
    needs_render: bool,
    running: bool,
    // Seat
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    kb: Keyboard,
    focused: bool,
    pointer_pos: (f64, f64),
    pointer_down: bool,
    pointer_pane: u64,
    serial: u32,
    last_click: Option<(Instant, u32, usize, usize)>,
    click_count: u32,
    // Clipboard
    ddm: Option<wl_data_device_manager::WlDataDeviceManager>,
    data_device: Option<wl_data_device::WlDataDevice>,
    clipboard_offer: Option<wl_data_offer::WlDataOffer>,
    offer_mimes: Vec<String>,
    source: Option<wl_data_source::WlDataSource>,
    clipboard_data: Vec<u8>,
    clipboard_dirty: bool,
    // Primary selection
    psdm: Option<zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1>,
    primary_device: Option<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1>,
    primary_offer: Option<zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1>,
    primary_mimes: Vec<String>,
    primary_source: Option<zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1>,
    primary_data: Vec<u8>,
    primary_dirty: bool,
    // HiDPI / fractional scale
    _frac_scale_obj: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    force_scale: Option<f32>,
    use_viewport_scale: bool,
    viewport: Option<wp_viewport::WpViewport>,
    _output: Option<wl_output::WlOutput>,
    output_scale: i32,
    entered_outputs: Vec<ObjectId>,
    // Cursor shape
    cursor_mgr: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
    cursor_dev: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    pointer_enter_serial: u32,
    current_cursor_shape: Option<wp_cursor_shape_device_v1::Shape>,
    // Mouse reporting
    mouse_pressed_code: Option<u32>,
    last_mouse_cell: Option<(u64, usize, usize)>,
    // Timers / cursor
    timerfd: RawFd,
    start: Instant,
    blink_at: u64,
    cursor_on: bool,
    held: Option<HeldKey>,
    // App
    renderer: Renderer,
    panes: HashMap<u64, Pane>,
    tabs: Vec<Tab>,
    active_tab: usize,
    next_pane_id: u64,
    pane_rects: HashMap<u64, Rect>,
    tab_bar_h: i32,
    base_tab_h: i32,
    last_title: String,
    cfg: Config,
}

fn now_ms(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

impl App {
    fn focus_id(&self) -> u64 {
        self.tabs.get(self.active_tab).map(|t| t.focus).unwrap_or(0)
    }

    fn focus_pane(&self) -> Option<&Pane> {
        self.panes.get(&self.focus_id())
    }

    fn focus_pane_mut(&mut self) -> Option<&mut Pane> {
        let id = self.focus_id();
        self.panes.get_mut(&id)
    }

    fn make_buffer(&self, w: i32, h: i32) -> io::Result<ShmBuffer> {
        let size = (w as usize) * (h as usize) * 4;
        let name = b"wisp\0";
        let fd = unsafe { libc::memfd_create(name.as_ptr() as *const _, libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(size as u64)?;
        let pool = self.shm.create_pool(file.as_fd(), size as i32, &self.qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &self.qh, ());
        pool.destroy();
        let ptr = unsafe {
            libc::mmap(ptr::null_mut(), size, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, file.as_raw_fd(), 0)
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(ShmBuffer { buffer, _file: file, ptr: ptr as *mut u32, len: size, width: w, height: h, busy: false })
    }

    fn px(&self, logical: i32) -> i32 {
        (logical as f32 * self.scale).round() as i32
    }

    fn pad_px(&self) -> i32 {
        self.px(self.cfg.padding)
    }

    fn buf_size(&self) -> (i32, i32) {
        ((self.width as f32 * self.scale).round() as i32, (self.height as f32 * self.scale).round() as i32)
    }

    fn inner_rect(&self, rect: Rect) -> Rect {
        content_rect(rect, self.pad_px())
    }

    fn rebuild_buffer(&mut self) {
        if self.width <= 0 || self.height <= 0 {
            return;
        }
        let (bw, bh) = self.buf_size();
        if bw <= 0 || bh <= 0 {
            return;
        }
        if let Some(old) = self.buffer.take() {
            old.buffer.destroy();
        }
        match self.make_buffer(bw, bh) {
            Ok(b) => self.buffer = Some(b),
            Err(e) => eprintln!("wisp: shm buffer: {}", e),
        }
        if self.use_viewport_scale {
            self.surface.set_buffer_scale(1);
            if let Some(vp) = &self.viewport {
                vp.set_destination(self.width, self.height);
            }
        } else {
            self.surface.set_buffer_scale(self.scale.round().max(1.0) as i32);
        }
        self.needs_render = true;
    }

    fn should_show_tab_bar(&self) -> bool {
        if !self.decor_configured {
            return true;
        }
        if !self.decor_server_side {
            return true;
        }
        self.tabs.len() > 1
    }

    fn update_chrome(&mut self) {
        self.base_tab_h = (self.renderer.fonts.cell_h as i32 + self.px(8)).max(self.px(20));
        self.tab_bar_h = if self.should_show_tab_bar() { self.base_tab_h } else { 0 };
    }

    fn relayout(&mut self) {
        self.update_chrome();
        let (bw, bh) = self.buf_size();
        let area = Rect::new(0, self.tab_bar_h, bw.max(0), (bh - self.tab_bar_h).max(0));
        let mut map = HashMap::new();
        if let Some(tab) = self.tabs.get(self.active_tab) {
            layout_node(&tab.root, area, &mut map);
        }
        self.pane_rects = map;
        self.sync_pane_sizes();
        self.needs_render = true;
    }

    fn sync_pane_sizes(&mut self) {
        let (cw, ch) = (self.renderer.cell_w() as usize, self.renderer.cell_h() as usize);
        if cw == 0 || ch == 0 {
            return;
        }
        let mut updates: Vec<(u64, usize, usize)> = Vec::new();
        let pad = self.pad_px();
        for (id, r) in self.pane_rects.iter() {
            let c = content_rect(*r, pad);
            let cols = ((c.w.max(0) as usize) / cw).max(1);
            let rows = ((c.h.max(0) as usize) / ch).max(1);
            if let Some(p) = self.panes.get(id) {
                if p.term.cols() != cols || p.term.rows() != rows {
                    updates.push((*id, cols, rows));
                }
            }
        }
        for (id, cols, rows) in updates {
            if let Some(p) = self.panes.get_mut(&id) {
                p.term.resize(cols, rows);
                p.pty.resize(cols as u16, rows as u16, cw as u16, ch as u16);
                p.dirty = true;
                p.selection = None;
                p.selecting = false;
                if p.scroll_offset > p.term.scrollback.len() {
                    p.scroll_offset = p.term.scrollback.len();
                }
            }
        }
    }

    fn on_configure(&mut self) {
        let (w, h) = match self.pending_size {
            Some((w, h)) if w > 0 && h > 0 => (w, h),
            _ => (self.width, self.height),
        };
        let first = !self.configured;
        self.configured = true;
        if first || w != self.width || h != self.height {
            self.width = w.max(200);
            self.height = h.max(100);
            self.rebuild_buffer();
            self.relayout();
        }
        self.needs_render = true;
    }

    fn spawn_pane(&mut self) -> Option<u64> {
        let (cw, ch) = (self.renderer.cell_w() as usize, self.renderer.cell_h() as usize);
        let (bw, bh) = self.buf_size();
        let pad = self.pad_px() as usize;
        let cols = ((bw.max(1) as usize).saturating_sub(2 * pad) / cw.max(1)).max(1);
        let rows = ((bh - self.tab_bar_h).max(1) as usize).saturating_sub(2 * pad) / ch.max(1);
        let rows = rows.max(1);
        match Pane::new(cols, rows, cw as u16, ch as u16, &self.cfg) {
            Ok(p) => {
                let id = self.next_pane_id;
                self.next_pane_id += 1;
                self.panes.insert(id, p);
                Some(id)
            }
            Err(e) => {
                eprintln!("wisp: spawn shell: {}", e);
                None
            }
        }
    }

    fn new_tab(&mut self) {
        let Some(id) = self.spawn_pane() else { return };
        self.tabs.push(Tab { root: Node::Leaf(id), focus: id });
        self.active_tab = self.tabs.len() - 1;
        self.relayout();
    }

    fn split_focused(&mut self, axis: Axis) {
        let fid = self.focus_id();
        if fid == 0 || !self.panes.contains_key(&fid) {
            return;
        }
        let Some(new_id) = self.spawn_pane() else { return };
        let tab = &mut self.tabs[self.active_tab];
        if split_leaf(&mut tab.root, fid, axis, new_id) {
            tab.focus = new_id;
            self.relayout();
        } else if let Some(p) = self.panes.remove(&new_id) {
            drop(p);
        }
    }

    fn close_pane(&mut self, id: u64) {
        let Some(tab_idx) = self.tabs.iter().position(|t| node_contains(&t.root, id)) else { return };
        let root = std::mem::replace(&mut self.tabs[tab_idx].root, Node::Leaf(0));
        let new_root = remove_leaf(root, id);
        if let Some(p) = self.panes.remove(&id) {
            drop(p);
        }
        match new_root {
            None => {
                self.tabs.remove(tab_idx);
                if self.tabs.is_empty() {
                    self.running = false;
                    return;
                }
                if tab_idx < self.active_tab {
                    self.active_tab -= 1;
                }
                if self.active_tab >= self.tabs.len() {
                    self.active_tab = self.tabs.len() - 1;
                }
            }
            Some(r) => {
                self.tabs[tab_idx].root = r;
                if self.tabs[tab_idx].focus == id || !self.panes.contains_key(&self.tabs[tab_idx].focus) {
                    let mut leaves = Vec::new();
                    leaves_of(&self.tabs[tab_idx].root, &mut leaves);
                    self.tabs[tab_idx].focus = leaves.first().copied().unwrap_or(0);
                }
            }
        }
        self.held = None;
        self.click_count = 0;
        self.relayout();
    }

    fn close_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        let mut leaves = Vec::new();
        leaves_of(&self.tabs[idx].root, &mut leaves);
        for id in leaves {
            self.panes.remove(&id);
        }
        self.tabs.remove(idx);
        if self.tabs.is_empty() {
            self.running = false;
            return;
        }
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        } else if idx < self.active_tab {
            self.active_tab -= 1;
        }
        self.click_count = 0;
        self.relayout();
    }

    fn cycle_focus(&mut self, delta: i32) {
        let Some(tab) = self.tabs.get(self.active_tab) else { return };
        let mut leaves = Vec::new();
        leaves_of(&tab.root, &mut leaves);
        if leaves.len() < 2 {
            return;
        }
        let cur = leaves.iter().position(|&x| x == tab.focus).unwrap_or(0) as i32;
        let next = (cur + delta).rem_euclid(leaves.len() as i32) as usize;
        let id = leaves[next];
        self.tabs[self.active_tab].focus = id;
        self.cursor_on = true;
        self.blink_at = now_ms(self.start) + 530;
        self.needs_render = true;
    }

    fn resize_split(&mut self, axis: Axis, delta: f32) {
        let fid = self.focus_id();
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            if adjust_parent_split(&mut tab.root, fid, axis, delta) {
                self.relayout();
            }
        }
    }

    fn zoom_font(&mut self, delta: f32, reset: bool) {
        let px = if reset { self.cfg.font_px } else { (self.renderer.fonts.px + delta).clamp(8.0, 48.0) };
        self.renderer.set_px(px, self.scale);
        self.relayout();
        self.needs_render = true;
    }

    /// Change the output scale (fractional protocol or integer fallback).
    fn set_scale(&mut self, new_scale: f32) {
        if self.force_scale.is_some() {
            return;
        }
        let new_scale = new_scale.clamp(1.0, 4.0);
        if (new_scale - self.scale).abs() < 0.001 {
            return;
        }
        self.scale = new_scale;
        let px = self.renderer.fonts.px;
        self.renderer.set_px(px, self.scale);
        self.rebuild_buffer();
        self.relayout();
        self.current_cursor_shape = None;
        self.update_cursor_shape();
        self.needs_render = true;
    }

    fn update_scale_from_outputs(&mut self) {
        if self.use_viewport_scale {
            return;
        }
        self.set_scale(self.output_scale.max(1) as f32);
    }

    fn zoom_pane_scroll(&mut self, id: u64, delta: i32) {
        let Some(p) = self.panes.get_mut(&id) else { return };
        if p.term.alt_active {
            return;
        }
        let max = p.term.scrollback.len() as i32;
        let cur = p.scroll_offset as i32;
        let new = (cur + delta).clamp(0, max);
        if new != cur {
            p.scroll_offset = new as usize;
            self.needs_render = true;
        }
    }

    fn tab_title(&self, idx: usize) -> String {
        let Some(tab) = self.tabs.get(idx) else { return String::new() };
        let id = tab.focus;
        self.panes.get(&id).map(|p| p.title.clone()).unwrap_or_else(|| "wisp".into())
    }

    fn tab_layout(&self) -> (Vec<TabHit>, Rect) {
        let cw = self.renderer.cell_w() as i32;
        let h = self.tab_bar_h;
        let m = self.px(3);
        let gap = self.px(2).max(1);
        let mut x = self.px(4);
        let mut hits = Vec::new();
        let min_w = self.px(84);
        let max_w = self.px(210);
        for (i, _) in self.tabs.iter().enumerate() {
            let title = self.tab_title(i);
            let n = title.chars().count().min(20) as i32;
            let w = (n * cw + cw * 3 + self.px(14)).clamp(min_w, max_w);
            let tab = Rect::new(x, m, w, (h - m).max(1));
            let close = Rect::new(x + w - cw - self.px(8), m, cw + self.px(8), (h - m).max(1));
            hits.push(TabHit { idx: i, tab, close });
            x += w + gap;
        }
        let plus = Rect::new(x, m, cw + self.px(14), (h - m).max(1));
        (hits, plus)
    }

    fn draw(&mut self) {
        if !self.configured || self.width <= 0 || self.height <= 0 {
            return;
        }
        let Some(mut buf) = self.buffer.take() else { return };
        if buf.busy {
            self.buffer = Some(buf);
            return;
        }
        let title = self.tab_title(self.active_tab);
        if title != self.last_title {
            self.last_title = title.clone();
            self.toplevel.set_title(title);
        }
        let bw = buf.width as usize;
        let bh = buf.height as usize;
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        let tab_h = self.tab_bar_h;
        let focus = self.focus_id();
        let theme_alpha = self.renderer.theme.alpha;
        let theme_bg = self.renderer.theme.bg;
        let base_bg = render::premult(theme_bg, theme_alpha);
        {
            let pixels = buf.pixels();
            pixels.fill(base_bg);
            // Tab bar / CSD title strip.
            if tab_h > 0 {
                let ui_bg = self.renderer.theme.ui_bg;
                let ui_fg = self.renderer.theme.ui_fg;
                let active_bg = self.renderer.theme.ui_active_bg;
                let active_fg = self.renderer.theme.ui_active_fg;
                let split = self.renderer.theme.split;
                render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(0, 0, bw as i32, tab_h), ui_bg);
                let line_h = self.px(1).max(1);
                render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(0, tab_h - line_h, bw as i32, line_h), split);
                let (hits, plus) = self.tab_layout();
                let th = self.renderer.fonts.cell_h as i32;
                let baseline = (tab_h - th) / 2 + self.renderer.fonts.baseline;
                let cw = self.renderer.cell_w() as i32;
                let pad_title = self.px(6);
                let pad_close = self.px(4);
                let accent_h = self.px(2).max(1);
                for hit in hits.iter() {
                    let active = hit.idx == self.active_tab;
                    let bg = if active { active_bg } else { ui_bg };
                    let fg = if active { active_fg } else { ui_fg };
                    render::fill_rect_opaque(pixels, bw, bh, full, hit.tab, bg);
                    if active {
                        let accent = self.renderer.theme.cursor;
                        render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(hit.tab.x, hit.tab.y + hit.tab.h - accent_h, hit.tab.w, accent_h), accent);
                    }
                    let title = self.tab_title(hit.idx);
                    let max_cols = ((hit.close.x - hit.tab.x - pad_title - pad_close).max(cw) / cw).max(1) as usize;
                    let short: String = title.chars().take(max_cols).collect();
                    self.renderer.draw_ui_text(pixels, bw, bh, hit.tab, hit.tab.x + pad_title, baseline, &short, 0, fg);
                    let cx = hit.close.x + pad_close;
                    self.renderer.draw_ui_text(pixels, bw, bh, hit.close, cx, baseline, "x", 0, fg);
                }
                let m3 = self.px(3);
                render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(plus.x, m3, plus.w, (tab_h - m3).max(1)), ui_bg);
                self.renderer.draw_ui_text(pixels, bw, bh, plus, plus.x + self.px(5), baseline, "+", 0, ui_fg);
            }
            // Panes.
            let rects: Vec<(u64, Rect)> = self.pane_rects.iter().map(|(k, v)| (*k, *v)).collect();
            for (id, rect) in rects.iter() {
                let Some(p) = self.panes.get(id) else { continue };
                let view = View {
                    cursor_on: self.cursor_on && self.focused && *id == focus,
                    scroll_offset: p.scroll_offset,
                    selection: p.selection,
                };
                let inner = self.inner_rect(*rect);
                self.renderer.render_pane(pixels, bw, bh, inner, &p.term, &view);
            }
            if rects.len() > 1 {
                let border = self.renderer.theme.border;
                let split = self.renderer.theme.split;
                let t = self.px(1).max(1);
                for (id, rect) in rects.iter() {
                    let col = if *id == focus { border } else { split };
                    render::draw_border(pixels, bw, bh, full, *rect, col, t);
                }
            }
        }
        let surface = &self.surface;
        surface.attach(Some(&buf.buffer), 0, 0);
        surface.damage_buffer(0, 0, buf.width, buf.height);
        buf.busy = true;
        self.needs_render = false;
        surface.commit();
        self.buffer = Some(buf);
    }

    fn handle_key_pressed(&mut self, evdev: u32) {
        let ev = self.kb.key_event(evdev, true);
        if self.handle_shortcut(&ev) {
            let _ = self.kb.key_event(evdev, false);
            self.cursor_on = true;
            self.blink_at = now_ms(self.start) + 530;
            self.needs_render = true;
            return;
        }
        let modes = match self.focus_pane() {
            Some(p) => KeyModes {
                app_cursor: p.term.app_cursor,
                newline_mode: false,
            },
            None => return,
        };
        let bytes = input::encode_key(&ev, modes);
        if bytes.is_empty() {
            return;
        }
        if let Some(p) = self.focus_pane_mut() {
            p.queue_write(&bytes);
            p.scroll_offset = 0;
            p.selection = None;
        }
        self.cursor_on = true;
        self.blink_at = now_ms(self.start) + 530;
        self.needs_render = true;
        if self.kb.rate > 0 {
            let now = now_ms(self.start);
            let delay = self.kb.delay.max(100) as u64;
            self.held = Some(HeldKey { evdev, ev, next: now + delay });
        }
    }

    fn handle_shortcut(&mut self, ev: &KeyEvent) -> bool {
        let ks = ev.keysym;
        if ev.ctrl && ev.shift {
            if is_char_key(ev, 'q') {
                self.running = false;
                return true;
            }
            if is_char_key(ev, 'c') {
                self.copy_selection();
                return true;
            }
            if is_char_key(ev, 'v') {
                self.paste_clipboard();
                return true;
            }
            if is_char_key(ev, 't') {
                self.new_tab();
                return true;
            }
            if is_char_key(ev, 'l') {
                self.renderer.toggle_theme();
                self.needs_render = true;
                return true;
            }
            if is_char_key(ev, 'w') {
                let id = self.focus_id();
                self.close_pane(id);
                return true;
            }
            if is_char_key(ev, 'd') {
                self.split_focused(Axis::LeftRight);
                return true;
            }
            if is_char_key(ev, 'e') {
                self.split_focused(Axis::TopBottom);
                return true;
            }
            if ks == KEY_Left || ks == KEY_Up {
                self.cycle_focus(-1);
                return true;
            }
            if ks == KEY_Right || ks == KEY_Down {
                self.cycle_focus(1);
                return true;
            }
            if ks == 0x2b || ks == 0x3d || ks == KEY_KP_Add {
                self.zoom_font(1.0, false);
                return true;
            }
            if ks == 0x2d || ks == 0x5f || ks == KEY_KP_Subtract {
                self.zoom_font(-1.0, false);
                return true;
            }
            if ks == 0x30 || ks == KEY_KP_0 {
                self.zoom_font(0.0, true);
                return true;
            }
            if ks == KEY_Page_Up && self.active_tab > 0 {
                self.active_tab -= 1;
                self.relayout();
                return true;
            }
            if ks == KEY_Page_Down && self.active_tab + 1 < self.tabs.len() {
                self.active_tab += 1;
                self.relayout();
                return true;
            }
        }
        if ev.alt && ev.shift && !ev.ctrl {
            if ks == KEY_Left || ks == KEY_Up {
                self.resize_split(Axis::LeftRight, -0.05);
                return true;
            }
            if ks == KEY_Right || ks == KEY_Down {
                self.resize_split(Axis::LeftRight, 0.05);
                return true;
            }
        }
        false
    }

    fn handle_key_released(&mut self, evdev: u32) {
        let _ = self.kb.key_event(evdev, false);
        if self.held.as_ref().map(|h| h.evdev == evdev).unwrap_or(false) {
            self.held = None;
        }
    }

    fn pixel_to_cell(&self, id: u64, px: f64, py: f64) -> Option<(usize, usize)> {
        let rect = *self.pane_rects.get(&id)?;
        let p = self.panes.get(&id)?;
        let (cw, ch) = (self.renderer.cell_w(), self.renderer.cell_h());
        if cw == 0 || ch == 0 {
            return None;
        }
        let cols = p.term.cols();
        let rows = p.term.rows();
        let inner = content_rect(rect, self.pad_px());
        let col = (((px - inner.x as f64).max(0.0) as usize) / cw).min(cols.saturating_sub(1));
        let row = (((py - inner.y as f64).max(0.0) as usize) / ch).min(rows.saturating_sub(1));
        let sb = p.term.scrollback.len() as isize;
        let line = (sb - p.scroll_offset as isize + row as isize).max(0) as usize;
        Some((line, col))
    }

    fn pane_at(&self, px: f64, py: f64) -> Option<u64> {
        for (id, r) in self.pane_rects.iter() {
            if r.contains(px, py) {
                return Some(*id);
            }
        }
        None
    }

    fn set_clipboard(&mut self, data: Vec<u8>) {
        self.clipboard_data = data;
        self.clipboard_dirty = true;
        self.sync_clipboard_owner();
    }

    fn sync_clipboard_owner(&mut self) {
        if !self.clipboard_dirty || self.serial == 0 {
            return;
        }
        let (Some(dd), Some(dm)) = (self.data_device.clone(), self.ddm.clone()) else { return };
        if let Some(old) = self.source.take() {
            old.destroy();
        }
        let src = dm.create_data_source(&self.qh, ());
        src.offer("text/plain;charset=utf-8".into());
        src.offer("text/plain".into());
        src.offer("UTF8_STRING".into());
        src.offer("TEXT".into());
        dd.set_selection(Some(&src), self.serial);
        self.source = Some(src);
        self.clipboard_dirty = false;
    }

    fn copy_selection(&mut self) {
        let Some(p) = self.focus_pane() else { return };
        let Some(sel) = p.selection else { return };
        let text = p.term.selection_text(sel.start, sel.end);
        if !text.is_empty() {
            self.set_clipboard(text.into_bytes());
        }
    }

    fn pick_mime(mimes: &[String]) -> Option<String> {
        for pref in ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "TEXT", "STRING"] {
            if mimes.iter().any(|m| m == pref) {
                return Some(pref.to_string());
            }
        }
        mimes.iter().find(|m| m.starts_with("text/plain")).cloned().or_else(|| mimes.first().cloned())
    }

    fn paste_clipboard(&mut self) {
        // If we own the selection, serve it from memory: a Wayland round-trip would
        // deadlock because our own event loop would need to answer the send request.
        if self.source.is_some() {
            let text = String::from_utf8_lossy(&self.clipboard_data).replace('\0', "");
            if !text.is_empty() {
                if let Some(p) = self.focus_pane_mut() {
                    p.write_paste(&text);
                }
                self.needs_render = true;
            }
            return;
        }
        let Some(offer) = self.clipboard_offer.clone() else { return };
        let Some(mime) = Self::pick_mime(&self.offer_mimes) else { return };
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return;
        }
        let rfile = unsafe { File::from_raw_fd(fds[0]) };
        let wfile = unsafe { File::from_raw_fd(fds[1]) };
        offer.receive(mime, wfile.as_fd());
        drop(wfile);
        let _ = self.conn.flush();
        let mut buf = Vec::new();
        let _ = rfile.take(1024 * 1024 + 1).read_to_end(&mut buf);
        if buf.len() > 1024 * 1024 {
            buf.truncate(1024 * 1024);
        }
        let text = String::from_utf8_lossy(&buf).replace('\0', "");
        if !text.is_empty() {
            if let Some(p) = self.focus_pane_mut() {
                p.write_paste(&text);
            }
            self.needs_render = true;
        }
    }

    fn after_pane_feed(&mut self, id: u64) {
        let mut clip_set = None;
        let mut clip_query = false;
        let mut title_changed = false;
        if let Some(p) = self.panes.get_mut(&id) {
            p.drain_replies();
            clip_set = p.term.clipboard_set.take();
            if p.term.clipboard_query {
                p.term.clipboard_query = false;
                clip_query = true;
            }
            let t = p.term.title.clone();
            if !t.is_empty() && t != p.title {
                p.title = t;
                title_changed = true;
            }
        }
        if let Some(data) = clip_set {
            self.set_clipboard(data);
        }
        if clip_query {
            let b64 = crate::term::base64_encode(&self.clipboard_data);
            let reply = format!("\x1b]52;c;{}\x07", b64);
            if let Some(p) = self.panes.get_mut(&id) {
                p.queue_write(reply.as_bytes());
            }
        }
        if title_changed || self.panes.contains_key(&id) {
            self.needs_render = true;
        }
    }

    fn read_pane(&mut self, id: u64) {
        let mut buf = [0u8; 65536];
        let mut dead = false;
        for _ in 0..16 {
            let res = match self.panes.get_mut(&id) {
                Some(p) => p.pty.read(&mut buf),
                None => return,
            };
            match res {
                Ok(0) => {
                    if self.panes.get(&id).map(|p| p.pty.dead).unwrap_or(false) {
                        dead = true;
                    }
                    break;
                }
                Ok(n) => {
                    if let Some(p) = self.panes.get_mut(&id) {
                        p.feed(&buf[..n]);
                    }
                    self.needs_render = true;
                }
                Err(_) => break,
            }
        }
        self.after_pane_feed(id);
        if dead {
            self.close_pane(id);
        }
    }

    fn tick(&mut self) {
        let now = now_ms(self.start);
        if self.focused && now >= self.blink_at {
            self.cursor_on = !self.cursor_on;
            self.blink_at = now + 530;
            self.needs_render = true;
        }
        if let Some(mut h) = self.held.take() {
            if h.next <= now {
                let modes = match self.focus_pane() {
                    Some(p) => KeyModes {
                        app_cursor: p.term.app_cursor,
                        newline_mode: false,
                    },
                    None => KeyModes { app_cursor: false, newline_mode: false },
                };
                let bytes = input::encode_key(&h.ev, modes);
                if let Some(p) = self.focus_pane_mut() {
                    p.queue_write(&bytes);
                }
                let interval = (1000 / self.kb.rate.max(1) as u64).max(10);
                h.next = now + interval;
            }
            self.held = Some(h);
        }
    }

    fn next_deadline(&self) -> Option<u64> {
        let mut d: Option<u64> = None;
        if self.focused {
            d = Some(self.blink_at);
        }
        if let Some(h) = &self.held {
            d = Some(d.map(|x| x.min(h.next)).unwrap_or(h.next));
        }
        d
    }

    // ---- mouse reporting ----

    fn mouse_code_for_button(button: u32) -> Option<u32> {
        match button {
            272 => Some(0),
            274 => Some(1),
            273 => Some(2),
            275 => Some(8),
            276 => Some(9),
            _ => None,
        }
    }

    fn mouse_modifiers(&self) -> u32 {
        let mut m = 0;
        if self.kb.mod_active("Shift") {
            m |= 4;
        }
        if self.kb.mod_active("Alt") || self.kb.mod_active("Mod1") {
            m |= 8;
        }
        if self.kb.mod_active("Control") {
            m |= 16;
        }
        m
    }

    fn mouse_cell(&self, id: u64, px: f64, py: f64) -> Option<(usize, usize)> {
        let rect = *self.pane_rects.get(&id)?;
        let inner = self.inner_rect(rect);
        let (cw, ch) = (self.renderer.cell_w(), self.renderer.cell_h());
        if cw == 0 || ch == 0 {
            return None;
        }
        let p = self.panes.get(&id)?;
        let col = (((px - inner.x as f64).max(0.0) as usize) / cw + 1).min(p.term.cols());
        let row = (((py - inner.y as f64).max(0.0) as usize) / ch + 1).min(p.term.rows());
        Some((col, row))
    }

    /// Send a button/wheel event to the PTY (code already includes modifier bits).
    fn mouse_report(&mut self, id: u64, code: u32, release: bool) {
        let Some((col, row)) = self.mouse_cell(id, self.pointer_pos.0, self.pointer_pos.1) else { return };
        let Some(p) = self.panes.get_mut(&id) else { return };
        let seq = if p.term.mouse_sgr {
            input::encode_mouse_sgr(code, col, row, release)
        } else {
            match input::encode_mouse_legacy(code, col, row, release) {
                Some(v) => v,
                None => return,
            }
        };
        p.queue_write(&seq);
    }

    fn mouse_motion_report(&mut self, px: f64, py: f64) {
        let Some(id) = self.pane_at(px, py) else {
            self.last_mouse_cell = None;
            return;
        };
        let shift = self.kb.mod_active("Shift");
        let (tracking, any, btn_motion) = match self.panes.get(&id) {
            Some(p) => (p.term.mouse_tracking(), p.term.mouse_any_motion(), p.term.mouse_button_motion()),
            None => return,
        };
        if !tracking || shift {
            self.last_mouse_cell = None;
            return;
        }
        let held = self.mouse_pressed_code;
        if !(any || (btn_motion && held.is_some())) {
            self.last_mouse_cell = None;
            return;
        }
        let Some((col, row)) = self.mouse_cell(id, px, py) else { return };
        if self.last_mouse_cell == Some((id, col, row)) {
            return;
        }
        self.last_mouse_cell = Some((id, col, row));
        let base = match held {
            Some(code) => 32 + (code & 3),
            None => 35,
        };
        let code = base | self.mouse_modifiers();
        let Some(p) = self.panes.get_mut(&id) else { return };
        let seq = if p.term.mouse_sgr {
            input::encode_mouse_sgr(code, col, row, false)
        } else {
            match input::encode_mouse_legacy(code, col, row, false) {
                Some(v) => v,
                None => return,
            }
        };
        p.queue_write(&seq);
    }

    fn handle_wheel(&mut self, value: f64) {
        if value == 0.0 {
            return;
        }
        let (px, py) = self.pointer_pos;
        let id = self.pane_at(px, py).unwrap_or_else(|| self.focus_id());
        let Some(p) = self.panes.get(&id) else { return };
        let tracking = p.term.mouse_tracking();
        let alt = p.term.alt_active;
        let app_cursor = p.term.app_cursor;
        let shift = self.kb.mod_active("Shift");
        let steps = if value.abs() >= 1.0 { (value.abs() / 10.0).round().max(1.0) as i32 } else { 1 };
        if tracking && !shift {
            let code = (if value > 0.0 { 65 } else { 64 }) | self.mouse_modifiers();
            self.mouse_report(id, code, false);
            self.last_mouse_cell = None;
            return;
        }
        if alt {
            let keysym = if value > 0.0 { KEY_Down } else { KEY_Up };
            let ev = KeyEvent { keysym, utf8: String::new(), ctrl: false, alt: false, shift: false };
            let bytes = input::encode_key(&ev, KeyModes { app_cursor, newline_mode: false });
            if let Some(p) = self.panes.get_mut(&id) {
                for _ in 0..steps {
                    p.queue_write(&bytes);
                }
            }
            return;
        }
        if value > 0.0 {
            self.zoom_pane_scroll(id, -steps * 3);
        } else {
            self.zoom_pane_scroll(id, steps * 3);
        }
    }

    // ---- primary selection ----

    fn set_primary(&mut self, data: Vec<u8>) {
        self.primary_data = data;
        self.primary_dirty = true;
        self.sync_primary_owner();
    }

    fn sync_primary_owner(&mut self) {
        if !self.primary_dirty || self.serial == 0 {
            return;
        }
        let (Some(dev), Some(mgr)) = (self.primary_device.clone(), self.psdm.clone()) else { return };
        if let Some(old) = self.primary_source.take() {
            old.destroy();
        }
        let src = mgr.create_source(&self.qh, ());
        src.offer("text/plain;charset=utf-8".into());
        src.offer("text/plain".into());
        src.offer("UTF8_STRING".into());
        src.offer("TEXT".into());
        dev.set_selection(Some(&src), self.serial);
        self.primary_source = Some(src);
        self.primary_dirty = false;
    }

    fn update_primary_from_selection(&mut self) {
        let Some(p) = self.focus_pane() else { return };
        let Some(sel) = p.selection else { return };
        if sel.start == sel.end {
            return;
        }
        let text = p.term.selection_text(sel.start, sel.end);
        if !text.is_empty() {
            self.set_primary(text.into_bytes());
        }
    }

    fn paste_primary(&mut self) {
        if self.primary_source.is_some() {
            let text = String::from_utf8_lossy(&self.primary_data).replace('\0', "");
            if !text.is_empty() {
                if let Some(p) = self.focus_pane_mut() {
                    p.write_paste(&text);
                }
                self.needs_render = true;
            }
            return;
        }
        let Some(offer) = self.primary_offer.clone() else { return };
        let Some(mime) = Self::pick_mime(&self.primary_mimes) else { return };
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return;
        }
        let rfile = unsafe { File::from_raw_fd(fds[0]) };
        let wfile = unsafe { File::from_raw_fd(fds[1]) };
        offer.receive(mime, wfile.as_fd());
        drop(wfile);
        let _ = self.conn.flush();
        let mut buf = Vec::new();
        let _ = rfile.take(1024 * 1024 + 1).read_to_end(&mut buf);
        if buf.len() > 1024 * 1024 {
            buf.truncate(1024 * 1024);
        }
        let text = String::from_utf8_lossy(&buf).replace('\0', "");
        if !text.is_empty() {
            if let Some(p) = self.focus_pane_mut() {
                p.write_paste(&text);
            }
            self.needs_render = true;
        }
    }

    // ---- cursor shape / CSD edges ----

    fn edge_hit(&self, px: f64, py: f64) -> Option<EdgeHit> {
        if self.decor_configured && self.decor_server_side {
            return None;
        }
        let (bw, bh) = self.buf_size();
        let (bw, bh) = (bw as f64, bh as f64);
        if bw <= 0.0 || bh <= 0.0 || px < 0.0 || py < 0.0 || px >= bw || py >= bh {
            return None;
        }
        let t = self.px(6).max(4) as f64;
        let left = px < t;
        let right = px >= bw - t;
        let top = py < t;
        let bottom = py >= bh - t;
        if left || right || top || bottom {
            Some(EdgeHit { left, right, top, bottom })
        } else {
            None
        }
    }

    fn update_cursor_shape(&mut self) {
        if self.cursor_dev.is_none() {
            return;
        }
        use wp_cursor_shape_device_v1::Shape;
        let (px, py) = self.pointer_pos;
        let shape = if px < 0.0 || py < 0.0 {
            Shape::Default
        } else if let Some(e) = self.edge_hit(px, py) {
            edge_shape(e)
        } else if self.tab_bar_h > 0 && (py as i32) < self.tab_bar_h {
            let (hits, plus) = self.tab_layout();
            let mut sh = Shape::Default;
            for h in hits {
                if h.close.contains(px, py) {
                    sh = Shape::Pointer;
                }
            }
            if plus.contains(px, py) {
                sh = Shape::Pointer;
            }
            sh
        } else if let Some(id) = self.pane_at(px, py) {
            let tracking = self.panes.get(&id).map(|p| p.term.mouse_tracking()).unwrap_or(false);
            if tracking && !self.kb.mod_active("Shift") {
                Shape::Default
            } else {
                Shape::Text
            }
        } else {
            Shape::Default
        };
        if self.current_cursor_shape != Some(shape) {
            if let Some(dev) = &self.cursor_dev {
                dev.set_shape(self.pointer_enter_serial, shape);
                self.current_cursor_shape = Some(shape);
            }
        }
    }

    fn pointer_button(&mut self, button: u32, pressed: bool, serial: u32) {
        self.serial = serial;
        self.sync_clipboard_owner();
        self.sync_primary_owner();
        let (px, py) = self.pointer_pos;
        if pressed && button == 272 {
            if let Some(e) = self.edge_hit(px, py) {
                if let (Some(seat), Some(edge)) = (self.seat.clone(), edge_to_xdg(e)) {
                    self.toplevel.resize(&seat, serial, edge);
                    return;
                }
            }
        }
        if pressed {
            if self.tab_bar_h > 0 && (py as i32) < self.tab_bar_h {
                let (hits, plus) = self.tab_layout();
                for h in hits {
                    if h.close.contains(px, py) || (button == 274 && h.tab.contains(px, py)) {
                        self.close_tab(h.idx);
                        return;
                    }
                    if h.tab.contains(px, py) {
                        if button == 272 && self.active_tab != h.idx {
                            self.active_tab = h.idx;
                            self.cursor_on = true;
                            self.blink_at = now_ms(self.start) + 530;
                            self.relayout();
                        }
                        return;
                    }
                }
                if plus.contains(px, py) {
                    if button == 272 {
                        self.new_tab();
                    }
                    return;
                }
                // Empty tab strip area: start a window move (CSD).
                if button == 272 {
                    if let Some(seat) = self.seat.clone() {
                        self.toplevel._move(&seat, serial);
                    }
                }
                return;
            }
            let Some(id) = self.pane_at(px, py) else {
                self.pointer_down = false;
                return;
            };
            if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                if tab.focus != id {
                    tab.focus = id;
                    self.cursor_on = true;
                    self.blink_at = now_ms(self.start) + 530;
                    self.needs_render = true;
                }
            }
            let shift = self.kb.mod_active("Shift");
            let tracking = self.panes.get(&id).map(|p| p.term.mouse_tracking()).unwrap_or(false);
            if tracking && !shift {
                if let Some(code) = Self::mouse_code_for_button(button) {
                    let mods = self.mouse_modifiers();
                    self.mouse_pressed_code = Some(code);
                    self.last_mouse_cell = None;
                    self.mouse_report(id, code + mods, false);
                    self.cursor_on = true;
                    self.blink_at = now_ms(self.start) + 530;
                    self.needs_render = true;
                    return;
                }
            }
            if button == 274 {
                if !(tracking && !shift) {
                    self.paste_primary();
                }
                return;
            }
            if button != 272 {
                return;
            }
            self.pointer_down = true;
            let Some((line, col)) = self.pixel_to_cell(id, px, py) else { return };
            self.pointer_pane = id;
            let now = Instant::now();
            let count = match self.last_click {
                Some((t, b, l, c))
                    if b == button && l == line && c == col && now.duration_since(t) < Duration::from_millis(400) =>
                {
                    (self.click_count + 1).min(3)
                }
                _ => 1,
            };
            self.last_click = Some((now, button, line, col));
            self.click_count = count;
            if let Some(p) = self.panes.get_mut(&id) {
                match count {
                    2 => {
                        if let Some((a, b)) = p.word_at(line, col) {
                            p.selection = Some(Selection::ordered(a, b));
                        }
                        p.selecting = false;
                    }
                    3 => {
                        if let Some((a, b)) = p.line_at(line) {
                            p.selection = Some(Selection::ordered(a, b));
                        }
                        p.selecting = false;
                    }
                    _ => {
                        let pos = (line, col);
                        p.selection = Some(Selection::ordered(pos, pos));
                        p.sel_anchor = pos;
                        p.selecting = true;
                    }
                }
            }
            if count >= 2 {
                self.update_primary_from_selection();
            }
            self.needs_render = true;
        } else {
            let shift = self.kb.mod_active("Shift");
            if let Some(pc) = self.mouse_pressed_code.take() {
                let id = self.pane_at(px, py).unwrap_or(self.pointer_pane);
                let tracking = self.panes.get(&id).map(|p| p.term.mouse_tracking()).unwrap_or(false);
                if tracking && !shift {
                    let mods = self.mouse_modifiers();
                    self.mouse_report(id, pc + mods, true);
                    self.last_mouse_cell = None;
                    self.needs_render = true;
                    return;
                }
            }
            if button != 272 {
                return;
            }
            self.pointer_down = false;
            let id = self.pointer_pane;
            let mut completed = false;
            if let Some(p) = self.panes.get_mut(&id) {
                if p.selecting {
                    p.selecting = false;
                    if let Some(sel) = p.selection {
                        if sel.start == sel.end {
                            p.selection = None;
                        } else {
                            completed = true;
                        }
                    }
                    self.needs_render = true;
                }
            }
            if completed {
                self.update_primary_from_selection();
            }
        }
    }
}

#[derive(Clone, Copy)]
struct EdgeHit {
    left: bool,
    right: bool,
    top: bool,
    bottom: bool,
}

fn edge_shape(e: EdgeHit) -> wp_cursor_shape_device_v1::Shape {
    use wp_cursor_shape_device_v1::Shape;
    match (e.left || e.right, e.top || e.bottom) {
        (true, true) => {
            if (e.left && e.top) || (e.right && e.bottom) {
                Shape::NwseResize
            } else {
                Shape::NeswResize
            }
        }
        (true, false) => Shape::EwResize,
        (false, true) => Shape::NsResize,
        _ => Shape::Default,
    }
}

fn edge_to_xdg(e: EdgeHit) -> Option<xdg_toplevel::ResizeEdge> {
    use xdg_toplevel::ResizeEdge as E;
    match (e.left, e.right, e.top, e.bottom) {
        (true, _, true, _) => Some(E::TopLeft),
        (true, _, _, true) => Some(E::BottomLeft),
        (_, true, true, _) => Some(E::TopRight),
        (_, true, _, true) => Some(E::BottomRight),
        (true, _, _, _) => Some(E::Left),
        (_, true, _, _) => Some(E::Right),
        (_, _, true, _) => Some(E::Top),
        (_, _, _, true) => Some(E::Bottom),
        _ => None,
    }
}

fn is_char_key(ev: &KeyEvent, c: char) -> bool {
    ev.keysym == c as u32 || ev.keysym == c.to_ascii_uppercase() as u32
}

fn arm_timer(fd: RawFd, ms: u64) {
    let ms = ms.max(1);
    let its = libc::itimerspec {
        it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
        it_value: libc::timespec { tv_sec: (ms / 1000) as _, tv_nsec: ((ms % 1000) * 1_000_000) as _ },
    };
    unsafe {
        libc::timerfd_settime(fd, 0, &its, ptr::null_mut());
    }
}

fn disarm_timer(fd: RawFd) {
    let its = libc::itimerspec {
        it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
        it_value: libc::timespec { tv_sec: 0, tv_nsec: 0 },
    };
    unsafe {
        libc::timerfd_settime(fd, 0, &its, ptr::null_mut());
    }
}

pub fn run() -> io::Result<()> {
    let cfg = Config::from_env();
    let mut renderer = Renderer::new(cfg.font_px, cfg.alpha, !cfg.light)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no usable monospace font found"))?;
    let init_scale = cfg.force_scale.unwrap_or(1.0);
    if (init_scale - 1.0).abs() > 0.001 {
        renderer.set_px(cfg.font_px, init_scale);
    }

    let conn = Connection::connect_to_env().map_err(|e| io::Error::new(io::ErrorKind::Other, format!("wayland connect: {}", e)))?;
    let (globals, mut event_queue) = registry_queue_init::<App>(&conn)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("wayland registry: {}", e)))?;
    let qh: QueueHandle<App> = event_queue.handle();

    let compositor: wl_compositor::WlCompositor = globals
        .bind(&qh, 1..=6, ())
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("wl_compositor: {}", e)))?;
    let shm: wl_shm::WlShm = globals
        .bind(&qh, 1..=2, ())
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("wl_shm: {}", e)))?;
    let wm_base: xdg_wm_base::XdgWmBase = globals
        .bind(&qh, 1..=6, ())
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("xdg_wm_base: {}", e)))?;

    let globals_list = globals.contents().clone_list();
    let seat: Option<wl_seat::WlSeat> = globals_list
        .iter()
        .find(|g| g.interface == "wl_seat")
        .and_then(|_g| globals.bind::<wl_seat::WlSeat, _, _>(&qh, 1..=5, ()).ok());
    let ddm: Option<wl_data_device_manager::WlDataDeviceManager> = globals.bind(&qh, 1..=3, ()).ok();
    let data_device = match (&ddm, &seat) {
        (Some(dm), Some(s)) => Some(dm.get_data_device(s, &qh, ())),
        _ => None,
    };
    let deco_mgr: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    let viewporter: Option<wp_viewporter::WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
    let frac_mgr: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    let cursor_mgr: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1> = globals.bind(&qh, 1..=2, ()).ok();
    let psdm: Option<zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    let primary_device = match (&psdm, &seat) {
        (Some(m), Some(s)) => Some(m.get_device(s, &qh, ())),
        _ => None,
    };
    let _output: Option<wl_output::WlOutput> = globals_list
        .iter()
        .find(|g| g.interface == "wl_output")
        .and_then(|_| globals.bind::<wl_output::WlOutput, _, _>(&qh, 1..=4, ()).ok());

    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_title("wisp".into());
    toplevel.set_app_id("wisp".into());
    let decoration = deco_mgr.as_ref().map(|m| {
        let d = m.get_toplevel_decoration(&toplevel, &qh, ());
        d.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        d
    });
    let viewport = viewporter.as_ref().map(|v| v.get_viewport(&surface, &qh, ()));
    let frac_scale_obj = frac_mgr.as_ref().map(|m| m.get_fractional_scale(&surface, &qh, ()));
    let use_viewport_scale = frac_scale_obj.is_some();
    let viewport = if use_viewport_scale { viewport } else { None };
    if let Some(vp) = &viewport {
        vp.set_destination(cfg.init_w, cfg.init_h);
    }
    surface.commit();

    let (cw, ch) = (renderer.cell_w(), renderer.cell_h());
    let base_tab_h = (ch as i32 + (8.0 * init_scale).round() as i32).max((20.0 * init_scale).round() as i32);
    let init_pad = (cfg.padding as f32 * init_scale).round() as i32;
    let cols = (((cfg.init_w as f32 * init_scale).round() as i32 - 2 * init_pad).max(1) as usize / cw.max(1)).max(1);
    let rows = ((((cfg.init_h as f32 * init_scale).round() as i32 - base_tab_h - 2 * init_pad).max(1) as usize) / ch.max(1)).max(1);
    let first = Pane::new(cols, rows, cw as u16, ch as u16, &cfg)?;
    let first_id = 1u64;

    pty::install_sigchld();
    let timerfd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC) };
    if timerfd < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut panes = HashMap::new();
    panes.insert(first_id, first);
    let start = Instant::now();
    let mut app = App {
        conn: conn.clone(),
        qh,
        _compositor: compositor,
        shm,
        surface,
        _xdg_surface: xdg_surface,
        toplevel,
        _decoration: decoration,
        decor_server_side: false,
        decor_configured: false,
        width: cfg.init_w,
        height: cfg.init_h,
        scale: init_scale,
        configured: false,
        pending_size: None,
        buffer: None,
        needs_render: true,
        running: true,
        seat,
        keyboard: None,
        pointer: None,
        kb: Keyboard::new(),
        focused: false,
        pointer_pos: (0.0, 0.0),
        pointer_down: false,
        pointer_pane: 0,
        serial: 0,
        last_click: None,
        click_count: 0,
        ddm,
        data_device,
        clipboard_offer: None,
        offer_mimes: Vec::new(),
        source: None,
        clipboard_data: Vec::new(),
        clipboard_dirty: false,
        psdm,
        primary_device,
        primary_offer: None,
        primary_mimes: Vec::new(),
        primary_source: None,
        primary_data: Vec::new(),
        primary_dirty: false,
        _frac_scale_obj: frac_scale_obj,
        force_scale: cfg.force_scale,
        use_viewport_scale,
        viewport,
        _output,
        output_scale: 1,
        entered_outputs: Vec::new(),
        cursor_mgr,
        cursor_dev: None,
        pointer_enter_serial: 0,
        current_cursor_shape: None,
        mouse_pressed_code: None,
        last_mouse_cell: None,
        timerfd,
        start,
        blink_at: 530,
        cursor_on: true,
        held: None,
        renderer,
        panes,
        tabs: vec![Tab { root: Node::Leaf(first_id), focus: first_id }],
        active_tab: 0,
        next_pane_id: first_id + 1,
        pane_rects: HashMap::new(),
        tab_bar_h: base_tab_h,
        base_tab_h,
        last_title: String::new(),
        cfg,
    };

    loop {
        event_queue
            .dispatch_pending(&mut app)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("wayland dispatch: {:?}", e)))?;

        app.sync_clipboard_owner();
        app.sync_primary_owner();
        for p in app.panes.values_mut() {
            p.flush_out();
        }
        if app.needs_render || app.panes.values().any(|p| p.dirty) {
            app.draw();
            for p in app.panes.values_mut() {
                p.dirty = false;
            }
        }
        if !app.running {
            break;
        }
        event_queue
            .flush()
            .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("wayland flush: {:?}", e)))?;

        // About to sleep: release idle heap and font file pages from RSS.
        unsafe {
            libc::malloc_trim(0);
        }
        app.renderer.drop_font_pages();

        let guard = match event_queue.prepare_read() {
            Some(g) => g,
            None => continue,
        };
        let wl_fd = guard.connection_fd().as_raw_fd();
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(2 + app.panes.len());
        fds.push(libc::pollfd { fd: wl_fd, events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: app.timerfd, events: libc::POLLIN, revents: 0 });
        let mut ids: Vec<u64> = Vec::with_capacity(app.panes.len());
        for (id, p) in app.panes.iter() {
            ids.push(*id);
            fds.push(libc::pollfd {
                fd: p.pty.master,
                events: libc::POLLIN | if p.out.is_empty() { 0 } else { libc::POLLOUT },
                revents: 0,
            });
        }
        let now = now_ms(app.start);
        let timeout = match app.next_deadline() {
            Some(d) => d.saturating_sub(now).min(60000) as i32,
            None => -1,
        };
        if timeout >= 0 {
            arm_timer(app.timerfd, timeout.max(1) as u64);
        } else {
            disarm_timer(app.timerfd);
        }
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                drop(guard);
            } else {
                return Err(e);
            }
        } else {
            if fds[0].revents != 0 {
                let _ = guard.read();
            } else {
                drop(guard);
            }
            if fds[1].revents & libc::POLLIN != 0 {
                let mut b = [0u8; 8];
                unsafe {
                    libc::read(app.timerfd, b.as_mut_ptr() as *mut _, 8);
                }
                app.tick();
            }
            for (i, id) in ids.iter().enumerate() {
                let re = fds.get(i + 2).map(|f| f.revents).unwrap_or(0);
                if re & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                    app.read_pane(*id);
                }
                if re & libc::POLLOUT != 0 {
                    if let Some(p) = app.panes.get_mut(id) {
                        p.flush_out();
                    }
                }
            }
        }

        // Reap children.
        for pid in pty::reap_children() {
            let dead: Vec<u64> = app.panes.iter().filter(|(_, p)| p.pty.pid == pid).map(|(id, _)| *id).collect();
            for id in dead {
                app.close_pane(id);
            }
        }
    }
    disarm_timer(app.timerfd);
    unsafe {
        libc::close(app.timerfd);
    }
    Ok(())
}

// ---- Dispatch implementations ----

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(_state: &mut Self, _registry: &wl_registry::WlRegistry, _event: wl_registry::Event, _data: &GlobalListContents, _conn: &Connection, _qh: &QueueHandle<Self>) {}
}

impl Dispatch<wl_surface::WlSurface, ()> for App {
    fn event(state: &mut Self, _surface: &wl_surface::WlSurface, event: wl_surface::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            wl_surface::Event::Enter { output } => {
                let id = output.id();
                if !state.entered_outputs.contains(&id) {
                    state.entered_outputs.push(id);
                }
                state.update_scale_from_outputs();
            }
            wl_surface::Event::Leave { output } => {
                let id = output.id();
                state.entered_outputs.retain(|x| *x != id);
                state.update_scale_from_outputs();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for App {
    fn event(state: &mut Self, _output: &wl_output::WlOutput, event: wl_output::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let wl_output::Event::Scale { factor } = event {
            state.output_scale = factor.max(1);
            state.update_scale_from_outputs();
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for App {
    fn event(state: &mut Self, _fs: &wp_fractional_scale_v1::WpFractionalScaleV1, event: wp_fractional_scale_v1::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            if state.use_viewport_scale {
                state.set_scale(scale as f32 / 120.0);
            }
        }
    }
}

impl Dispatch<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, ()> for App {
    fn event(state: &mut Self, _dev: &zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, event: zwp_primary_selection_device_v1::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            zwp_primary_selection_device_v1::Event::DataOffer { offer } => {
                state.primary_offer = Some(offer);
                state.primary_mimes.clear();
            }
            zwp_primary_selection_device_v1::Event::Selection { id } => {
                if id.is_none() {
                    state.primary_mimes.clear();
                }
                state.primary_offer = id;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(App, zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, [
        0 => (zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, ()),
    ]);
}

impl Dispatch<zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, ()> for App {
    fn event(state: &mut Self, _offer: &zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, event: zwp_primary_selection_offer_v1::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let zwp_primary_selection_offer_v1::Event::Offer { mime_type } = event {
            state.primary_mimes.push(mime_type);
        }
    }
}

impl Dispatch<zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1, ()> for App {
    fn event(state: &mut Self, src: &zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1, event: zwp_primary_selection_source_v1::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            zwp_primary_selection_source_v1::Event::Send { fd, .. } => {
                if state.primary_source.as_ref().map(|s| s.id() == src.id()).unwrap_or(false) {
                    let mut f = File::from(fd);
                    let _ = f.write_all(&state.primary_data);
                }
            }
            zwp_primary_selection_source_v1::Event::Cancelled => {
                if state.primary_source.as_ref().map(|s| s.id() == src.id()).unwrap_or(false) {
                    if let Some(s) = state.primary_source.take() {
                        s.destroy();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for App {
    fn event(state: &mut Self, buffer: &wl_buffer::WlBuffer, event: wl_buffer::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = event {
            if let Some(buf) = state.buffer.as_mut() {
                if buf.buffer.id() == buffer.id() {
                    buf.busy = false;
                    state.needs_render = true;
                }
            }
        }
    }
}

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(App: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(App: ignore wp_viewporter::WpViewporter);
delegate_noop!(App: ignore wp_viewport::WpViewport);
delegate_noop!(App: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(App: ignore wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(App: ignore wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);
delegate_noop!(App: ignore zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1);

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for App {
    fn event(_state: &mut Self, wm_base: &xdg_wm_base::XdgWmBase, event: xdg_wm_base::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for App {
    fn event(state: &mut Self, xdg_surface: &xdg_surface::XdgSurface, event: xdg_surface::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            state.on_configure();
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for App {
    fn event(state: &mut Self, _toplevel: &xdg_toplevel::XdgToplevel, event: xdg_toplevel::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                state.pending_size = if width > 0 && height > 0 { Some((width, height)) } else { None };
            }
            xdg_toplevel::Event::Close => {
                state.running = false;
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, ()> for App {
    fn event(state: &mut Self, _deco: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, event: zxdg_toplevel_decoration_v1::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            if let WEnum::Value(m) = mode {
                state.decor_configured = true;
                state.decor_server_side = m == zxdg_toplevel_decoration_v1::Mode::ServerSide;
                state.relayout();
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for App {
    fn event(state: &mut Self, seat: &wl_seat::WlSeat, event: wl_seat::Event, _data: &(), _conn: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event {
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                let ptr = seat.get_pointer(qh, ());
                if let Some(mgr) = state.cursor_mgr.clone() {
                    state.cursor_dev = Some(mgr.get_pointer(&ptr, qh, ()));
                }
                state.pointer = Some(ptr);
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for App {
    fn event(state: &mut Self, _kb: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, .. } => {
                if let WEnum::Value(f) = format {
                    let code = match f {
                        wl_keyboard::KeymapFormat::XkbV1 => 1,
                        _ => 0,
                    };
                    state.kb.set_keymap(fd, code);
                }
            }
            wl_keyboard::Event::Enter { serial, .. } => {
                state.serial = serial;
                state.focused = true;
                state.cursor_on = true;
                state.blink_at = now_ms(state.start) + 530;
                state.needs_render = true;
            }
            wl_keyboard::Event::Leave { .. } => {
                state.focused = false;
                state.held = None;
                state.cursor_on = true;
                state.needs_render = true;
            }
            wl_keyboard::Event::Key { serial, key, state: key_state, .. } => {
                state.serial = serial;
                if let WEnum::Value(ks) = key_state {
                    match ks {
                        wl_keyboard::KeyState::Pressed => state.handle_key_pressed(key),
                        wl_keyboard::KeyState::Released => state.handle_key_released(key),
                        _ => {}
                    }
                }
            }
            wl_keyboard::Event::Modifiers { mods_depressed, mods_latched, mods_locked, group, .. } => {
                state.kb.update_mods(mods_depressed, mods_latched, mods_locked, group);
                state.update_cursor_shape();
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                state.kb.rate = rate;
                state.kb.delay = delay;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for App {
    fn event(state: &mut Self, _pointer: &wl_pointer::WlPointer, event: wl_pointer::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            wl_pointer::Event::Enter { serial, surface_x, surface_y, .. } => {
                state.serial = serial;
                state.pointer_enter_serial = serial;
                state.current_cursor_shape = None;
                let s = state.scale as f64;
                state.pointer_pos = (surface_x * s, surface_y * s);
                state.last_mouse_cell = None;
                state.sync_clipboard_owner();
                state.sync_primary_owner();
                state.update_cursor_shape();
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_pos = (-1.0, -1.0);
                state.pointer_down = false;
                state.mouse_pressed_code = None;
                state.last_mouse_cell = None;
                if let Some(p) = state.panes.get_mut(&state.pointer_pane) {
                    p.selecting = false;
                }
            }
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                let s = state.scale as f64;
                let (px, py) = (surface_x * s, surface_y * s);
                state.pointer_pos = (px, py);
                if state.pointer_down {
                    let id = state.pointer_pane;
                    if state.panes.get(&id).map(|p| p.selecting).unwrap_or(false) {
                        if let Some(pos) = state.pixel_to_cell(id, px, py) {
                            if let Some(p) = state.panes.get_mut(&id) {
                                let anchor = p.sel_anchor;
                                p.selection = Some(Selection::ordered(anchor, pos));
                            }
                            state.needs_render = true;
                        }
                    }
                } else {
                    state.mouse_motion_report(px, py);
                }
                state.update_cursor_shape();
            }
            wl_pointer::Event::Button { serial, button, state: bs, .. } => {
                if let WEnum::Value(b) = bs {
                    let pressed = b == wl_pointer::ButtonState::Pressed;
                    state.pointer_button(button, pressed, serial);
                    state.update_cursor_shape();
                }
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                if let WEnum::Value(a) = axis {
                    if a == wl_pointer::Axis::VerticalScroll {
                        state.handle_wheel(value);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for App {
    fn event(state: &mut Self, _dev: &wl_data_device::WlDataDevice, event: wl_data_device::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                state.clipboard_offer = Some(id);
                state.offer_mimes.clear();
            }
            wl_data_device::Event::Selection { id } => {
                if id.is_none() {
                    state.offer_mimes.clear();
                }
                state.clipboard_offer = id;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(App, wl_data_device::WlDataDevice, [
        0 => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for App {
    fn event(state: &mut Self, _offer: &wl_data_offer::WlDataOffer, event: wl_data_offer::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            state.offer_mimes.push(mime_type);
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for App {
    fn event(state: &mut Self, src: &wl_data_source::WlDataSource, event: wl_data_source::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            wl_data_source::Event::Send { fd, .. } => {
                let mut f = File::from(fd);
                let _ = f.write_all(&state.clipboard_data);
            }
            wl_data_source::Event::Cancelled => {
                if state.source.as_ref().map(|s| s.id() == src.id()).unwrap_or(false) {
                    if let Some(s) = state.source.take() {
                        s.destroy();
                    }
                }
            }
            _ => {}
        }
    }
}
