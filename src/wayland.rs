//! Wayland client layer: window, buffers, input, tabs/splits, clipboard, event loop.

use crate::config::{Config, Scheme, ThemePref, expand_tilde, parse_color};
use crate::input::{self, KeyEvent, KeyModes, Keyboard};
use crate::pty::{self, Pty};
use crate::render::{self, Rect, Renderer, Selection, View};
use crate::smart::{self, TokenKind};
use crate::syscolor::{self, ColorScheme};
use crate::term::{Terminal, A_BLINK};
use crate::tree::{Axis, DropZone, Node, adjust_parent_split, apply_split_drag, dock_leaf, drop_zone, layout_node, leaves_of, node_contains, remove_leaf, split_hit, split_leaf, swap_leaves, swap_adjacent_leaves};
use crate::util::{editor_available, fg_proc_name, proc_cwd, shell_quote, split_command_args, uri_to_path};
use crate::url::UrlSpan;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wayland_client::backend::ObjectId;
use wayland_client::{
    delegate_noop,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{
        wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
        wl_data_source, wl_keyboard, wl_output, wl_pointer, wl_region, wl_registry, wl_seat,
        wl_shm, wl_shm_pool, wl_surface,
    },
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::text_input::zv3::client::{zwp_text_input_manager_v3, zwp_text_input_v3};
use wayland_protocols::wp::pointer_gestures::zv1::client::{
    zwp_pointer_gesture_pinch_v1, zwp_pointer_gesture_swipe_v1, zwp_pointer_gestures_v1,
};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1, zwp_primary_selection_device_v1,
    zwp_primary_selection_offer_v1, zwp_primary_selection_source_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1, ext_background_effect_surface_v1,
};
use wayland_protocols::xdg::activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use xkbcommon::xkb::keysyms::*;

fn content_rect(rect: Rect, pad: i32) -> Rect {
    let p = pad.min(rect.w / 2).min(rect.h / 2).max(0);
    Rect::new(rect.x + p, rect.y + p, (rect.w - 2 * p).max(0), (rect.h - 2 * p).max(0))
}

fn pane_area_rect(bw: i32, bh: i32, tab_h: i32, status_h: i32, margin: i32) -> Rect {
    let m = margin.max(0);
    Rect::new(
        m,
        tab_h + m,
        (bw - 2 * m).max(0),
        (bh - tab_h - status_h - 2 * m).max(0),
    )
}

struct ShmBuffer {
    id: u64,
    buffer: wl_buffer::WlBuffer,
    _file: File,
    ptr: *mut u32,
    len: usize,
    width: i32,
    height: i32,
    busy: bool,
    retired: bool,
}

impl ShmBuffer {
    fn pixels(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len / 4) }
    }

    fn pixels_ref(&self) -> &[u32] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len / 4) }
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
    select_block: bool,
    sel_anchor: (usize, usize),
    cwd: Option<String>,
    osc_cwd: Option<String>,
    title: String,
    proc_name: Option<String>,
    proc_at: u64,
    sync_since: Option<u64>,
    evicted_since: usize,
    urgency: bool,
    pty_error: Option<String>,
    exit_status: Option<i32>,
}

impl Drop for Pane {
    fn drop(&mut self) {
        crate::pty::unregister_pane(self.pty.pid);
    }
}

impl Pane {
    fn new(cols: usize, rows: usize, cell_w: u16, cell_h: u16, cfg: &Config, cwd: Option<&str>, command: Option<&str>, session: Option<&str>) -> io::Result<Pane> {
        let pty = if let Some(name) = session {
            Pty::attach(name, cols as u16, rows as u16, cell_w, cell_h, cfg.shell.as_deref(), cwd, command)?
        } else {
            Pty::spawn(cols as u16, rows as u16, cell_w, cell_h, cfg.shell.as_deref(), cwd, command)?
        };
        crate::pty::register_pane(pty.pid);
        let mut term = Terminal::new(cols, rows, cfg.scrollback_cap);
        term.set_cell_pixels(cell_w, cell_h);
        Ok(Pane {
            pty,
            term,
            parser: vte::Parser::new(),
            out: Vec::new(),
            dirty: true,
            scroll_offset: 0,
            selection: None,
            selecting: false,
            select_block: false,
            sel_anchor: (0, 0),
            cwd: cwd.map(|s| s.to_string()).or_else(|| std::env::var("HOME").ok()),
            osc_cwd: None,
            title: String::new(),
            proc_name: None,
            proc_at: 0,
            sync_since: None,
            evicted_since: 0,
            urgency: false,
            pty_error: None,
            exit_status: None,
        })
    }

    fn feed(&mut self, bytes: &[u8]) {
        let old_sb = self.term.scrollback.len();
        let old_evicted = self.term.scrollback_evicted;
        self.term.feed(&mut self.parser, bytes);
        self.dirty = true;
        let evicted = self.term.scrollback_evicted.saturating_sub(old_evicted);
        let new_sb = self.term.scrollback.len();
        // While the user is reading scrollback, keep the view anchored to the same
        // content as new lines arrive (offset counts lines back from the bottom).
        if self.scroll_offset > 0 {
            let pushed = new_sb as isize - old_sb as isize + evicted as isize;
            if pushed > 0 {
                self.scroll_offset = (self.scroll_offset + pushed as usize).min(new_sb);
            }
        }
        if evicted > 0 {
            self.evicted_since = self.evicted_since.saturating_add(evicted);
            let shift = |p: &mut (usize, usize)| -> bool {
                if p.0 < evicted {
                    return false;
                }
                p.0 -= evicted;
                true
            };
            if let Some(sel) = self.selection.as_mut() {
                let ok_end = shift(&mut sel.end);
                let ok_start = shift(&mut sel.start);
                if !ok_end || !ok_start {
                    self.selection = None;
                } else {
                    if sel.start > sel.end {
                        std::mem::swap(&mut sel.start, &mut sel.end);
                    }
                    if sel.start == sel.end {
                        self.selection = None;
                    }
                }
            }
            if !shift(&mut self.sel_anchor) {
                self.sel_anchor = (0, 0);
            }
        }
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
                Err(e) => {
                    self.pty_error = Some(format!("pty write: {}", e));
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
        let clean = sanitize_paste(text);
        if self.term.bracketed_paste {
            let mut buf = Vec::with_capacity(clean.len() + 12);
            buf.extend_from_slice(b"\x1b[200~");
            buf.extend_from_slice(clean.as_bytes());
            buf.extend_from_slice(b"\x1b[201~");
            self.queue_write(&buf);
        } else {
            self.queue_write(clean.as_bytes());
        }
    }

    fn selected_text(&self, sel: Selection) -> String {
        if sel.block {
            self.term.selection_text_block(sel.start, sel.end)
        } else {
            self.term.selection_text(sel.start, sel.end)
        }
    }
}

struct SplitDrag {
    path: Vec<bool>,
    axis: Axis,
}

struct DetachedWindow {
    panes: HashMap<u64, Pane>,
    tabs: Vec<Tab>,
    next_pane_id: u64,
}

struct PaneDrag {
    src: u64,
    target: Option<u64>,
    zone: Option<DropZone>,
}

#[derive(Clone)]
struct Tab {
    root: Node,
    focus: u64,
    cwd: Option<String>,
    zoomed: bool,
    custom_title: Option<String>,
}

struct TabDrag {
    src: usize,
    start_x: f64,
    active: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cmd {
    NewTab,
    ClosePane,
    SplitLr,
    SplitTb,
    SplitAuto,
    NextPane,
    PrevPane,
    PaneZoom,
    NextTab,
    PrevTab,
    ToggleTheme,
    DarkTheme,
    LightTheme,
    AutoTheme,
    UrlHints,
    SmartSelect,
    ActionMenu,
    Search,
    CopyMode,
    Copy,
    Paste,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Palette,
    SchemeDefault,
    SchemeFlexoki,
    SchemeVscode,
    SchemeKanso,
    SchemeGruvbox,
    SchemeSolarized,
    SchemeDracula,
    SchemeNord,
    SchemeCatppuccinMocha,
    SchemeTokyoNight,
    SchemeMelange,
    SchemeEverforest,
    SchemeRosePine,
    SchemeRailscasts,
    SchemeMonokai,
    SchemeHorizon,
    SchemeAyu,
    SchemeTomorrow,
    SchemeNightfox,
    SchemeCobalt2,
    SchemeSynthwave,
    SchemeShadesOfPurple,
    SchemeOceanic,
    SchemePalenight,
    SchemeNightOwl,
    SchemeMoonlight,
    SchemeAndromeda,
    SchemePoimandres,
    SchemeVesper,
    SchemeCyberdream,
    SchemeBluloco,
    SchemeWinter,
    SchemeSpaceduck,
    SchemeLaserwave,
    SchemeGithub,
    SchemeMaterial,
    SchemeVitesse,
    SchemeSelenized,
    SchemeModus,
    SchemeEquinox,
    Fullscreen,
    Maximize,
    Minimize,
    ConfigErrors,
    ReloadConfig,
    MergeTab,
    PaneMoveTab,
    PaneToNextTab,
    PaneToPrevTab,
    DetachPane,
    DetachTab,
    SelectAll,
    ClearScrollback,
    ResetTerminal,
    PromptPrev,
    PromptNext,
    PromptPrevFailed,
    PromptNextFailed,
    PromptFirst,
    PromptLast,
    PromptCopyCommand,
    SearchRegexToggle,
    SearchCaseToggle,
    SearchWordToggle,
    SearchScopeToggle,
    SearchClear,
    Cheatsheet,
    ExportScrollback,
    Preferences,
    Notifications,
    ClearNotifications,
    A11yTree,
    DetachSession,
    NewSessionWindow,
    ListSessions,
    AttachSession,
    PromptCopyOutput,
    PromptPrevOutput,
    PromptNextOutput,
    EqualizeSplits,
    MarkPrev,
    MarkNext,
    MoveTabLeft,
    MoveTabRight,
    CopyLine,
    CopyUserVars,
    PromptCopyCwd,
    CloseOtherPanes,
    CloseOtherTabs,
    ResizePaneLeft,
    ResizePaneRight,
    ResizePaneUp,
    ResizePaneDown,
    SwapPanePrev,
    SwapPaneNext,
    LastTab,
    RenameTab,
    CloseTab,
    PickTab,
    CycleScheme,
    ToggleTabBar,
    ToggleDnd,
    DismissToasts,
    ToggleBroadcastInput,
    Quit,
}

#[derive(Clone, Copy)]
struct CmdInfo {
    id: &'static str,
    label: &'static str,
    key: &'static str,
    cmd: Cmd,
}

const CMD_TABLE: &[CmdInfo] = &[
    CmdInfo { id: "new-tab", label: "New tab", key: "ctrl+shift+t", cmd: Cmd::NewTab },
    CmdInfo { id: "close-pane", label: "Close focused pane", key: "ctrl+shift+w", cmd: Cmd::ClosePane },
    CmdInfo { id: "split-lr", label: "Split pane left/right", key: "ctrl+shift+d", cmd: Cmd::SplitLr },
    CmdInfo { id: "split-tb", label: "Split pane top/bottom", key: "ctrl+shift+e", cmd: Cmd::SplitTb },
    CmdInfo { id: "split-auto", label: "Auto-split pane (alternating)", key: "ctrl+shift+return", cmd: Cmd::SplitAuto },
    CmdInfo { id: "next-pane", label: "Cycle to next pane", key: "ctrl+shift+n", cmd: Cmd::NextPane },
    CmdInfo { id: "prev-pane", label: "Cycle to previous pane", key: "ctrl+shift+b", cmd: Cmd::PrevPane },
    CmdInfo { id: "pane-zoom", label: "Toggle pane zoom (maximize pane)", key: "ctrl+shift+z", cmd: Cmd::PaneZoom },
    CmdInfo { id: "next-tab", label: "Next tab", key: "ctrl+shift+page_down", cmd: Cmd::NextTab },
    CmdInfo { id: "prev-tab", label: "Previous tab", key: "ctrl+shift+page_up", cmd: Cmd::PrevTab },
    CmdInfo { id: "toggle-theme", label: "Toggle dark / light theme", key: "ctrl+shift+l", cmd: Cmd::ToggleTheme },
    CmdInfo { id: "theme-dark", label: "Theme: force dark", key: "", cmd: Cmd::DarkTheme },
    CmdInfo { id: "theme-light", label: "Theme: force light", key: "", cmd: Cmd::LightTheme },
    CmdInfo { id: "theme-auto", label: "Theme: follow system (auto)", key: "ctrl+shift+a", cmd: Cmd::AutoTheme },
    CmdInfo { id: "scheme-default", label: "Color scheme: default", key: "", cmd: Cmd::SchemeDefault },
    CmdInfo { id: "scheme-flexoki", label: "Color scheme: flexoki", key: "", cmd: Cmd::SchemeFlexoki },
    CmdInfo { id: "scheme-vscode", label: "Color scheme: vscode", key: "", cmd: Cmd::SchemeVscode },
    CmdInfo { id: "scheme-kanso", label: "Color scheme: kanso", key: "", cmd: Cmd::SchemeKanso },
    CmdInfo { id: "scheme-gruvbox", label: "Color scheme: gruvbox", key: "", cmd: Cmd::SchemeGruvbox },
    CmdInfo { id: "scheme-solarized", label: "Color scheme: solarized", key: "", cmd: Cmd::SchemeSolarized },
    CmdInfo { id: "scheme-dracula", label: "Color scheme: dracula", key: "", cmd: Cmd::SchemeDracula },
    CmdInfo { id: "scheme-nord", label: "Color scheme: nord", key: "", cmd: Cmd::SchemeNord },
    CmdInfo { id: "scheme-catppuccin-mocha", label: "Color scheme: catppuccin mocha", key: "", cmd: Cmd::SchemeCatppuccinMocha },
    CmdInfo { id: "scheme-tokyo-night", label: "Color scheme: tokyo night", key: "", cmd: Cmd::SchemeTokyoNight },
    CmdInfo { id: "scheme-melange", label: "Color scheme: melange", key: "", cmd: Cmd::SchemeMelange },
    CmdInfo { id: "scheme-everforest", label: "Color scheme: everforest", key: "", cmd: Cmd::SchemeEverforest },
    CmdInfo { id: "scheme-rosepine", label: "Color scheme: rose pine", key: "", cmd: Cmd::SchemeRosePine },
    CmdInfo { id: "scheme-railscasts", label: "Color scheme: railscasts", key: "", cmd: Cmd::SchemeRailscasts },
    CmdInfo { id: "scheme-monokai", label: "Color scheme: monokai", key: "", cmd: Cmd::SchemeMonokai },
    CmdInfo { id: "scheme-horizon", label: "Color scheme: horizon", key: "", cmd: Cmd::SchemeHorizon },
    CmdInfo { id: "scheme-ayu", label: "Color scheme: ayu", key: "", cmd: Cmd::SchemeAyu },
    CmdInfo { id: "scheme-tomorrow", label: "Color scheme: tomorrow night", key: "", cmd: Cmd::SchemeTomorrow },
    CmdInfo { id: "scheme-nightfox", label: "Color scheme: nightfox", key: "", cmd: Cmd::SchemeNightfox },
    CmdInfo { id: "scheme-cobalt2", label: "Color scheme: cobalt2", key: "", cmd: Cmd::SchemeCobalt2 },
    CmdInfo { id: "scheme-synthwave", label: "Color scheme: synthwave", key: "", cmd: Cmd::SchemeSynthwave },
    CmdInfo { id: "scheme-shades-of-purple", label: "Color scheme: shades of purple", key: "", cmd: Cmd::SchemeShadesOfPurple },
    CmdInfo { id: "scheme-oceanic", label: "Color scheme: oceanic next", key: "", cmd: Cmd::SchemeOceanic },
    CmdInfo { id: "scheme-palenight", label: "Color scheme: palenight", key: "", cmd: Cmd::SchemePalenight },
    CmdInfo { id: "scheme-nightowl", label: "Color scheme: night owl", key: "", cmd: Cmd::SchemeNightOwl },
    CmdInfo { id: "scheme-moonlight", label: "Color scheme: moonlight", key: "", cmd: Cmd::SchemeMoonlight },
    CmdInfo { id: "scheme-andromeda", label: "Color scheme: andromeda", key: "", cmd: Cmd::SchemeAndromeda },
    CmdInfo { id: "scheme-poimandres", label: "Color scheme: poimandres", key: "", cmd: Cmd::SchemePoimandres },
    CmdInfo { id: "scheme-vesper", label: "Color scheme: vesper", key: "", cmd: Cmd::SchemeVesper },
    CmdInfo { id: "scheme-cyberdream", label: "Color scheme: cyberdream", key: "", cmd: Cmd::SchemeCyberdream },
    CmdInfo { id: "scheme-bluloco", label: "Color scheme: bluloco", key: "", cmd: Cmd::SchemeBluloco },
    CmdInfo { id: "scheme-winter-is-coming", label: "Color scheme: winter is coming", key: "", cmd: Cmd::SchemeWinter },
    CmdInfo { id: "scheme-spaceduck", label: "Color scheme: spaceduck", key: "", cmd: Cmd::SchemeSpaceduck },
    CmdInfo { id: "scheme-laserwave", label: "Color scheme: laserwave", key: "", cmd: Cmd::SchemeLaserwave },
    CmdInfo { id: "scheme-github", label: "Color scheme: github", key: "", cmd: Cmd::SchemeGithub },
    CmdInfo { id: "scheme-material", label: "Color scheme: material darker", key: "", cmd: Cmd::SchemeMaterial },
    CmdInfo { id: "scheme-vitesse", label: "Color scheme: vitesse", key: "", cmd: Cmd::SchemeVitesse },
    CmdInfo { id: "scheme-selenized", label: "Color scheme: selenized", key: "", cmd: Cmd::SchemeSelenized },
    CmdInfo { id: "scheme-modus", label: "Color scheme: modus", key: "", cmd: Cmd::SchemeModus },
    CmdInfo { id: "scheme-equinox", label: "Color scheme: equinox", key: "", cmd: Cmd::SchemeEquinox },
    CmdInfo { id: "url-hints", label: "URL hints", key: "ctrl+shift+o", cmd: Cmd::UrlHints },
    CmdInfo { id: "smart-select", label: "Expand smart selection", key: "ctrl+shift+u", cmd: Cmd::SmartSelect },
    CmdInfo { id: "action-menu", label: "Smart action menu at cursor", key: "ctrl+shift+m", cmd: Cmd::ActionMenu },
    CmdInfo { id: "search", label: "Search scrollback", key: "ctrl+shift+f", cmd: Cmd::Search },
    CmdInfo { id: "copy-mode", label: "Keyboard copy mode", key: "ctrl+shift+g", cmd: Cmd::CopyMode },
    CmdInfo { id: "copy", label: "Copy selection", key: "ctrl+shift+c", cmd: Cmd::Copy },
    CmdInfo { id: "paste", label: "Paste clipboard", key: "ctrl+shift+v", cmd: Cmd::Paste },
    CmdInfo { id: "zoom-in", label: "Font size +", key: "ctrl+shift+=", cmd: Cmd::ZoomIn },
    CmdInfo { id: "zoom-out", label: "Font size -", key: "ctrl+shift+-", cmd: Cmd::ZoomOut },
    CmdInfo { id: "zoom-reset", label: "Font size reset", key: "ctrl+shift+0", cmd: Cmd::ZoomReset },
    CmdInfo { id: "palette", label: "Command palette", key: "ctrl+shift+p", cmd: Cmd::Palette },
    CmdInfo { id: "preferences", label: "Preferences", key: "ctrl+shift+comma", cmd: Cmd::Preferences },
    CmdInfo { id: "notifications", label: "Show notifications", key: "", cmd: Cmd::Notifications },
    CmdInfo { id: "clear-notifications", label: "Clear all notifications", key: "", cmd: Cmd::ClearNotifications },
    CmdInfo { id: "a11y-tree", label: "Copy accessibility tree", key: "", cmd: Cmd::A11yTree },
    CmdInfo { id: "fullscreen", label: "Toggle fullscreen", key: "f11", cmd: Cmd::Fullscreen },
    CmdInfo { id: "maximize", label: "Toggle maximize", key: "", cmd: Cmd::Maximize },
    CmdInfo { id: "minimize", label: "Minimize window", key: "", cmd: Cmd::Minimize },
    CmdInfo { id: "config-errors", label: "Show config diagnostics", key: "", cmd: Cmd::ConfigErrors },
    CmdInfo { id: "reload-config", label: "Reload configuration", key: "", cmd: Cmd::ReloadConfig },
    CmdInfo { id: "merge-tab", label: "Merge tab into current", key: "", cmd: Cmd::MergeTab },
    CmdInfo { id: "pane-move-tab", label: "Move focused pane to tab...", key: "", cmd: Cmd::PaneMoveTab },
    CmdInfo { id: "pane-next-tab", label: "Move pane to next tab", key: "", cmd: Cmd::PaneToNextTab },
    CmdInfo { id: "pane-prev-tab", label: "Move pane to previous tab", key: "", cmd: Cmd::PaneToPrevTab },
    CmdInfo { id: "detach-pane", label: "Detach focused pane", key: "", cmd: Cmd::DetachPane },
    CmdInfo { id: "detach-tab", label: "Detach tab", key: "", cmd: Cmd::DetachTab },
    CmdInfo { id: "select-all", label: "Select all", key: "", cmd: Cmd::SelectAll },
    CmdInfo { id: "clear-scrollback", label: "Clear scrollback", key: "", cmd: Cmd::ClearScrollback },
    CmdInfo { id: "reset-terminal", label: "Reset terminal", key: "", cmd: Cmd::ResetTerminal },
    CmdInfo { id: "prompt-prev", label: "Jump to previous prompt", key: "", cmd: Cmd::PromptPrev },
    CmdInfo { id: "prompt-next", label: "Jump to next prompt", key: "", cmd: Cmd::PromptNext },
    CmdInfo { id: "prompt-prev-failed", label: "Jump to previous failed command", key: "", cmd: Cmd::PromptPrevFailed },
    CmdInfo { id: "prompt-next-failed", label: "Jump to next failed command", key: "", cmd: Cmd::PromptNextFailed },
    CmdInfo { id: "prompt-first", label: "Jump to first prompt", key: "", cmd: Cmd::PromptFirst },
    CmdInfo { id: "prompt-last", label: "Jump to latest prompt", key: "", cmd: Cmd::PromptLast },
    CmdInfo { id: "prompt-copy-command", label: "Copy last command line", key: "", cmd: Cmd::PromptCopyCommand },
    CmdInfo { id: "detach-session", label: "Detach daemon session", key: "", cmd: Cmd::DetachSession },
    CmdInfo { id: "new-session-window", label: "New session window", key: "", cmd: Cmd::NewSessionWindow },
    CmdInfo { id: "list-sessions", label: "List daemon sessions", key: "", cmd: Cmd::ListSessions },
    CmdInfo { id: "attach-session", label: "Attach daemon session...", key: "", cmd: Cmd::AttachSession },
    CmdInfo { id: "prompt-copy-output", label: "Copy last command output", key: "", cmd: Cmd::PromptCopyOutput },
    CmdInfo { id: "prompt-prev-output", label: "Jump to previous command output", key: "", cmd: Cmd::PromptPrevOutput },
    CmdInfo { id: "prompt-next-output", label: "Jump to next command output", key: "", cmd: Cmd::PromptNextOutput },
    CmdInfo { id: "search-regex", label: "Search: toggle regex", key: "", cmd: Cmd::SearchRegexToggle },
    CmdInfo { id: "search-case", label: "Search: toggle case sensitive", key: "", cmd: Cmd::SearchCaseToggle },
    CmdInfo { id: "search-word", label: "Search: toggle whole word", key: "", cmd: Cmd::SearchWordToggle },
    CmdInfo { id: "search-scope", label: "Search: toggle pane/all scope", key: "", cmd: Cmd::SearchScopeToggle },
    CmdInfo { id: "search-clear", label: "Search: clear query and results", key: "", cmd: Cmd::SearchClear },
    CmdInfo { id: "keybindings", label: "Show key bindings", key: "ctrl+shift+?", cmd: Cmd::Cheatsheet },
    CmdInfo { id: "export-scrollback", label: "Export scrollback to file", key: "", cmd: Cmd::ExportScrollback },
    CmdInfo { id: "equalize-splits", label: "Equalize split panes", key: "", cmd: Cmd::EqualizeSplits },
    CmdInfo { id: "mark-prev", label: "Jump to previous mark", key: "", cmd: Cmd::MarkPrev },
    CmdInfo { id: "mark-next", label: "Jump to next mark", key: "", cmd: Cmd::MarkNext },
    CmdInfo { id: "move-tab-left", label: "Move tab left", key: "", cmd: Cmd::MoveTabLeft },
    CmdInfo { id: "move-tab-right", label: "Move tab right", key: "", cmd: Cmd::MoveTabRight },
    CmdInfo { id: "copy-line", label: "Copy current line", key: "", cmd: Cmd::CopyLine },
    CmdInfo { id: "copy-user-vars", label: "Copy terminal user variables", key: "", cmd: Cmd::CopyUserVars },
    CmdInfo { id: "prompt-copy-cwd", label: "Copy last prompt cwd", key: "", cmd: Cmd::PromptCopyCwd },
    CmdInfo { id: "close-other-panes", label: "Close other panes", key: "", cmd: Cmd::CloseOtherPanes },
    CmdInfo { id: "close-other-tabs", label: "Close other tabs", key: "", cmd: Cmd::CloseOtherTabs },
    CmdInfo { id: "resize-pane-left", label: "Resize pane left", key: "", cmd: Cmd::ResizePaneLeft },
    CmdInfo { id: "resize-pane-right", label: "Resize pane right", key: "", cmd: Cmd::ResizePaneRight },
    CmdInfo { id: "resize-pane-up", label: "Resize pane up", key: "", cmd: Cmd::ResizePaneUp },
    CmdInfo { id: "resize-pane-down", label: "Resize pane down", key: "", cmd: Cmd::ResizePaneDown },
    CmdInfo { id: "swap-pane-prev", label: "Swap focused pane with previous", key: "", cmd: Cmd::SwapPanePrev },
    CmdInfo { id: "swap-pane-next", label: "Swap focused pane with next", key: "", cmd: Cmd::SwapPaneNext },
    CmdInfo { id: "last-tab", label: "Switch to previous tab", key: "", cmd: Cmd::LastTab },
    CmdInfo { id: "rename-tab", label: "Rename current tab...", key: "", cmd: Cmd::RenameTab },
    CmdInfo { id: "close-tab", label: "Close current tab", key: "", cmd: Cmd::CloseTab },
    CmdInfo { id: "pick-tab", label: "Switch tab...", key: "", cmd: Cmd::PickTab },
    CmdInfo { id: "cycle-scheme", label: "Cycle color scheme", key: "", cmd: Cmd::CycleScheme },
    CmdInfo { id: "toggle-tab-bar", label: "Toggle tab bar", key: "", cmd: Cmd::ToggleTabBar },
    CmdInfo { id: "toggle-dnd", label: "Toggle do not disturb", key: "", cmd: Cmd::ToggleDnd },
    CmdInfo { id: "dismiss-toasts", label: "Dismiss active toasts", key: "", cmd: Cmd::DismissToasts },
    CmdInfo { id: "toggle-broadcast-input", label: "Toggle broadcast input to all panes", key: "", cmd: Cmd::ToggleBroadcastInput },
    CmdInfo { id: "quit", label: "Quit vesper", key: "ctrl+shift+q", cmd: Cmd::Quit },
];

const SCHEME_CYCLE: [Scheme; 40] = Scheme::ALL;

fn next_scheme(scheme: Scheme) -> Scheme {
    let i = SCHEME_CYCLE.iter().position(|s| *s == scheme).unwrap_or(0);
    SCHEME_CYCLE[(i + 1) % SCHEME_CYCLE.len()]
}

fn scheme_name(scheme: Scheme) -> &'static str {
    scheme.name()
}

fn toggled_tab_bar(visible: bool) -> crate::config::TabBarPref {
    if visible {
        crate::config::TabBarPref::Never
    } else {
        crate::config::TabBarPref::Always
    }
}

fn palette_footer_hint(mode: PaletteMode) -> &'static str {
    match mode {
        PaletteMode::Commands => "↑/↓ move · Enter run · Esc close",
        _ => "↑/↓ move · Enter select · Esc back",
    }
}

fn prefs_footer_hint(capture: bool) -> &'static str {
    if capture {
        "press key combination · Backspace clear · Esc cancel"
    } else {
        "↑↓ rows · Tab category · ←→ adjust · Enter edit · Esc close"
    }
}

fn startup_diagnostic_status(count: usize) -> Option<String> {
    if count == 0 {
        None
    } else {
        Some(format!("config: {} diagnostic{} (run --check-config)", count, if count == 1 { "" } else { "s" }))
    }
}

fn palette_footer_hint_for(mode: PaletteMode, selected: Option<PaletteAction>) -> &'static str {
    match selected {
        Some(PaletteAction::Setting(SettingId::KeyBinding(_))) => "↑/↓ move · Enter rebind · Ctrl+R reset · Esc close",
        Some(PaletteAction::Setting(_)) => "↑/↓ move · Enter edit/cycle · Ctrl+R reset · Esc close",
        _ => palette_footer_hint(mode),
    }
}

fn wrap_selection(cur: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    ((cur % len) as isize + delta).rem_euclid(len as isize) as usize
}

fn clamp_selection(cur: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    ((cur.min(len - 1)) as isize + delta).clamp(0, len as isize - 1) as usize
}

#[derive(Clone, Copy, Debug)]
struct Binding {
    cmd: Cmd,
    ctrl: bool,
    alt: bool,
    shift: bool,
    key: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PaletteMode {
    Commands,
    Fonts,
    Presets(SettingId),
    MoveToTab,
    Sessions,
}

struct PaletteState {
    query: String,
    cursor: usize,
    selected: usize,
    edit: Option<SettingEdit>,
    edit_error: Option<String>,
    mode: PaletteMode,
    sessions: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingId {
    Theme,
    Scheme,
    SearchScope,
    CursorBlink,
    Bell,
    Scrollbar,
    ConfirmClose,
    CopyOnSelect,
    Fullscreen,
    TabBar,
    InactiveDim,
    FocusFollowMouse,
    LineHeight,
    Alpha,
    Padding,
    PaneGap,
    Margin,
    Font,
    FontSize,
    KeyRepeatRate,
    KeyRepeatDelay,
    ScrollbackKb,
    Shell,
    Title,
    ColorFg,
    ColorBg,
    ColorCursor,
    ColorSelection,
    ColorAnsi(u8),
    FontBold,
    FontItalic,
    FontBoldItalic,
    Ligatures,
    Osc52Write,
    ScreenReader,
    Scale,
    Geometry,
    AppId,
    KeyBinding(&'static str),
}

struct SettingEdit {
    id: SettingId,
    buffer: String,
    cursor: usize,
}

struct PrefsState {
    category: usize,
    selected: usize,
    scroll: usize,
    edit: Option<SettingEdit>,
    edit_error: Option<String>,
    focus_ring: bool,
    capture: Option<Cmd>,
}

struct PrefsLayout {
    panel: Rect,
    header: Rect,
    sidebar: Rect,
    sidebar_rows: Vec<Rect>,
    preview: Rect,
    rows: Vec<(Rect, usize)>,
    footer: Rect,
    close_btn: Rect,
    reset_btn: Rect,
    edit_panel: Option<Rect>,
    edit_ok: Option<Rect>,
    edit_cancel: Option<Rect>,
    color_chips: Vec<(Rect, u32)>,
}

struct NotificationItem {
    title: String,
    body: String,
    pane: u64,
}

struct Toast {
    id: u64,
    title: String,
    body: String,
    until: u64,
}

struct NotificationsState {
    selected: usize,
    scroll: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavItem {
    Cmd(Cmd),
    RenameTab(usize),
    Tab(usize),
}

struct NavMenu {
    x: f64,
    y: f64,
    items: Vec<NavItem>,
    title: Option<String>,
    selected: usize,
}

enum DialogAction {
    ConfirmYes,
    ConfirmNo,
    SearchToggleCase,
    SearchToggleRegex,
    SearchToggleWord,
    SearchToggleScope,
    SearchPrev,
    SearchNext,
    SearchClose,
    SearchResult(usize),
    CopyCopy,
    CopyBlock,
    CopyLinewise,
    CopyEdit,
    CopyQuit,
    CopyEditAccept,
    CopyEditCancel,
    PrefsClose,
    PrefsCategory(usize),
    PrefsRow(usize),
    PrefsLeft,
    PrefsRight,
    PrefsReset,
    PrefsEditAccept,
    PrefsEditCancel,
    PrefsSlider(SettingId, f32),
    PrefsColorPreset(u32),
    NotifRow(usize),
    RenameAccept,
}

struct CopyEditState {
    buffer: String,
    cursor: usize,
}

struct TabRenameState {
    tab: usize,
    buffer: String,
    cursor: usize,
}

struct ErrorPanel {
    title: String,
    message: String,
}

#[derive(Clone, Copy)]
enum PaletteAction {
    Cmd(Cmd),
    Setting(SettingId),
    Font(usize),
    Preset(SettingId, i32),
    Tab(usize),
    Session(usize),
}

struct PaletteEntry {
    label: String,
    key_hint: String,
    action: PaletteAction,
}

fn setting_list() -> Vec<SettingId> {
    let mut v = vec![
        SettingId::Theme,
        SettingId::Scheme,
        SettingId::SearchScope,
        SettingId::CursorBlink,
        SettingId::Bell,
        SettingId::Scrollbar,
        SettingId::ConfirmClose,
        SettingId::CopyOnSelect,
        SettingId::Ligatures,
        SettingId::Osc52Write,
        SettingId::ScreenReader,
        SettingId::Fullscreen,
        SettingId::TabBar,
        SettingId::InactiveDim,
        SettingId::FocusFollowMouse,
        SettingId::LineHeight,
        SettingId::Alpha,
        SettingId::Padding,
        SettingId::PaneGap,
        SettingId::Margin,
        SettingId::Font,
        SettingId::FontBold,
        SettingId::FontItalic,
        SettingId::FontBoldItalic,
        SettingId::FontSize,
        SettingId::Scale,
        SettingId::Geometry,
        SettingId::KeyRepeatRate,
        SettingId::KeyRepeatDelay,
        SettingId::ScrollbackKb,
        SettingId::Shell,
        SettingId::Title,
        SettingId::AppId,
        SettingId::ColorFg,
        SettingId::ColorBg,
        SettingId::ColorCursor,
        SettingId::ColorSelection,
    ];
    v.extend((0..16).map(SettingId::ColorAnsi));
    v.extend(CMD_TABLE.iter().map(|c| SettingId::KeyBinding(c.id)));
    v
}

fn ensure_scroll(selected: usize, scroll: usize, max_rows: usize) -> usize {
    let max_rows = max_rows.max(1);
    if selected < scroll {
        selected
    } else if selected >= scroll + max_rows {
        selected + 1 - max_rows
    } else {
        scroll
    }
}

fn cmd_label(cmd: Cmd) -> &'static str {
    CMD_TABLE.iter().find(|c| c.cmd == cmd).map(|c| c.label).unwrap_or("command")
}

fn prefs_color_presets() -> [u32; 16] {
    [
        0x1e1e2e, 0x313244, 0x45475a, 0x585b70, 0xf38ba8, 0xe78284, 0xfab387, 0xf9e2af,
        0xa6e3a1, 0x94e2d5, 0x89dceb, 0x74c7ec, 0x89b4fa, 0xb4befe, 0xcba6f7, 0xf5e0dc,
    ]
}

fn prefs_categories() -> [&'static str; 6] {
    ["Appearance", "Terminal", "Layout", "Input", "Colors", "Keybindings"]
}

fn prefs_settings(cat: usize) -> Vec<SettingId> {
    match cat {
        0 => vec![
            SettingId::Theme,
            SettingId::Scheme,
            SettingId::Alpha,
            SettingId::Font,
            SettingId::FontBold,
            SettingId::FontItalic,
            SettingId::FontBoldItalic,
            SettingId::FontSize,
            SettingId::LineHeight,
        ],
        1 => vec![
            SettingId::Shell,
            SettingId::ScrollbackKb,
            SettingId::CursorBlink,
            SettingId::Bell,
            SettingId::Ligatures,
            SettingId::CopyOnSelect,
            SettingId::ConfirmClose,
            SettingId::Osc52Write,
            SettingId::ScreenReader,
            SettingId::SearchScope,
        ],
        2 => vec![
            SettingId::TabBar,
            SettingId::InactiveDim,
            SettingId::FocusFollowMouse,
            SettingId::Scrollbar,
            SettingId::Padding,
            SettingId::PaneGap,
            SettingId::Margin,
            SettingId::Geometry,
            SettingId::Fullscreen,
        ],
        3 => vec![
            SettingId::KeyRepeatRate,
            SettingId::KeyRepeatDelay,
            SettingId::Scale,
            SettingId::Title,
            SettingId::AppId,
        ],
        4 => {
            let mut v = vec![
                SettingId::ColorFg,
                SettingId::ColorBg,
                SettingId::ColorCursor,
                SettingId::ColorSelection,
            ];
            v.extend((0..16).map(SettingId::ColorAnsi));
            v
        }
        _ => CMD_TABLE.iter().map(|c| SettingId::KeyBinding(c.id)).collect(),
    }
}

fn is_bool_setting(id: SettingId) -> bool {
    matches!(
        id,
        SettingId::CursorBlink
            | SettingId::Bell
            | SettingId::Scrollbar
            | SettingId::ConfirmClose
            | SettingId::CopyOnSelect
            | SettingId::Fullscreen
            | SettingId::InactiveDim
            | SettingId::FocusFollowMouse
            | SettingId::Ligatures
            | SettingId::Osc52Write
            | SettingId::ScreenReader
    )
}

fn is_color_setting(id: SettingId) -> bool {
    matches!(
        id,
        SettingId::ColorFg
            | SettingId::ColorBg
            | SettingId::ColorCursor
            | SettingId::ColorSelection
            | SettingId::ColorAnsi(_)
    )
}

fn is_slider_setting(id: SettingId) -> bool {
    matches!(id, SettingId::Alpha | SettingId::LineHeight | SettingId::FontSize)
}

const BOX_PRESETS: &[i32] = &[0, 4, 8, 12, 16, 20, 24, 28, 32, 40, 48, 56, 64];
const GAP_PRESETS: &[i32] = &[0, 1, 2, 4, 8, 12, 16, 24, 32];

fn preset_values(id: SettingId) -> Option<&'static [i32]> {
    match id {
        SettingId::Padding | SettingId::Margin => Some(BOX_PRESETS),
        SettingId::PaneGap => Some(GAP_PRESETS),
        _ => None,
    }
}

#[derive(Clone)]
struct SettingMeta {
    name: String,
    prefix: &'static str,
    alias: &'static str,
    hint: &'static str,
    cycles: bool,
}

impl SettingId {
    fn meta(self) -> SettingMeta {
        let (name, prefix, alias, hint, cycles): (String, &'static str, &'static str, &'static str, bool) = match self {
            SettingId::Theme => ("theme".into(), "Setting", "", "cycle", true),
            SettingId::Scheme => ("scheme".into(), "Setting", "", "cycle", true),
            SettingId::SearchScope => ("search_scope".into(), "Setting", "", "cycle", true),
            SettingId::CursorBlink => ("cursor_blink".into(), "Setting", "", "cycle", true),
            SettingId::Bell => ("bell".into(), "Setting", "", "cycle", true),
            SettingId::Scrollbar => ("scrollbar".into(), "Setting", "", "cycle", true),
            SettingId::ConfirmClose => ("confirm_close".into(), "Setting", "", "cycle", true),
            SettingId::CopyOnSelect => ("copy_on_select".into(), "Setting", "", "cycle", true),
            SettingId::Fullscreen => ("fullscreen".into(), "Setting", "", "cycle", true),
            SettingId::TabBar => ("tab_bar".into(), "Setting", "tabs bar strip chrome", "cycle", true),
            SettingId::InactiveDim => ("inactive_dim".into(), "Setting", "dim unfocused pane", "cycle", true),
            SettingId::FocusFollowMouse => ("focus_follow_mouse".into(), "Setting", "hover focus pointer", "cycle", true),
            SettingId::LineHeight => ("line_height".into(), "Setting", "row spacing height", "edit", false),
            SettingId::Alpha => ("alpha".into(), "Setting", "", "edit", false),
            SettingId::Padding => ("padding".into(), "Setting", "inner padding space inset", "presets", false),
            SettingId::PaneGap => ("pane_gap".into(), "Setting", "padding between panes gap spacing", "presets", false),
            SettingId::Margin => ("margin".into(), "Setting", "outer margin panes edge spacing", "presets", false),
            SettingId::Font => ("font".into(), "Setting", "typeface mono family", "pick", false),
            SettingId::FontBold => ("font_bold".into(), "Setting", "bold typeface style face", "pick", false),
            SettingId::FontItalic => ("font_italic".into(), "Setting", "italic typeface style face", "pick", false),
            SettingId::FontBoldItalic => ("font_bold_italic".into(), "Setting", "bold italic typeface style face", "pick", false),
            SettingId::FontSize => ("font_size".into(), "Setting", "size zoom", "edit", false),
            SettingId::Scale => ("scale".into(), "Setting", "hidpi output scaling", "edit", false),
            SettingId::Geometry => ("geometry".into(), "Setting", "window size dimensions", "edit", false),
            SettingId::Ligatures => ("ligatures".into(), "Setting", "shaping code font", "cycle", true),
            SettingId::Osc52Write => ("osc52_write".into(), "Setting", "clipboard terminal write", "cycle", true),
            SettingId::ScreenReader => ("screen_reader".into(), "Setting", "accessibility speech announce spoken", "cycle", true),
            SettingId::AppId => ("app_id".into(), "Setting", "window class application id", "edit", false),
            SettingId::KeyRepeatRate => ("key_repeat_rate".into(), "Setting", "", "edit", false),
            SettingId::KeyRepeatDelay => ("key_repeat_delay".into(), "Setting", "", "edit", false),
            SettingId::ScrollbackKb => ("scrollback_kb".into(), "Setting", "", "edit", false),
            SettingId::Shell => ("shell".into(), "Setting", "", "edit", false),
            SettingId::Title => ("title".into(), "Setting", "", "edit", false),
            SettingId::ColorFg => ("color_fg".into(), "Setting", "", "edit", false),
            SettingId::ColorBg => ("color_bg".into(), "Setting", "", "edit", false),
            SettingId::ColorCursor => ("color_cursor".into(), "Setting", "", "edit", false),
            SettingId::ColorSelection => ("color_selection".into(), "Setting", "", "edit", false),
            SettingId::ColorAnsi(i) => (format!("color{}", i), "Setting", "", "edit", false),
            SettingId::KeyBinding(id) => (format!("key_{}", id.replace('-', "_")), "Keybinding", "", "rebind", false),
        };
        SettingMeta { name, prefix, alias, hint, cycles }
    }
    fn name(self) -> String { self.meta().name }
    fn cycles(self) -> bool { self.meta().cycles }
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

#[derive(Clone)]
struct UrlTarget {
    pane: u64,
    hint: char,
    span: UrlSpan,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuAction {
    Copy,
    Open,
    Edit,
    Insert,
    Run,
    Paste,
    SelectAll,
    ClearScrollback,
    ResetTerminal,
    SplitLr,
    SplitTb,
    ToggleZoom,
    ClosePane,
    MoveNextTab,
    DetachPane,
}

#[derive(Clone)]
struct ActionMenu {
    pane: u64,
    x: f64,
    y: f64,
    token: String,
    kind: TokenKind,
    items: Vec<MenuAction>,
    selected: usize,
}

impl ActionMenu {
    fn label(&self, a: MenuAction) -> &'static str {
        match a {
            MenuAction::Copy => "Copy",
            MenuAction::Open => match self.kind {
                TokenKind::Url => "Open URL",
                TokenKind::Email => "Open email",
                TokenKind::Path => "Open path",
                TokenKind::FilePos => "Open file",
                _ => "Open",
            },
            MenuAction::Edit => "Open in editor",
            MenuAction::Insert => "Insert",
            MenuAction::Run => "Run",
            MenuAction::Paste => "Paste",
            MenuAction::SelectAll => "Select all",
            MenuAction::ClearScrollback => "Clear scrollback",
            MenuAction::ResetTerminal => "Reset terminal",
            MenuAction::SplitLr => "Split pane left / right",
            MenuAction::SplitTb => "Split pane top / bottom",
            MenuAction::ToggleZoom => "Toggle pane zoom",
            MenuAction::ClosePane => "Close focused pane",
            MenuAction::MoveNextTab => "Move pane to next tab",
            MenuAction::DetachPane => "Detach pane to new window",
        }
    }
}

#[derive(Clone, Copy)]
enum TabAction {
    Rename,
    MoveLeft,
    MoveRight,
    Merge,
    Detach,
    CloseOthers,
    Close,
}

struct TabMenu {
    tab: usize,
    x: f64,
    y: f64,
    items: Vec<TabAction>,
    selected: usize,
}

impl TabMenu {
    fn label(&self, a: TabAction) -> &'static str {
        match a {
            TabAction::Rename => "Rename tab...",
            TabAction::MoveLeft => "Move tab left",
            TabAction::MoveRight => "Move tab right",
            TabAction::Merge => "Merge into current tab",
            TabAction::Detach => "Detach tab",
            TabAction::CloseOthers => "Close other tabs",
            TabAction::Close => "Close tab",
        }
    }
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
    buffers: Vec<ShmBuffer>,
    next_buffer_id: u64,
    last_committed: Option<u64>,
    row_hashes: Vec<u64>,
    needs_render: bool,
    blink_pending: bool,
    pane_sigs: HashMap<u64, Vec<u64>>,
    sigs_scratch: HashMap<u64, Vec<u64>>,
    changed_buf: HashMap<u64, Vec<usize>>,
    rects_buf: Vec<(u64, Rect)>,
    synced_buf: Vec<Rect>,
    frame_clean: bool,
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
    last_title_click: Option<Instant>,
    scrollbar_drag: Option<u64>,
    dnd_offer: Option<wl_data_offer::WlDataOffer>,
    dnd_mimes: Vec<String>,
    dnd_pos: (f64, f64),
    offer_mimes_map: HashMap<ObjectId, Vec<String>>,
    output_transforms: HashMap<ObjectId, wl_output::Transform>,
    current_output_transform: wl_output::Transform,
    reported_focus: Option<u64>,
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
    _bg_mgr: Option<ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1>,
    _bg_effect: Option<ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1>,
    force_scale: Option<f32>,
    use_viewport_scale: bool,
    viewport: Option<wp_viewport::WpViewport>,
    outputs: Vec<wl_output::WlOutput>,
    output_names: HashMap<u32, ObjectId>,
    output_scale: i32,
    output_scales: HashMap<ObjectId, i32>,
    entered_outputs: Vec<ObjectId>,
    // Cursor shape
    cursor_mgr: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
    cursor_dev: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    pointer_focus_serial: Option<u32>,
    current_cursor_shape: Option<wp_cursor_shape_device_v1::Shape>,
    // Mouse reporting
    mouse_pressed_code: Option<u32>,
    mouse_pressed_pane: u64,
    last_mouse_cell: Option<(u64, usize, usize)>,
    // Timers / cursor
    timerfd: RawFd,
    start: Instant,
    blink_at: u64,
    cursor_on: bool,
    held: Option<HeldKey>,
    sel_scroll_dir: i32,
    sel_scroll_at: u64,
    url_mode: bool,
    url_targets: Vec<UrlTarget>,
    hover_link: Option<String>,
    action_menu: Option<ActionMenu>,
    tab_menu: Option<TabMenu>,
    kbd_sel_level: u8,
    split_drag: Option<SplitDrag>,
    pane_drag: Option<PaneDrag>,
    auto_split_horizontal: bool,
    tab_drag: Option<TabDrag>,
    bindings: Vec<Binding>,
    palette: Option<PaletteState>,
    cheatsheet: bool,
    cheatsheet_scroll: usize,
    search_mode: bool,
    search_query: String,
    search_cursor: usize,
    search_case: bool,
    search_word: bool,
    search_regex: bool,
    search_pos: Option<(usize, usize)>,
    search_matches: usize,
    search_index: usize,
    search_last: String,
    search_results: Vec<(usize, u64, usize, usize, usize, usize)>,
    search_buf: Vec<(usize, usize)>,
    search_last_pos: (usize, usize),
    search_history: Vec<String>,
    search_history_idx: Option<usize>,
    search_error: Option<String>,
    copy_mode: bool,
    copy_pos: (usize, usize),
    copy_anchor: (usize, usize),
    copy_block: bool,
    copy_linewise: bool,
    copy_edit: Option<CopyEditState>,
    pending_confirm: Option<PendingConfirm>,
    prefs: Option<PrefsState>,
    prefs_drag: Option<SettingId>,
    notifications: Vec<NotificationItem>,
    notifications_state: Option<NotificationsState>,
    toasts: Vec<Toast>,
    next_toast_id: u64,
    nav_menu: Option<NavMenu>,
    tab_rename: Option<TabRenameState>,
    error_panel: Option<ErrorPanel>,
    hover_hint: Option<String>,
    hover_since: u64,
    tooltip_shown: bool,
    tooltip_at: (f64, f64),
    recent_commands: Vec<Cmd>,
    broadcast_input: bool,
    dnd: bool,
    status_msg: Option<(String, u64)>,
    bell_flash_at: u64,
    is_fullscreen: bool,
    is_maximized: bool,
    pending_close: Vec<u64>,
    fatal_error: Option<String>,
    a11y_last_focus: String,
    had_user_input: bool,
    // App
    renderer: Renderer,
    panes: HashMap<u64, Pane>,
    tabs: Vec<Tab>,
    active_tab: usize,
    last_tab: Option<usize>,
    next_pane_id: u64,
    pane_rects: HashMap<u64, Rect>,
    tab_bar_h: i32,
    base_tab_h: i32,
    last_title: String,
    cfg: Config,
    portal: Option<syscolor::Portal>,
    follow_system: bool,
    system_scheme: ColorScheme,
    activation: Option<xdg_activation_v1::XdgActivationV1>,
    activation_token: Option<xdg_activation_token_v1::XdgActivationTokenV1>,
    pending_activation: Option<String>,
    activation_requested: bool,
    launch_token_obj: Option<xdg_activation_token_v1::XdgActivationTokenV1>,
    launch_token_value: Option<String>,
    buffer_trim_at: u64,
    idle_trim_at: u64,
    scroll_accum: f64,
    hwheel_accum: f64,
    text_input: Option<zwp_text_input_v3::ZwpTextInputV3>,
    ime_preedit: String,
    ime_rect: Option<(i32, i32, i32, i32)>,
    pointer_gestures: Option<zwp_pointer_gestures_v1::ZwpPointerGesturesV1>,
    gesture_swipe: Option<zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1>,
    gesture_pinch: Option<zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1>,
    gesture_swipe_dx: f64,
    gesture_swipe_dy: f64,
    gesture_pinch_scale: f64,
}

#[derive(Clone)]
#[allow(clippy::enum_variant_names)]
enum PendingConfirm {
    CloseWindow,
    ClosePane(u64),
    CloseTab(usize),
    CloseOtherPanes(u64),
    CloseOtherTabs(usize),
}

fn state_dir() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("XDG_STATE_HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(v).join("vesper"));
    }
    let home = std::env::var_os("HOME").filter(|s| !s.is_empty())?;
    Some(PathBuf::from(home).join(".local").join("state").join("vesper"))
}

fn layout_file_path() -> Option<PathBuf> {
    state_dir().map(|d| d.join("layout"))
}

fn palette_selected_bg(theme: &render::Theme) -> u32 {
    if theme.selection != theme.ui_active_bg {
        theme.selection
    } else if theme.surface != theme.ui_active_bg {
        theme.surface
    } else {
        theme.border
    }
}

fn cheatsheet_geometry(row_count: usize, max_rows: usize) -> (usize, usize, usize) {
    let max_rows = max_rows.max(1);
    if row_count == 0 {
        return (1, 1, 1);
    }
    let ncols = if row_count > max_rows { 2 } else { 1 };
    let total_rows = row_count.div_ceil(ncols);
    let visible = total_rows.min(max_rows).max(1);
    (ncols, visible, total_rows)
}

fn drop_preview_rect(rect: Rect, zone: DropZone) -> Option<Rect> {
    let hw = (rect.w / 2).max(1);
    let hh = (rect.h / 2).max(1);
    match zone {
        DropZone::Swap => None,
        DropZone::Left => Some(Rect::new(rect.x, rect.y, hw, rect.h)),
        DropZone::Right => Some(Rect::new(rect.x + rect.w - hw, rect.y, hw, rect.h)),
        DropZone::Top => Some(Rect::new(rect.x, rect.y, rect.w, hh)),
        DropZone::Bottom => Some(Rect::new(rect.x, rect.y + rect.h - hh, rect.w, hh)),
    }
}

#[derive(Clone)]
struct SavedTab {
    focus: u64,
    zoomed: bool,
    cwd: Option<String>,
    root: Node,
    panes: Vec<(u64, Option<String>)>,
    custom_title: Option<String>,
}

struct SavedLayout {
    active: usize,
    tabs: Vec<SavedTab>,
}

struct TabBuilder {
    focus: u64,
    zoomed: bool,
    cwd: Option<String>,
    root: Option<Node>,
    panes: Vec<(u64, Option<String>)>,
    custom_title: Option<String>,
}

fn finish_tab_builder(b: TabBuilder) -> Option<SavedTab> {
    let root = b.root?;
    if b.panes.is_empty() {
        return None;
    }
    let mut leaves = Vec::new();
    leaves_of(&root, &mut leaves);
    if leaves.is_empty() || leaves.len() != b.panes.len() {
        return None;
    }
    let mut seen = Vec::new();
    for id in &leaves {
        if seen.contains(id) {
            return None;
        }
        seen.push(*id);
    }
    for (id, _) in &b.panes {
        if !leaves.contains(id) {
            return None;
        }
    }
    if !leaves.contains(&b.focus) {
        return None;
    }
    Some(SavedTab { focus: b.focus, zoomed: b.zoomed, cwd: b.cwd, root, panes: b.panes, custom_title: b.custom_title })
}

fn escape_field(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out
}

fn unescape_field(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next()? {
                '\\' => out.push('\\'),
                't' => out.push('\t'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                _ => return None,
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

fn encode_cwd(cwd: &Option<String>) -> String {
    match cwd {
        Some(v) => escape_field(v),
        None => "-".into(),
    }
}

fn decode_cwd(s: &str) -> Option<Option<String>> {
    if s == "-" {
        Some(None)
    } else {
        unescape_field(s).map(Some)
    }
}

fn encode_node(node: &Node, out: &mut String) {
    match node {
        Node::Leaf(id) => {
            out.push('L');
            out.push_str(&id.to_string());
        }
        Node::Split { axis, ratio, a, b } => {
            out.push(match axis {
                Axis::LeftRight => 'H',
                Axis::TopBottom => 'V',
            });
            out.push_str(&format!("{:.4},", ratio));
            encode_node(a, out);
            out.push(',');
            encode_node(b, out);
        }
    }
}

fn parse_node(s: &str, pos: usize) -> Option<(Node, usize)> {
    let bytes = s.as_bytes();
    if pos >= bytes.len() {
        return None;
    }
    match bytes[pos] {
        b'L' => {
            let mut i = pos + 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == pos + 1 {
                return None;
            }
            let id: u64 = s[pos + 1..i].parse().ok()?;
            if id == 0 {
                return None;
            }
            Some((Node::Leaf(id), i))
        }
        b'H' | b'V' => {
            let axis = if bytes[pos] == b'H' { Axis::LeftRight } else { Axis::TopBottom };
            let mut i = pos + 1;
            let start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            if i == start || i >= bytes.len() {
                return None;
            }
            let ratio: f32 = s[start..i].parse().ok()?;
            if !ratio.is_finite() {
                return None;
            }
            let (a, j) = parse_node(s, i + 1)?;
            if bytes.get(j) != Some(&b',') {
                return None;
            }
            let (b, k) = parse_node(s, j + 1)?;
            Some((
                Node::Split {
                    axis,
                    ratio: ratio.clamp(0.1, 0.9),
                    a: Box::new(a),
                    b: Box::new(b),
                },
                k,
            ))
        }
        _ => None,
    }
}

fn serialize_layout(layout: &SavedLayout) -> String {
    let mut out = String::from("vesper-layout\t1\n");
    out.push_str(&format!("active\t{}\n", layout.active));
    for tab in &layout.tabs {
        out.push_str(&format!(
            "tab\t{}\t{}\t{}\t{}\n",
            tab.focus,
            if tab.zoomed { 1 } else { 0 },
            encode_cwd(&tab.cwd),
            tab.custom_title.as_deref().map(escape_field).unwrap_or_default()
        ));
        out.push_str("root\t");
        encode_node(&tab.root, &mut out);
        out.push('\n');
        for (id, cwd) in &tab.panes {
            out.push_str(&format!("pane\t{}\t{}\n", id, encode_cwd(cwd)));
        }
    }
    out
}

fn parse_layout(text: &str) -> Option<SavedLayout> {
    let mut lines = text.lines();
    let header = lines.next()?;
    if header.trim_end_matches('\r') != "vesper-layout\t1" {
        return None;
    }
    let mut active: Option<usize> = None;
    let mut tabs: Vec<SavedTab> = Vec::new();
    let mut cur: Option<TabBuilder> = None;
    for raw in lines {
        if raw.is_empty() {
            continue;
        }
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let mut it = line.split('\t');
        let tag = it.next()?;
        match tag {
            "active" => {
                if active.is_some() {
                    return None;
                }
                let v: usize = it.next()?.parse().ok()?;
                if it.next().is_some() {
                    return None;
                }
                active = Some(v);
            }
            "tab" => {
                if let Some(b) = cur.take() {
                    tabs.push(finish_tab_builder(b)?);
                }
                active?;
                let focus: u64 = it.next()?.parse().ok()?;
                if focus == 0 {
                    return None;
                }
                let zoomed = match it.next()? {
                    "0" => false,
                    "1" => true,
                    _ => return None,
                };
                let cwd = decode_cwd(it.next()?)?;
                let custom_title = match it.next() {
                    Some(token) => unescape_field(token).and_then(|t| if t.is_empty() { None } else { Some(t) }),
                    None => None,
                };
                if it.next().is_some() {
                    return None;
                }
                cur = Some(TabBuilder { focus, zoomed, cwd, root: None, panes: Vec::new(), custom_title });
            }
            "root" => {
                let b = cur.as_mut()?;
                if b.root.is_some() {
                    return None;
                }
                let s = it.next()?;
                if it.next().is_some() {
                    return None;
                }
                let (node, end) = parse_node(s, 0)?;
                if end != s.len() {
                    return None;
                }
                b.root = Some(node);
            }
            "pane" => {
                let b = cur.as_mut()?;
                let id: u64 = it.next()?.parse().ok()?;
                if id == 0 {
                    return None;
                }
                let cwd = decode_cwd(it.next()?)?;
                if it.next().is_some() {
                    return None;
                }
                b.panes.push((id, cwd));
            }
            _ => return None,
        }
    }
    if let Some(b) = cur.take() {
        tabs.push(finish_tab_builder(b)?);
    }
    let active = active?;
    if tabs.is_empty() || active >= tabs.len() {
        return None;
    }
    let mut seen = Vec::new();
    for t in &tabs {
        for (id, _) in &t.panes {
            if seen.contains(id) {
                return None;
            }
            seen.push(*id);
        }
    }
    Some(SavedLayout { active, tabs })
}

#[allow(clippy::too_many_arguments)]
fn spawn_restored_layout(
    cfg: &Config,
    saved: &SavedLayout,
    cols: usize,
    rows: usize,
    cell_w: u16,
    cell_h: u16,
    fallback_cwd: Option<&str>,
    fg: u32,
    bg: u32,
) -> Option<(HashMap<u64, Pane>, Vec<Tab>, u64)> {
    let home = std::env::var("HOME").ok().filter(|s| !s.is_empty());
    let mut panes: HashMap<u64, Pane> = HashMap::new();
    let mut max_id = 0u64;
    for tab in &saved.tabs {
        for (id, cwd) in &tab.panes {
            let fallback = cwd.as_deref().filter(|c| Path::new(c).is_dir());
            let use_cwd = fallback.or(fallback_cwd).or(home.as_deref());
            let mut p = match Pane::new(cols, rows, cell_w, cell_h, cfg, use_cwd, None, None) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("vesper: restore spawn: {}", e);
                    for (_, mut q) in panes.drain() {
                        q.pty.terminate();
                    }
                    return None;
                }
            };
            p.term.set_theme_colors(fg, bg);
            if *id > max_id {
                max_id = *id;
            }
            panes.insert(*id, p);
        }
    }
    let tabs: Vec<Tab> = saved
        .tabs
        .iter()
        .map(|st| {
            let cwd = st
                .cwd
                .clone()
                .filter(|c| Path::new(c).is_dir())
                .or_else(|| panes.get(&st.focus).and_then(|p| p.cwd.clone()));
            Tab { root: st.root.clone(), focus: st.focus, cwd, zoomed: st.zoomed, custom_title: st.custom_title.clone() }
        })
        .collect();
    Some((panes, tabs, max_id + 1))
}

fn now_ms(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

#[derive(Debug, PartialEq, Eq)]
enum SwipeAction {
    PrevTab,
    NextTab,
    Scroll(i32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HWheelLocal {
    Tabs,
    Scroll,
}

fn hwheel_local_action(shift: bool) -> HWheelLocal {
    if shift {
        HWheelLocal::Scroll
    } else {
        HWheelLocal::Tabs
    }
}

/// Map a completed multi-finger swipe (in surface logical pixels) to an action.
fn swipe_action(dx: f64, dy: f64) -> Option<SwipeAction> {
    const THRESHOLD: f64 = 18.0;
    if dx.abs() >= dy.abs() * 1.2 && dx.abs() >= THRESHOLD {
        return Some(if dx < 0.0 { SwipeAction::NextTab } else { SwipeAction::PrevTab });
    }
    if dy.abs() >= THRESHOLD {
        let lines = ((dy / 8.0).round() as i32).clamp(-40, 40);
        if lines != 0 {
            return Some(SwipeAction::Scroll(lines));
        }
    }
    None
}

/// Scale of the most recently entered output that has a known scale.
fn latest_scale<K: Eq + std::hash::Hash>(
    entered: &[K],
    scales: &HashMap<K, i32>,
) -> Option<i32> {
    entered.iter().rev().find_map(|id| scales.get(id).copied())
}

fn sig_mix(h: u64, v: u64) -> u64 {
    (h ^ v).wrapping_mul(0x100000001b3)
}

fn hash_row(p: &[u32]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &px in p {
        h ^= px as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn palette_sig(term: &Terminal) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for o in term.palette_override {
        h = sig_mix(h, o.map(|c| c as u64 + 1).unwrap_or(0));
    }
    h
}

/// Signature of one visible row: its cells under the given base
/// (theme/palette/query colors/visible cols), absolute history line,
/// blink state for blink rows, and cursor placement when shown.
fn row_sig(term: &Terminal, abs_line: usize, y: usize, base: u64, cursor_on: bool, blink_on: bool) -> u64 {
    let mut h = sig_mix(0xcbf29ce484222325, base);
    h = sig_mix(h, abs_line as u64);
    let mut has_blink = false;
    if let Some(line) = term.line_cells(abs_line) {
        for c in line {
            h = sig_mix(h, c.ch_attrs as u64);
            h = sig_mix(h, c.fg as u64);
            h = sig_mix(h, c.bg as u64);
            h = sig_mix(h, (c.link != 0) as u64);
            if c.attrs() & A_BLINK != 0 {
                has_blink = true;
            }
            if let Some(s) = term.cluster_str(c) {
                for b in s.bytes() {
                    h = sig_mix(h, b as u64);
                }
            }
        }
    }
    if has_blink {
        h = sig_mix(h, blink_on as u64 + 2);
    }
    if cursor_on && term.cursor_visible {
        let (cx, cy) = term.cursor();
        if cy == y {
            h = sig_mix(h, cx as u64 + 10);
            h = sig_mix(h, term.cursor_shape() as u64 + 20);
        }
    }
    h
}

/// Map the final relative pinch scale to a font pixel delta (0 = no zoom).
fn pinch_font_delta(scale: f64) -> f32 {
    if scale >= 1.25 {
        2.0
    } else if scale >= 1.08 {
        1.0
    } else if scale <= 0.8 {
        -2.0
    } else if scale <= 0.92 {
        -1.0
    } else {
        0.0
    }
}

fn next_session_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!("s{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed))
}

fn display_width(s: &str) -> usize {
    crate::term::split_graphemes(s)
        .into_iter()
        .map(crate::term::grapheme_width)
        .sum()
}

/// Truncate `s` to at most `max_cells` terminal cells (wide chars count 2),
/// appending an ellipsis when truncated.
fn char_boundary(s: &str, idx: usize) -> usize {
    s.char_indices().nth(idx).map(|(b, _)| b).unwrap_or(s.len())
}

fn insert_text_at(s: &mut String, cursor: &mut usize, text: &str) {
    let byte = char_boundary(s, *cursor);
    s.insert_str(byte, text);
    *cursor = (*cursor).saturating_add(text.chars().count()).min(s.chars().count());
}

fn delete_chars_before(s: &mut String, cursor: &mut usize, count: usize) {
    let len = s.chars().count();
    let cur = (*cursor).min(len);
    let start_chars = cur.saturating_sub(count);
    let start = char_boundary(s, start_chars);
    let end = char_boundary(s, cur);
    s.replace_range(start..end, "");
    *cursor = start_chars.min(s.chars().count());
}

fn delete_chars_after(s: &mut String, cursor: &mut usize, count: usize) {
    let len = s.chars().count();
    let cur = (*cursor).min(len);
    let start = char_boundary(s, cur);
    let end = char_boundary(s, cur.saturating_add(count).min(len));
    s.replace_range(start..end, "");
    *cursor = cur.min(s.chars().count());
}

fn clamp_cursor(s: &str, cursor: usize) -> usize {
    cursor.min(s.chars().count())
}

fn text_with_cursor(s: &str, cursor: usize) -> String {
    let byte = char_boundary(s, cursor);
    format!("{}_{}", &s[..byte], &s[byte..])
}

fn wrap_text_lines(s: &str, max_cells: usize) -> Vec<String> {
    let max_cells = max_cells.max(1);
    let mut out = Vec::new();
    for raw in s.split('\n') {
        if raw.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut line = String::new();
        let mut w = 0usize;
        for cluster in crate::term::split_graphemes(raw) {
            let cw = crate::term::grapheme_width(cluster);
            if w + cw > max_cells && !line.is_empty() {
                out.push(std::mem::take(&mut line));
                w = 0;
            }
            line.push_str(cluster);
            w += cw;
        }
        if !line.is_empty() {
            out.push(line);
        }
    }
    out
}

fn fit_text(s: &str, max_cells: usize) -> String {
    if max_cells == 0 {
        return String::new();
    }
    if display_width(s) <= max_cells {
        return s.to_string();
    }
    let budget = max_cells.saturating_sub(1);
    let mut out = String::new();
    let mut w = 0usize;
    for cluster in crate::term::split_graphemes(s) {
        let cw = crate::term::grapheme_width(cluster);
        if w + cw > budget {
            break;
        }
        out.push_str(cluster);
        w += cw;
    }
    out.push('…');
    out
}

/// Read a Wayland data-offer pipe without blocking the event loop forever.
/// Returns Ok(bytes) on EOF (capped at 1 MiB), Err on timeout.
fn read_offer_timeout(rfile: &File, timeout_ms: u64) -> io::Result<Vec<u8>> {
    let fd = rfile.as_raw_fd();
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "clipboard read timeout"));
        }
        let wait = deadline - now;
        let ms = (wait.as_millis().max(1)).min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let r = unsafe { libc::poll(&mut pfd, 1, ms) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(e);
        }
        if r == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "clipboard read timeout"));
        }
        if pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 && pfd.revents & libc::POLLIN == 0 {
            return Ok(buf);
        }
        let n = unsafe { libc::read(fd, tmp.as_mut_ptr() as *mut _, tmp.len()) };
        if n > 0 {
            buf.extend_from_slice(&tmp[..n as usize]);
            if buf.len() > 1024 * 1024 {
                buf.truncate(1024 * 1024);
                return Ok(buf);
            }
            continue;
        }
        if n == 0 {
            return Ok(buf);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) | Some(libc::EAGAIN) => continue,
            _ => return Err(err),
        }
    }
}

impl App {
    fn apply_scheme(&mut self, scheme: ColorScheme) {
        if !self.follow_system {
            return;
        }
        let dark = scheme == ColorScheme::Dark;
        if self.renderer.theme.dark != dark {
            self.renderer.set_dark(dark);
            self.needs_render = true;
        }
    }

    fn pump_portal(&mut self) {
        let (scheme, closed) = match self.portal.as_mut() {
            Some(p) => (p.poll(), p.is_closed()),
            None => (None, false),
        };
        if closed {
            self.portal = None;
        }
        if let Some(s) = scheme {
            self.system_scheme = s;
            self.apply_scheme(s);
        }
    }

    fn enable_auto_theme(&mut self) {
        if self.portal.is_none() {
            match syscolor::Portal::connect() {
                Ok((p, scheme)) => {
                    self.portal = Some(p);
                    if let Some(s) = scheme {
                        self.system_scheme = s;
                    }
                }
                Err(_) => return,
            }
        }
        self.follow_system = true;
        let dark = self.system_scheme == ColorScheme::Dark;
        if self.renderer.theme.dark != dark {
            self.renderer.set_dark(dark);
            self.needs_render = true;
        }
    }

    fn reset_modal(&mut self) {
        let had = self.palette.is_some()
            || self.cheatsheet
            || self.search_mode
            || self.copy_mode
            || self.url_mode
            || self.action_menu.is_some()
            || self.tab_menu.is_some()
            || self.pending_confirm.is_some()
            || self.prefs.is_some()
            || self.notifications_state.is_some()
            || self.nav_menu.is_some()
            || self.tab_rename.is_some()
            || self.error_panel.is_some();
        self.palette = None;
        self.cheatsheet = false;
        self.cheatsheet_scroll = 0;
        self.search_mode = false;
        self.search_query.clear();
        self.search_cursor = 0;
        self.search_pos = None;
        self.search_matches = 0;
        self.search_index = 0;
        self.search_results.clear();
        self.copy_mode = false;
        self.copy_block = false;
        self.copy_linewise = false;
        self.copy_edit = None;
        self.url_mode = false;
        self.url_targets.clear();
        self.action_menu = None;
        self.tab_menu = None;
        self.pending_confirm = None;
        self.prefs = None;
        self.prefs_drag = None;
        self.notifications_state = None;
        self.nav_menu = None;
        self.tab_rename = None;
        self.error_panel = None;
        if had {
            self.needs_render = true;
            self.relayout();
        }
    }

    fn sync_focus_report(&mut self) {
        let current = if self.focused { Some(self.focus_id()) } else { None };
        if self.reported_focus == current {
            return;
        }
        if let Some(old) = self.reported_focus.take() {
            if let Some(p) = self.panes.get_mut(&old) {
                if p.term.focus_report {
                    p.queue_write(b"\x1b[O");
                }
            }
        }
        if let Some(new) = current {
            if let Some(p) = self.panes.get_mut(&new) {
                if p.term.focus_report {
                    p.queue_write(b"\x1b[I");
                }
            }
        }
        self.reported_focus = current;
    }

    fn clear_urgency(&mut self, id: u64) {
        if let Some(p) = self.panes.get_mut(&id) {
            if p.urgency {
                p.urgency = false;
                self.needs_render = true;
            }
        }
    }

    fn cycle_tab(&mut self, delta: i32) {
        if self.tabs.len() < 2 {
            return;
        }
        let n = self.tabs.len() as i32;
        let target = ((self.active_tab as i32 + delta).rem_euclid(n)) as usize;
        if target != self.active_tab {
            self.last_tab = Some(self.active_tab);
            self.active_tab = target;
        }
        self.reset_modal();
        let fid = self.focus_id();
        self.clear_urgency(fid);
        let fp = self.focus_id();
        if let Some(p) = self.panes.get_mut(&fp) {
            p.term.sync_output = false;
        }
        self.relayout();
    }

    fn select_tab(&mut self, idx: usize) {
        if idx < self.tabs.len() && idx != self.active_tab {
            self.last_tab = Some(self.active_tab);
            self.active_tab = idx;
            self.reset_modal();
            let fid = self.focus_id();
            self.clear_urgency(fid);
            let fp = self.focus_id();
            if let Some(p) = self.panes.get_mut(&fp) {
                p.term.sync_output = false;
            }
            self.relayout();
        }
    }

    fn switch_last_tab(&mut self) {
        let n = self.tabs.len();
        if n < 2 {
            return;
        }
        let Some(prev) = self.last_tab else {
            self.set_status("no previous tab".into(), 1400);
            return;
        };
        if prev >= n || prev == self.active_tab {
            self.set_status("no previous tab".into(), 1400);
            return;
        }
        let old = self.active_tab;
        self.active_tab = prev;
        self.last_tab = Some(old);
        self.reset_modal();
        let fid = self.focus_id();
        self.clear_urgency(fid);
        let fp = self.focus_id();
        if let Some(p) = self.panes.get_mut(&fp) {
            p.term.sync_output = false;
        }
        self.relayout();
        self.needs_render = true;
        self.set_status(format!("tab {}/{}", self.active_tab + 1, n), 1400);
    }

    fn swap_pane_adjacent(&mut self, delta: i32) {
        let Some(tab) = self.tabs.get_mut(self.active_tab) else { return };
        let fid = tab.focus;
        if !swap_adjacent_leaves(&mut tab.root, fid, delta) {
            return;
        }
        self.relayout();
        self.needs_render = true;
        self.set_status("swapped pane".into(), 1400);
    }

    fn enter_url_mode(&mut self) {
        const HINTS: &[u8] = b"abcdefghijklmnopqrstuvwxyz1234567890";
        self.url_targets.clear();
        let mut panes: Vec<(u64, (i32, i32))> = self
            .pane_rects
            .iter()
            .map(|(id, r)| (*id, (r.y, r.x)))
            .collect();
        panes.sort_by_key(|(_, pos)| *pos);
        let mut spans: Vec<(u64, UrlSpan)> = Vec::new();
        for (id, _) in panes {
            let Some(p) = self.panes.get(&id) else { continue };
            let mut found = crate::url::find_urls(&p.term, p.scroll_offset, p.term.rows());
            for l in crate::url::find_link_spans(&p.term, p.scroll_offset, p.term.rows()) {
                if !found.iter().any(|f| f.start == l.start && f.end == l.end) {
                    found.push(l);
                }
            }
            for span in found {
                spans.push((id, span));
            }
        }
        let total = spans.len();
        for (next, (id, span)) in spans.into_iter().take(HINTS.len()).enumerate() {
            let hint = HINTS[next] as char;
            self.url_targets.push(UrlTarget { pane: id, hint, span });
        }
        self.url_mode = !self.url_targets.is_empty();
        if self.url_mode {
            if total > HINTS.len() {
                let msg = format!("URL hints: showing {} of {} (scroll to reveal more)", HINTS.len(), total);
                self.set_status(msg, 3500);
            } else {
                let msg = format!("URL hints: {} visible (Esc to cancel)", total);
                self.set_status(msg, 3500);
            }
        }
        self.needs_render = true;
    }

    fn exit_url_mode(&mut self) {
        if self.url_mode || !self.url_targets.is_empty() {
            self.url_mode = false;
            self.url_targets.clear();
            self.needs_render = true;
        }
    }

    fn refresh_url_mode(&mut self) {
        if self.url_mode || !self.url_targets.is_empty() {
            self.enter_url_mode();
        }
    }

    fn pane_cwd(&self, id: u64) -> Option<String> {
        self.panes
            .get(&id)
            .and_then(|p| {
                p.osc_cwd
                    .clone()
                    .or_else(|| proc_cwd(p.pty.pid))
                    .or_else(|| p.cwd.clone())
            })
            .or_else(|| self.tabs.iter().find(|t| node_contains(&t.root, id)).and_then(|t| t.cwd.clone()))
            .or_else(|| self.cfg.cwd.clone())
    }

    fn set_status(&mut self, msg: String, ttl_ms: u64) {
        if self.cfg.screen_reader {
            crate::a11y::announce(&msg);
        }
        self.status_msg = Some((msg, now_ms(self.start) + ttl_ms));
        self.needs_render = true;
    }

    fn fresh_activation_token(&mut self) -> Option<String> {
        let act = self.activation.clone()?;
        let tok = act.get_activation_token(&self.qh, ());
        tok.set_surface(&self.surface);
        let app_id = self.cfg.app_id.clone().unwrap_or_else(|| "vesper".into());
        tok.set_app_id(app_id);
        tok.commit();
        self.launch_token_obj = Some(tok);
        self.launch_token_value = None;
        if self.conn.roundtrip().is_err() {
            if let Some(t) = self.launch_token_obj.take() {
                t.destroy();
            }
            return None;
        }
        if let Some(t) = self.launch_token_obj.take() {
            t.destroy();
        }
        self.launch_token_value.take()
    }

    fn open_url(&mut self, url: &str, cwd: Option<&str>) {
        let target = if url.to_ascii_lowercase().starts_with("www.") {
            format!("https://{}", url)
        } else {
            url.to_string()
        };
        if !smart::target_allowed(&target) {
            let msg = format!("blocked unsafe URL scheme: {}", target);
            self.set_status(msg, 3500);
            return;
        }
        let token = self.fresh_activation_token();
        let mut cmd = Command::new("xdg-open");
        cmd.arg(&target).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if let Some(tok) = token {
            cmd.env("XDG_ACTIVATION_TOKEN", tok);
        }
        if let Some(c) = cwd {
            if std::path::Path::new(c).is_dir() {
                cmd.current_dir(c);
            }
        }
        match cmd.spawn() {
            Ok(_) => {}
            Err(e) => {
                let msg = format!("cannot open {}: {}", target, e);
                self.set_status(msg, 3000);
            }
        }
    }

    fn handle_url_key(&mut self, ev: &KeyEvent) {
        if ev.keysym == KEY_Escape {
            self.exit_url_mode();
            return;
        }
        let scroll_delta = match ev.keysym {
            KEY_Page_Up => Some(15),
            KEY_Page_Down => Some(-15),
            KEY_Up => Some(3),
            KEY_Down => Some(-3),
            _ => None,
        };
        if let Some(delta) = scroll_delta {
            let id = self.focus_id();
            self.zoom_pane_scroll(id, delta);
            return;
        }
        let Some(ch) = layout_char(ev) else { return };
        let low = ch.to_ascii_lowercase();
        if let Some(t) = self.url_targets.iter().find(|t| t.hint == low) {
            let url = t.span.url.clone();
            let pane = t.pane;
            let cwd = self.pane_cwd(pane);
            self.exit_url_mode();
            self.open_url(&url, cwd.as_deref());
        }
    }

    fn draw_url_overlays(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let targets = self.url_targets.clone();
        let cw = self.renderer.cell_w() as i32;
        let chh = self.renderer.cell_h() as i32;
        if cw <= 0 || chh <= 0 {
            return;
        }
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        let pad = self.pad_px();
        let accent = self.renderer.theme.cursor;
        let badge_fg = self.renderer.theme.bg;
        let baseline = self.renderer.fonts.baseline;
        let ul_h = self.px(2).max(1);
        for t in targets {
            let Some(rect) = self.pane_rects.get(&t.pane).copied() else { continue };
            let inner = content_rect(rect, pad);
            let Some(p) = self.panes.get(&t.pane) else { continue };
            let sb = p.term.scrollback.len() as isize;
            let off = p.scroll_offset.min(p.term.scrollback.len()) as isize;
            let view_start = sb - off;
            let rows = p.term.rows();
            let cols = p.term.cols();
            if rows == 0 || cols == 0 {
                continue;
            }
            let sline = t.span.start.0;
            let eline = t.span.end.0;
            let max_line = eline.min(sline.saturating_add(rows + 2));
            for line in sline..=max_line {
                let row = line as isize - view_start;
                if row < 0 || row >= rows as isize {
                    continue;
                }
                let sc = if line == sline { t.span.start.1 } else { 0 };
                let ec = if line == eline { t.span.end.1 } else { cols - 1 };
                if sc >= cols || sc > ec {
                    continue;
                }
                let ec = ec.min(cols - 1);
                let x = inner.x + sc as i32 * cw;
                let y = inner.y + row as i32 * chh;
                let w = (ec - sc + 1) as i32 * cw;
                render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(x, y + chh - ul_h, w, ul_h), accent);
                if line == sline {
                    render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(x, y, cw, chh), accent);
                    let mut b = [0u8; 4];
                    let label = t.hint.encode_utf8(&mut b);
                    self.renderer.draw_ui_text(pixels, bw, bh, full, x, y + baseline, label, 0, badge_fg);
                }
            }
        }
    }

    fn selection_scroll_dir(&self, id: u64, py: f64) -> i32 {
        let Some(rect) = self.pane_rects.get(&id).copied() else { return 0 };
        let inner = content_rect(rect, self.pad_px());
        let margin = (self.px(10).max(6)) as f64;
        let Some(p) = self.panes.get(&id) else { return 0 };
        if p.term.alt_active {
            return 0;
        }
        let sb = p.term.scrollback.len();
        let off = p.scroll_offset.min(sb);
        let top = inner.y as f64;
        let bottom = (inner.y + inner.h) as f64;
        if py < top + margin {
            if off < sb { -1 } else { 0 }
        } else if py > bottom - margin {
            if off > 0 { 1 } else { 0 }
        } else {
            0
        }
    }

    fn select_extend_to(&mut self, id: u64, px: f64, row: usize) {
        let Some(rect) = self.pane_rects.get(&id).copied() else { return };
        let cw = self.renderer.cell_w().max(1);
        let inner = content_rect(rect, self.pad_px());
        let Some(p) = self.panes.get_mut(&id) else { return };
        let cols = p.term.cols();
        let rows = p.term.rows();
        if cols == 0 || rows == 0 {
            return;
        }
        let row = row.min(rows - 1);
        let col = (((px - inner.x as f64).max(0.0) as usize) / cw).min(cols - 1);
        let sb = p.term.scrollback.len() as isize;
        let off = p.scroll_offset.min(p.term.scrollback.len()) as isize;
        let line = (sb - off + row as isize).max(0) as usize;
        let anchor = p.sel_anchor;
        p.selection = Some(if p.select_block {
            Selection::block(anchor, (line, col))
        } else {
            Selection::ordered(anchor, (line, col))
        });
        self.needs_render = true;
    }

    fn selection_autoscroll(&mut self, id: u64, px: f64, dir: i32) -> bool {
        let rows = {
            let Some(p) = self.panes.get_mut(&id) else { return false };
            if !p.selecting || p.term.alt_active {
                return false;
            }
            let max = p.term.scrollback.len();
            let old = p.scroll_offset.min(max);
            let new = if dir > 0 { old.saturating_sub(1) } else { (old + 1).min(max) };
            if new == old {
                return false;
            }
            p.scroll_offset = new;
            p.term.rows()
        };
        let row = if dir > 0 { rows.saturating_sub(1) } else { 0 };
        self.select_extend_to(id, px, row);
        true
    }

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

    fn make_buffer(&self, w: i32, h: i32, id: u64) -> io::Result<ShmBuffer> {
        if w <= 0 || h <= 0 || w > 16384 || h > 16384 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid buffer dimensions"));
        }
        let size = (w as usize)
            .checked_mul(h as usize)
            .and_then(|v| v.checked_mul(4))
            .filter(|v| *v <= i32::MAX as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "shm buffer size overflow"))?;
        let name = b"vesper\0";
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
        Ok(ShmBuffer { id, buffer, _file: file, ptr: ptr as *mut u32, len: size, width: w, height: h, busy: false, retired: false })
    }

    fn px(&self, logical: i32) -> i32 {
        (logical as f32 * self.scale).round() as i32
    }

    fn pad_px(&self) -> i32 {
        self.px(self.cfg.padding)
    }

    fn pane_area(&self, bw: i32, bh: i32) -> Rect {
        // Status bar is an overlay: transient messages never resize PTYs or reflow.
        pane_area_rect(bw, bh, self.tab_bar_h, 0, self.px(self.cfg.margin))
    }

    fn buf_size(&self) -> (i32, i32) {
        ((self.width as f32 * self.scale).round() as i32, (self.height as f32 * self.scale).round() as i32)
    }

    fn scrollbar_gutter(&self) -> i32 {
        if self.cfg.scrollbar { self.px(5).max(3) } else { 0 }
    }

    fn inner_rect(&self, rect: Rect) -> Rect {
        let c = content_rect(rect, self.pad_px());
        let g = self.scrollbar_gutter();
        Rect::new(c.x, c.y, (c.w - g).max(0), c.h)
    }

    /// Ask the compositor to blur behind the surface when translucent,
    /// via ext-background-effect-v1. NULL region removes the effect.
    fn update_background_blur(&self) {
        let Some(effect) = &self._bg_effect else { return };
        if self.renderer.theme.alpha < 255 && self.width > 0 && self.height > 0 {
            let region = self._compositor.create_region(&self.qh, ());
            region.add(0, 0, self.width, self.height);
            effect.set_blur_region(Some(&region));
            region.destroy();
        } else {
            effect.set_blur_region(None);
        }
    }

    fn update_opaque_region(&self, bw: i32, bh: i32) {
        if self.renderer.theme.alpha == 255 && bw > 0 && bh > 0 {
            let region = self._compositor.create_region(&self.qh, ());
            region.add(0, 0, bw, bh);
            self.surface.set_opaque_region(Some(&region));
            region.destroy();
        } else {
            self.surface.set_opaque_region(None);
        }
    }

    fn rebuild_buffer(&mut self) {
        if self.width <= 0 || self.height <= 0 {
            return;
        }
        let (bw, bh) = self.buf_size();
        if bw <= 0 || bh <= 0 {
            return;
        }
        // Retire buffers with stale dimensions; busy ones are destroyed when the
        // compositor releases them. Same-size busy buffers stay usable for the
        // compositor and a second buffer is allocated when a redraw needs one.
        let mut i = 0;
        while i < self.buffers.len() {
            let stale = self.buffers[i].width != bw || self.buffers[i].height != bh;
            if stale {
                if self.buffers[i].busy {
                    self.buffers[i].retired = true;
                    i += 1;
                } else {
                    let b = self.buffers.remove(i);
                    b.buffer.destroy();
                }
            } else {
                self.buffers[i].retired = false;
                i += 1;
            }
        }
        if self.use_viewport_scale {
            self.surface.set_buffer_scale(1);
            if let Some(vp) = &self.viewport {
                vp.set_destination(self.width, self.height);
            }
        } else {
            self.surface.set_buffer_scale(self.scale.round().max(1.0) as i32);
        }
        self.update_opaque_region(bw, bh);
        self.update_background_blur();
        self.pane_sigs.clear();
        self.frame_clean = false;
        self.needs_render = true;
    }

    fn should_show_tab_bar(&self) -> bool {
        use crate::config::TabBarPref;
        match self.cfg.tab_bar {
            TabBarPref::Always => true,
            TabBarPref::Never => false,
            TabBarPref::Auto => {
                if !self.decor_configured {
                    return true;
                }
                if !self.decor_server_side {
                    return true;
                }
                self.tabs.len() > 1
            }
        }
    }

    fn update_chrome(&mut self) {
        self.base_tab_h = (self.renderer.fonts.cell_h as i32 + self.px(8)).max(self.px(20));
        self.tab_bar_h = if self.should_show_tab_bar() { self.base_tab_h } else { 0 };
    }

    fn status_bar_text(&self) -> Option<String> {
        if let Some(c) = &self.pending_confirm {
            return Some(match c {
                PendingConfirm::CloseWindow => "Close window? [y]es / [n]o".into(),
                PendingConfirm::ClosePane(_) => "Close pane? [y]es / [n]o".into(),
                PendingConfirm::CloseTab(_) => "Close tab? [y]es / [n]o".into(),
                PendingConfirm::CloseOtherPanes(_) => "Close other panes? [y]es / [n]o".into(),
                PendingConfirm::CloseOtherTabs(_) => "Close other tabs? [y]es / [n]o".into(),
            });
        }
        if self.search_mode {
            if self.search_query.is_empty() {
                return Some("/".into());
            }
            if let Some(err) = &self.search_error {
                return Some(format!("/ {}  [invalid regex: {}]", self.search_query, err));
            }
            let count = if self.search_matches == 0 {
                "no matches".to_string()
            } else {
                format!("{}/{}", self.search_index + 1, self.search_matches)
            };
            let mut flags = String::new();
            if self.search_regex { flags.push_str(" re"); }
            if self.search_case { flags.push_str(" Aa"); }
            if self.search_word { flags.push_str(" word"); }
            if flags.is_empty() {
                return Some(format!("/ {}  [{}]", self.search_query, count));
            }
            return Some(format!("/ {}  [{}] [{}]", self.search_query, count, flags.trim()));
        }
        if self.copy_mode {
            let p = self.copy_pos;
            return Some(format!("copy mode  {}:{}  [v] block  [y] copy  [q] quit", p.0, p.1));
        }
        if let Some(dead) = self.kb.dead_pending() {
            return Some(format!("dead key: {}", dead));
        }
        if let Some(link) = &self.hover_link {
            return Some(format!("link: {}", link));
        }
        if let Some((msg, until)) = &self.status_msg {
            if now_ms(self.start) <= *until {
                return Some(msg.clone());
            }
        }
        None
    }

    fn relayout(&mut self) {
        self.update_chrome();
        let (bw, bh) = self.buf_size();
        let area = self.pane_area(bw, bh);
        let cw = self.renderer.cell_w();
        let ch = self.renderer.cell_h();
        let mut updates: Vec<(u64, usize, usize)> = Vec::new();
        let mut active_map: HashMap<u64, Rect> = HashMap::new();
        let pane_gap = self.px(self.cfg.pane_gap);
        for (ti, tab) in self.tabs.iter().enumerate() {
            let mut map = HashMap::new();
            if tab.zoomed {
                map.insert(tab.focus, area);
            } else {
                layout_node(&tab.root, area, &mut map, pane_gap);
            }
            if ti == self.active_tab {
                active_map = map.clone();
            }
            if cw > 0 && ch > 0 {
                for (id, r) in map {
                    let inner = self.inner_rect(r);
                    let cols = ((inner.w.max(0) as usize) / cw).max(1);
                    let rows = ((inner.h.max(0) as usize) / ch).max(1);
                    if let Some(p) = self.panes.get_mut(&id) {
                        p.term.set_cell_pixels(cw as u16, ch as u16);
                        if p.term.cols() != cols || p.term.rows() != rows {
                            updates.push((id, cols, rows));
                        }
                    }
                }
            }
        }
        self.pane_rects = active_map;
        if cw > 0 && ch > 0 {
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
        self.needs_render = true;
    }

    fn on_configure(&mut self) {
        // Configure width/height of 0 means "client chooses"; keep current size.
        let (w, h) = match self.pending_size.take() {
            Some((w, h)) if w > 0 && h > 0 => (w.clamp(200, 16384), h.clamp(100, 16384)),
            _ => (self.width, self.height),
        };
        let first = !self.configured;
        self.configured = true;
        if first || w != self.width || h != self.height {
            self.width = w.clamp(200, 16384);
            self.height = h.clamp(100, 16384);
            self.relayout();
        }
        self.rebuild_buffer();
        self.needs_render = true;
    }

    fn pane_grid_size(&self) -> (usize, usize) {
        let cw = self.renderer.cell_w();
        let ch = self.renderer.cell_h();
        let (bw, bh) = self.buf_size();
        let area = self.pane_area(bw, bh);
        let c = self.inner_rect(area);
        let cols = ((c.w.max(0) as usize) / cw.max(1)).max(1);
        let rows = ((c.h.max(0) as usize) / ch.max(1)).max(1);
        (cols, rows)
    }

    fn spawn_pane(&mut self) -> Option<u64> {
        let cwd = self.focus_pane()
            .and_then(|p| {
                p.osc_cwd
                    .clone()
                    .or_else(|| proc_cwd(p.pty.pid))
                    .or_else(|| p.cwd.clone())
            })
            .or_else(|| self.tabs.get(self.active_tab).and_then(|t| t.cwd.clone()))
            .or_else(|| self.cfg.cwd.clone());
        self.spawn_pane_with(cwd.as_deref(), None)
    }

    fn spawn_pane_with(&mut self, cwd: Option<&str>, command: Option<&str>) -> Option<u64> {
        let (cw, ch) = (self.renderer.cell_w(), self.renderer.cell_h());
        let (cols, rows) = self.pane_grid_size();
        match Pane::new(cols, rows, cw as u16, ch as u16, &self.cfg, cwd, command, None) {
            Ok(mut p) => {
                p.term.set_theme_colors(self.renderer.theme.fg, self.renderer.theme.bg);
                let id = self.next_pane_id;
                self.next_pane_id += 1;
                self.panes.insert(id, p);
                Some(id)
            }
            Err(e) => {
                eprintln!("vesper: spawn shell: {}", e);
                None
            }
        }
    }

    fn new_tab(&mut self) {
        let Some(id) = self.spawn_pane() else { return };
        let cwd = self.panes.get(&id).and_then(|p| p.cwd.clone());
        self.tabs.push(Tab { root: Node::Leaf(id), focus: id, cwd, zoomed: false, custom_title: None });
        self.last_tab = Some(self.active_tab);
        self.active_tab = self.tabs.len() - 1;
        self.reset_modal();
        self.relayout();
    }

    fn split_focused(&mut self, axis: Axis) {
        let fid = self.focus_id();
        self.split_pane_at(fid, axis);
    }

    fn split_pane_at(&mut self, fid: u64, axis: Axis) {
        if fid == 0 || !self.panes.contains_key(&fid) {
            return;
        }
        let Some(new_id) = self.spawn_pane() else { return };
        self.split_existing_with(fid, new_id, axis);
    }

    fn split_existing_with(&mut self, fid: u64, new_id: u64, axis: Axis) {
        let Some(tab_idx) = self.tabs.iter().position(|t| node_contains(&t.root, fid)) else {
            if let Some(p) = self.panes.remove(&new_id) {
                drop(p);
            }
            return;
        };
        let tab = &mut self.tabs[tab_idx];
        if split_leaf(&mut tab.root, fid, axis, new_id) {
            tab.focus = new_id;
            tab.zoomed = false;
            self.active_tab = tab_idx;
            self.relayout();
        } else if let Some(p) = self.panes.remove(&new_id) {
            drop(p);
        }
    }

    fn split_auto(&mut self) {
        let axis = if self.auto_split_horizontal { Axis::LeftRight } else { Axis::TopBottom };
        self.auto_split_horizontal = !self.auto_split_horizontal;
        self.split_focused(axis);
    }

    fn divider_at(&self, px: f64, py: f64) -> Option<(Vec<bool>, Axis)> {
        let tab = self.tabs.get(self.active_tab)?;
        let (bw, bh) = self.buf_size();
        let area = self.pane_area(bw, bh);
        let tol = self.px(6).max(5) as f64;
        let mut path = Vec::new();
        split_hit(&tab.root, area, px, py, tol, &mut path, self.px(self.cfg.pane_gap))
    }

    fn update_pane_drag(&mut self, px: f64, py: f64) {
        let Some(src) = self.pane_drag.as_ref().map(|d| d.src) else { return };
        let hit = self.pane_at(px, py).filter(|t| *t != src);
        let (target, zone) = match hit {
            Some(id) => match self.pane_rects.get(&id).copied() {
                Some(rect) => (Some(id), Some(drop_zone(rect, px, py))),
                None => (None, None),
            },
            None => (None, None),
        };
        let mut changed = false;
        if let Some(d) = self.pane_drag.as_mut() {
            if d.target != target || d.zone != zone {
                d.target = target;
                d.zone = zone;
                changed = true;
            }
        }
        if changed {
            self.needs_render = true;
        }
    }

    fn finish_pane_drag(&mut self) {
        let Some(d) = self.pane_drag.take() else { return };
        let (Some(target), Some(zone)) = (d.target, d.zone) else { return };
        if d.src == target || !self.panes.contains_key(&d.src) || !self.panes.contains_key(&target) {
            return;
        }
        if zone == DropZone::Swap {
            self.swap_panes(d.src, target);
            return;
        }
        let Some(root) = self.tabs.get(self.active_tab).map(|t| t.root.clone()) else { return };
        if !node_contains(&root, d.src) || !node_contains(&root, target) {
            return;
        }
        let Some(mut rest) = remove_leaf(root, d.src) else { return };
        if !node_contains(&rest, target) || !dock_leaf(&mut rest, target, d.src, zone) {
            return;
        }
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.root = rest;
            tab.focus = d.src;
        }
        self.clear_urgency(d.src);
        self.relayout();
        self.needs_render = true;
    }

    fn focus_follow_at(&mut self, px: f64, py: f64) {
        if !self.cfg.focus_follow_mouse
            || self.pointer_down
            || self.scrollbar_drag.is_some()
            || self.tab_drag.is_some()
            || self.pane_drag.is_some()
            || self.split_drag.is_some()
            || self.pending_confirm.is_some()
            || self.palette.is_some()
            || self.cheatsheet
            || self.search_mode
            || self.copy_mode
            || self.url_mode
            || self.action_menu.is_some()
            || self.tab_menu.is_some()
            || self.nav_menu.is_some()
            || self.prefs.is_some()
            || self.notifications_state.is_some()
            || self.tab_rename.is_some()
            || self.error_panel.is_some()
            || self.fatal_error.is_some()
        {
            return;
        }
        if self.tab_bar_h > 0 && (py as i32) < self.tab_bar_h {
            return;
        }
        let Some(id) = self.pane_at(px, py) else { return };
        if self.tabs.get(self.active_tab).map(|t| t.focus) == Some(id) {
            return;
        }
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.focus = id;
        }
        self.clear_urgency(id);
        self.cursor_on = true;
        self.blink_at = now_ms(self.start) + 530;
        self.needs_render = true;
    }

    fn swap_panes(&mut self, src: u64, target: u64) -> bool {
        if src == target || !self.panes.contains_key(&src) || !self.panes.contains_key(&target) {
            return false;
        }
        let Some(tab) = self.tabs.get_mut(self.active_tab) else { return false };
        swap_leaves(&mut tab.root, src, target);
        tab.focus = src;
        self.relayout();
        self.needs_render = true;
        true
    }

    fn drag_split_to(&mut self, px: f64, py: f64) {
        let Some(d) = self.split_drag.as_ref() else { return };
        let path = d.path.clone();
        let (bw, bh) = self.buf_size();
        let area = self.pane_area(bw, bh);
        let gap = self.px(self.cfg.pane_gap);
        let Some(tab) = self.tabs.get_mut(self.active_tab) else { return };
        if apply_split_drag(&mut tab.root, area, &path, px, py, gap) {
            self.relayout();
        }
    }

    fn execute_pending_confirm(&mut self, pc: PendingConfirm) {
        match pc {
            PendingConfirm::CloseWindow => self.running = false,
            PendingConfirm::ClosePane(id) => self.close_pane(id),
            PendingConfirm::CloseTab(idx) => self.close_tab(idx),
            PendingConfirm::CloseOtherPanes(focus) => {
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    if node_contains(&tab.root, focus) {
                        tab.focus = focus;
                    }
                }
                self.close_other_panes();
            }
            PendingConfirm::CloseOtherTabs(keep) => {
                if keep < self.tabs.len() {
                    self.select_tab(keep);
                }
                self.close_other_tabs();
            }
        }
        self.relayout();
        self.needs_render = true;
    }

    fn request_close_pane(&mut self, id: u64) {
        if self.cfg.confirm_close {
            self.pending_confirm = Some(PendingConfirm::ClosePane(id));
            self.relayout();
            self.needs_render = true;
        } else {
            self.close_pane(id);
        }
    }

    fn request_close_tab(&mut self, idx: usize) {
        if self.cfg.confirm_close {
            self.pending_confirm = Some(PendingConfirm::CloseTab(idx));
            self.relayout();
            self.needs_render = true;
        } else {
            self.close_tab(idx);
        }
    }

    fn request_close_other_panes(&mut self) {
        let focus = self.focus_id();
        let Some(tab) = self.tabs.get(self.active_tab) else { return };
        let mut leaves = Vec::new();
        leaves_of(&tab.root, &mut leaves);
        if !leaves.iter().any(|id| *id != focus) {
            self.set_status("no other panes".into(), 1600);
            return;
        }
        if self.cfg.confirm_close {
            self.pending_confirm = Some(PendingConfirm::CloseOtherPanes(focus));
            self.relayout();
            self.needs_render = true;
        } else {
            self.close_other_panes();
        }
    }

    fn request_close_other_tabs(&mut self, keep: usize) {
        if self.tabs.len() <= 1 || keep >= self.tabs.len() {
            return;
        }
        if self.cfg.confirm_close {
            self.pending_confirm = Some(PendingConfirm::CloseOtherTabs(keep));
            self.relayout();
            self.needs_render = true;
        } else {
            if keep != self.active_tab {
                self.select_tab(keep);
            }
            self.close_other_tabs();
        }
    }

    fn select_all(&mut self) {
        let Some(p) = self.focus_pane_mut() else { return };
        let sb = p.term.scrollback.len();
        let rows = p.term.rows();
        let cols = p.term.cols();
        if rows == 0 || cols == 0 {
            return;
        }
        let start = (0, 0);
        let end = (sb + rows - 1, cols - 1);
        p.selection = Some(Selection::ordered(start, end));
        p.select_block = false;
        p.selecting = false;
        p.scroll_offset = 0;
        self.selection_committed();
        if self.cfg.copy_on_select {
            let p = self.focus_pane().unwrap();
            if let Some(sel) = p.selection {
                let text = p.selected_text(sel);
                if !text.is_empty() {
                    self.set_clipboard(text.into_bytes());
                }
            }
        }
        self.needs_render = true;
    }

    fn clear_scrollback(&mut self) {
        let Some(p) = self.focus_pane_mut() else { return };
        p.term.clear_scrollback();
        p.scroll_offset = 0;
        p.selection = None;
        p.selecting = false;
        self.needs_render = true;
    }

    fn reset_terminal(&mut self) {
        let Some(p) = self.focus_pane_mut() else { return };
        p.term.reset_full();
        p.parser = vte::Parser::new();
        p.scroll_offset = 0;
        p.selection = None;
        p.selecting = false;
        p.title.clear();
        self.relayout();
        self.needs_render = true;
    }

    fn jump_prompt(&mut self, forward: bool) {
        self.jump_prompt_filtered(forward, false);
    }

    fn jump_prompt_failed(&mut self, forward: bool) {
        self.jump_prompt_filtered(forward, true);
    }

    fn jump_prompt_filtered(&mut self, forward: bool, failed_only: bool) {
        let id = self.focus_id();
        let Some((line, status)) = self.panes.get(&id).and_then(|p| {
            let sb = p.term.scrollback.len();
            let view_top = sb.saturating_sub(p.scroll_offset.min(sb));
            let entries = p.term.prompt_entries();
            let e = crate::term::prompt_entry_target(&entries, view_top, forward, failed_only)?;
            let idx = entries
                .iter()
                .position(|x| x.prompt_line == e.prompt_line && x.end_line == e.end_line)
                .unwrap_or(0)
                + 1;
            let mut label = format!("prompt {}/{}", idx, entries.len());
            if let Some(cwd) = &e.cwd {
                let short = cwd.trim_end_matches('/').rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(cwd);
                label.push_str(&format!(" [{}]", fit_text(short, 18)));
            }
            if let Some(cmd) = &e.cmdline {
                let first = cmd.lines().next().unwrap_or("").trim();
                if !first.is_empty() {
                    label.push_str(": ");
                    label.push_str(&fit_text(first, 40));
                }
            }
            if e.failed() {
                if let Some(code) = e.exit_code {
                    label.push_str(&format!(" (exit {})", code));
                }
            }
            if let Some(ms) = e.duration_ms() {
                if ms > 0 {
                    label.push_str(&format!(" [{} ms]", ms));
                }
            }
            Some((e.prompt_line, label))
        }) else {
            return;
        };
        if let Some(p) = self.panes.get_mut(&id) {
            let sb = p.term.scrollback.len();
            p.scroll_offset = sb.saturating_sub(line);
        }
        self.set_status(status, 2400);
        self.needs_render = true;
    }

    fn jump_prompt_edge(&mut self, latest: bool) {
        let id = self.focus_id();
        let Some((line, status)) = self.panes.get(&id).and_then(|p| {
            let entries = p.term.prompt_entries();
            let e = if latest { entries.last() } else { entries.first() }?;
            let idx = if latest { entries.len() } else { 1 };
            let mut label = format!("prompt {}/{}", idx, entries.len());
            if let Some(cmd) = &e.cmdline {
                let first = cmd.lines().next().unwrap_or("").trim();
                if !first.is_empty() {
                    label.push_str(": ");
                    label.push_str(&fit_text(first, 40));
                }
            }
            if e.failed() {
                if let Some(code) = e.exit_code {
                    label.push_str(&format!(" (exit {})", code));
                }
            }
            Some((e.prompt_line, label))
        }) else {
            return;
        };
        if let Some(p) = self.panes.get_mut(&id) {
            let sb = p.term.scrollback.len();
            p.scroll_offset = sb.saturating_sub(line);
        }
        self.set_status(status, 2400);
        self.needs_render = true;
    }

    fn move_tab_to(&mut self, from: usize, to: usize) {
        let n = self.tabs.len();
        if n < 2 || from >= n || to >= n || from == to {
            return;
        }
        let active = self.active_tab.min(n - 1);
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active_tab = if active == from {
            to
        } else if from < active && to >= active {
            active - 1
        } else if from > active && to <= active {
            active + 1
        } else {
            active
        };
        self.relayout();
        self.needs_render = true;
        self.set_status(format!("tab {}/{}", to + 1, n), 1400);
    }

    fn move_tab_delta(&mut self, delta: i32) {
        let n = self.tabs.len();
        if n < 2 {
            return;
        }
        let from = self.active_tab.min(n - 1);
        let to = (from as i32 + delta).clamp(0, n as i32 - 1) as usize;
        if to == from {
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active_tab = to;
        self.relayout();
        self.needs_render = true;
        self.set_status(format!("tab {}/{}", to + 1, n), 1400);
    }

    fn copy_current_line(&mut self) {
        let id = self.focus_id();
        let text = self.panes.get(&id).map(|p| {
            let line = p.term.scrollback.len() + p.term.cursor().1;
            p.term.line_text(line)
        }).unwrap_or_default();
        if text.is_empty() {
            self.set_status("current line is empty".into(), 1800);
        } else {
            self.set_clipboard(text.as_bytes().to_vec());
            self.set_status(format!("copied line: {}", fit_text(text.trim(), 40)), 2000);
        }
    }

    fn prompt_copy_cwd(&mut self) {
        let id = self.focus_id();
        let cwd = self.panes.get(&id).and_then(|p| {
            p.term.prompt_entries().into_iter().rev().find_map(|e| e.cwd.filter(|c| !c.trim().is_empty()))
        });
        match cwd {
            Some(c) => {
                self.set_clipboard(c.as_bytes().to_vec());
                self.set_status(format!("copied cwd: {}", fit_text(c.trim(), 48)), 2000);
            }
            None => self.set_status("no prompt cwd recorded".into(), 2000),
        }
    }

    fn close_other_panes(&mut self) {
        let focus = self.focus_id();
        let Some(tab) = self.tabs.get(self.active_tab) else { return };
        let mut leaves = Vec::new();
        leaves_of(&tab.root, &mut leaves);
        let others: Vec<u64> = leaves.into_iter().filter(|id| *id != focus).collect();
        for id in &others {
            self.close_pane(*id);
        }
        self.needs_render = true;
        if !others.is_empty() {
            self.set_status(format!("closed {} other pane(s)", others.len()), 1800);
        }
    }

    fn close_other_tabs(&mut self) {
        let mut closed = 0usize;
        while self.tabs.len() > 1 {
            let target = if self.active_tab == 0 { 1 } else { 0 };
            let Some(tab) = self.tabs.get(target) else { break };
            let mut leaves = Vec::new();
            leaves_of(&tab.root, &mut leaves);
            for id in leaves {
                self.close_pane(id);
            }
            closed += 1;
            if self.tabs.len() > 1 && self.active_tab >= self.tabs.len() {
                self.active_tab = self.tabs.len() - 1;
            }
        }
        self.relayout();
        self.needs_render = true;
        if closed > 0 {
            self.set_status(format!("closed {} other tab(s)", closed), 1800);
        }
    }

    fn search_history_nav(&mut self, older: bool) {
        if self.search_history.is_empty() {
            return;
        }
        let idx = match (self.search_history_idx, older) {
            (None, true) => 0,
            (None, false) => return,
            (Some(i), true) => (i + 1).min(self.search_history.len() - 1),
            (Some(i), false) => i.saturating_sub(1),
        };
        self.search_history_idx = Some(idx);
        self.search_query = self.search_history[idx].clone();
        self.search_cursor = self.search_query.chars().count();
        self.search_query_changed();
        self.needs_render = true;
    }

    fn toggle_dnd(&mut self) {
        self.dnd = !self.dnd;
        self.set_status(format!("do not disturb: {}", if self.dnd { "on" } else { "off" }), 2000);
        self.needs_render = true;
    }

    fn jump_mark(&mut self, forward: bool) {
        let id = self.focus_id();
        let Some(p) = self.panes.get(&id) else { return };
        let sb = p.term.scrollback.len();
        let view_top = sb.saturating_sub(p.scroll_offset.min(sb));
        let Some(line) = crate::term::mark_jump_target(&p.term.marks, view_top, forward) else { return };
        if let Some(p) = self.panes.get_mut(&id) {
            p.scroll_offset = sb.saturating_sub(line);
        }
        self.set_status(format!("mark line {}", line + 1), 1800);
        self.needs_render = true;
    }

    fn new_session_window(&mut self) {
        let name = next_session_name();
        self.spawn_session_window(&name);
    }

    fn spawn_session_window(&mut self, name: &str) {
        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                self.set_status(format!("session window failed: {}", e), 3000);
                return;
            }
        };
        let cwd = self
            .focus_pane()
            .and_then(|p| {
                p.osc_cwd
                    .clone()
                    .or_else(|| proc_cwd(p.pty.pid))
                    .or_else(|| p.cwd.clone())
            })
            .or_else(|| self.tabs.get(self.active_tab).and_then(|t| t.cwd.clone()))
            .or_else(|| self.cfg.cwd.clone());
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--session").arg(name);
        if let Some(cwd) = cwd {
            if std::path::Path::new(&cwd).is_dir() {
                cmd.arg("--cwd").arg(cwd);
            }
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        match cmd.spawn() {
            Ok(_) => self.set_status(format!("opened session window {}", name), 2500),
            Err(e) => self.set_status(format!("session window failed: {}", e), 3000),
        }
        self.needs_render = true;
    }

    fn show_sessions(&mut self) {
        match crate::session::list_sessions_default() {
            Ok(list) if !list.is_empty() => {
                self.error_panel = Some(ErrorPanel { title: "Sessions".into(), message: list.join("\n") });
                self.needs_render = true;
            }
            Ok(_) => self.set_status("no daemon sessions".into(), 2200),
            Err(_) => self.set_status("session daemon not running".into(), 2200),
        }
    }

    fn open_session_palette(&mut self) {
        let list = match crate::session::list_sessions_default() {
            Ok(l) => l,
            Err(_) => {
                self.set_status("session daemon not running".into(), 2200);
                return;
            }
        };
        let mut sessions = Vec::new();
        for line in list {
            let mut it = line.split_whitespace();
            if it.next() != Some("SESSION") {
                continue;
            }
            let Some(name) = it.next() else { continue };
            let hint = it.collect::<Vec<_>>().join(" ");
            sessions.push((name.to_string(), hint));
        }
        if sessions.is_empty() {
            self.set_status("no daemon sessions".into(), 2200);
            return;
        }
        self.palette = Some(PaletteState {
            query: String::new(),
            cursor: 0,
            selected: 0,
            edit: None,
            edit_error: None,
            mode: PaletteMode::Sessions,
            sessions,
        });
        self.needs_render = true;
    }

    fn jump_prompt_output(&mut self, forward: bool) {
        let id = self.focus_id();
        let Some((line, status)) = self.panes.get(&id).and_then(|p| {
            let sb = p.term.scrollback.len();
            let view_top = sb.saturating_sub(p.scroll_offset.min(sb));
            let entries = p.term.prompt_entries();
            let e = crate::term::prompt_output_target(&entries, view_top, forward)?;
            let out_line = e.output_line?;
            let mut label = format!("output line {}", out_line);
            if let Some(cmd) = &e.cmdline {
                let first = cmd.lines().next().unwrap_or("").trim();
                if !first.is_empty() {
                    label.push_str(": ");
                    label.push_str(&fit_text(first, 40));
                }
            }
            Some((out_line, label))
        }) else {
            return;
        };
        if let Some(p) = self.panes.get_mut(&id) {
            let sb = p.term.scrollback.len();
            p.scroll_offset = sb.saturating_sub(line);
        }
        self.set_status(status, 2400);
        self.needs_render = true;
    }

    fn prompt_copy_output(&mut self) {
        let id = self.focus_id();
        let out = self.panes.get(&id).and_then(|p| {
            p.term.prompt_entries().iter().rev().find_map(|e| {
                let text = p.term.prompt_output_text(e);
                if text.trim().is_empty() { None } else { Some(text) }
            })
        });
        match out {
            Some(text) => {
                let lines = text.lines().count();
                self.set_clipboard(text.into_bytes());
                self.set_status(format!("copied output ({} lines)", lines), 2200);
            }
            None => self.set_status("no command output recorded".into(), 2200),
        }
    }

    fn prompt_copy_command(&mut self) {
        let id = self.focus_id();
        let cmd = self.panes.get(&id).and_then(|p| {
            p.term
                .prompt_entries()
                .into_iter()
                .rev()
                .find_map(|e| e.cmdline.filter(|c| !c.trim().is_empty()))
        });
        match cmd {
            Some(cmd) => {
                self.set_clipboard(cmd.as_bytes().to_vec());
                let first = cmd.lines().next().unwrap_or("").trim();
                self.set_status(format!("copied command: {}", fit_text(first, 48)), 2200);
            }
            None => self.set_status("no command line recorded".into(), 2200),
        }
    }

    fn close_pane(&mut self, id: u64) {
        let Some(tab_idx) = self.tabs.iter().position(|t| node_contains(&t.root, id)) else { return };
        let mut tab_leaves = Vec::new();
        leaves_of(&self.tabs[tab_idx].root, &mut tab_leaves);
        let is_last = self.tabs.len() == 1 && tab_leaves.len() == 1;
        let failure = self.panes.get(&id).and_then(|p| {
            let code = p.exit_status.filter(|c| *c != 0)?;
            Some((code, p.pty_error.clone()))
        });
        if is_last && (self.cfg.command.is_some() || !self.had_user_input) {
            if let Some((code, err)) = failure {
                let detail = err.map(|e| format!(" ({})", e)).unwrap_or_default();
                let msg = match &self.cfg.command {
                    Some(cmd) => format!("command failed with exit code {}{}: {}", code, detail, cmd),
                    None => format!("shell failed with exit code {}{}", code, detail),
                };
                self.fatal_error = Some(msg);
                self.needs_render = true;
                return;
            }
        }
        let pos = tab_leaves.iter().position(|x| *x == id).unwrap_or(0);
        let sibling = if pos > 0 {
            tab_leaves[pos - 1]
        } else {
            tab_leaves.get(1).copied().unwrap_or(0)
        };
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
                self.reset_modal();
            }
            Some(r) => {
                self.tabs[tab_idx].root = r;
                let mut leaves = Vec::new();
                leaves_of(&self.tabs[tab_idx].root, &mut leaves);
                if leaves.len() <= 1 {
                    self.tabs[tab_idx].zoomed = false;
                }
                if self.tabs[tab_idx].focus == id || !self.panes.contains_key(&self.tabs[tab_idx].focus) {
                    self.tabs[tab_idx].focus = if leaves.contains(&sibling) {
                        sibling
                    } else {
                        leaves.first().copied().unwrap_or(0)
                    };
                }
                if self.action_menu.is_some() {
                    self.action_menu = None;
                    self.needs_render = true;
                }
            }
        }
        self.held = None;
        self.click_count = 0;
        self.relayout();
    }

    fn reorder_tab_drag(&mut self, px: f64) {
        let len = self.tabs.len();
        if len < 2 { return; }
        let (hits, _plus) = self.tab_layout();
        let mut pos = len;
        for h in &hits {
            if px < (h.tab.x + h.tab.w / 2) as f64 {
                pos = h.idx;
                break;
            }
        }
        let Some(td) = self.tab_drag.as_ref() else { return };
        let src = td.src;
        if src >= len { return; }
        let mut ins = pos;
        if ins > src { ins -= 1; }
        ins = ins.min(len - 1);
        if ins == src { return; }
        let tab = self.tabs.remove(src);
        self.tabs.insert(ins, tab);
        self.active_tab = ins;
        if let Some(t) = self.tab_drag.as_mut() {
            t.src = ins;
        }
        self.relayout();
    }

    fn fork_detached_window(
        &mut self,
        det_panes: HashMap<u64, Pane>,
        detached_tab: Tab,
        next_pane_id: u64,
    ) -> Result<(), (HashMap<u64, Pane>, Tab)> {
        let cfg = self.cfg.clone();
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            let old_fd = self.conn.as_fd().as_raw_fd();
            unsafe {
                libc::close(old_fd);
            }
            self.panes.clear();
            self.tabs.clear();
            self.portal = None;
            let initial = DetachedWindow { panes: det_panes, tabs: vec![detached_tab], next_pane_id };
            if let Err(e) = run_window(cfg, Some(initial), None) {
                eprintln!("vesper: detached window: {}", e);
            }
            unsafe {
                libc::_exit(0);
            }
        }
        if pid > 0 {
            Ok(())
        } else {
            Err((det_panes, detached_tab))
        }
    }

    fn detach_pane(&mut self) {
        let id = self.focus_id();
        if id == 0 || !self.panes.contains_key(&id) {
            return;
        }
        let tab_idx = self.active_tab;
        let Some(tab) = self.tabs.get(tab_idx).cloned() else { return };
        let mut leaves = Vec::new();
        leaves_of(&tab.root, &mut leaves);
        if self.tabs.len() <= 1 && leaves.len() <= 1 {
            return;
        }
        let orig_active = self.active_tab;
        let Some(pane) = self.panes.remove(&id) else { return };
        let mut det_panes = HashMap::new();
        det_panes.insert(id, pane);
        let detached_tab = Tab {
            root: Node::Leaf(id),
            focus: id,
            cwd: tab.cwd.clone().or_else(|| det_panes.get(&id).and_then(|p| p.cwd.clone())),
            zoomed: false,
            custom_title: None,
        };
        let root = std::mem::replace(&mut self.tabs[tab_idx].root, Node::Leaf(0));
        match remove_leaf(root, id) {
            None => {
                self.tabs.remove(tab_idx);
                if self.tabs.is_empty() {
                    // No panes left in this window: put it back and refuse.
                    self.tabs.insert(tab_idx, tab);
                    self.panes.insert(id, det_panes.remove(&id).unwrap());
                    self.active_tab = orig_active;
                    return;
                }
                if tab_idx < self.active_tab {
                    self.active_tab -= 1;
                }
                if self.active_tab >= self.tabs.len() {
                    self.active_tab = self.tabs.len().saturating_sub(1);
                }
            }
            Some(r) => {
                let t = &mut self.tabs[tab_idx];
                t.root = r;
                t.zoomed = false;
                if t.focus == id || !self.panes.contains_key(&t.focus) {
                    let mut rest = Vec::new();
                    leaves_of(&t.root, &mut rest);
                    t.focus = rest.first().copied().unwrap_or(0);
                }
            }
        }
        self.reset_modal();
        self.relayout();
        self.needs_render = true;
        let _ = self.conn.flush();
        let next_pane_id = self.next_pane_id;
        match self.fork_detached_window(det_panes, detached_tab, next_pane_id) {
            Ok(()) => {}
            Err((mut det_panes, _)) => {
                self.panes.insert(id, det_panes.remove(&id).unwrap());
                self.tabs[tab_idx] = tab;
                self.active_tab = orig_active;
                self.relayout();
                eprintln!("vesper: fork failed for pane detach");
            }
        }
    }

    fn detach_tab(&mut self, idx: usize) {
        if self.tabs.len() <= 1 || idx >= self.tabs.len() { return; }
        let tab = self.tabs.remove(idx);
        let mut ids = Vec::new();
        leaves_of(&tab.root, &mut ids);
        let mut det_panes = HashMap::new();
        for id in ids {
            if let Some(p) = self.panes.remove(&id) {
                det_panes.insert(id, p);
            }
        }
        if idx < self.active_tab {
            self.active_tab -= 1;
        }
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len().saturating_sub(1);
        }
        self.reset_modal();
        self.relayout();
        self.needs_render = true;
        let _ = self.conn.flush();
        let next_pane_id = self.next_pane_id;
        match self.fork_detached_window(det_panes, tab, next_pane_id) {
            Ok(()) => {}
            Err((det_panes, tab)) => {
                self.tabs.insert(idx, tab);
                for (id, p) in det_panes {
                    self.panes.insert(id, p);
                }
                self.active_tab = idx.min(self.tabs.len().saturating_sub(1));
                self.relayout();
                eprintln!("vesper: fork failed for tab detach");
            }
        }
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
        self.reset_modal();
        self.relayout();
    }

    fn merge_tab_into_current(&mut self, idx: usize) {
        let len = self.tabs.len();
        if len < 2 || idx >= len || idx == self.active_tab {
            return;
        }
        let src_tab = self.tabs.remove(idx);
        if idx < self.active_tab {
            self.active_tab -= 1;
        }
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len().saturating_sub(1);
        }
        let src_root = src_tab.root;
        let target = &mut self.tabs[self.active_tab];
        let old_root = std::mem::replace(&mut target.root, Node::Leaf(0));
        target.root = Node::Split {
            axis: Axis::LeftRight,
            ratio: 0.5,
            a: Box::new(old_root),
            b: Box::new(src_root),
        };
        target.zoomed = false;
        self.reset_modal();
        self.relayout();
    }

    fn move_pane_to_tab(&mut self, delta: i32) {
        let len = self.tabs.len();
        if len < 2 {
            return;
        }
        let target = (self.active_tab as i32 + delta).rem_euclid(len as i32) as usize;
        self.move_pane_to_tab_idx(target);
    }

    fn move_pane_to_tab_idx(&mut self, mut target: usize) {
        let len = self.tabs.len();
        if len < 2 || target >= len || target == self.active_tab {
            return;
        }
        let id = self.focus_id();
        if id == 0 || !self.panes.contains_key(&id) {
            return;
        }
        let src = self.active_tab;
        let root = std::mem::replace(&mut self.tabs[src].root, Node::Leaf(0));
        match remove_leaf(root, id) {
            None => {
                self.tabs.remove(src);
                if src < target {
                    target -= 1;
                }
            }
            Some(r) => {
                self.tabs[src].root = r;
                if self.tabs[src].focus == id || !self.panes.contains_key(&self.tabs[src].focus) {
                    let mut leaves = Vec::new();
                    leaves_of(&self.tabs[src].root, &mut leaves);
                    self.tabs[src].focus = leaves.first().copied().unwrap_or(0);
                }
            }
        }
        if target >= self.tabs.len() {
            target = self.tabs.len().saturating_sub(1);
        }
        let tt = &mut self.tabs[target];
        let old_root = std::mem::replace(&mut tt.root, Node::Leaf(0));
        tt.root = Node::Split {
            axis: Axis::LeftRight,
            ratio: 0.5,
            a: Box::new(old_root),
            b: Box::new(Node::Leaf(id)),
        };
        tt.zoomed = false;
        tt.focus = id;
        self.active_tab = target;
        self.reset_modal();
        self.relayout();
    }

    fn open_tab_menu(&mut self, idx: usize, px: f64, py: f64) {
        if idx >= self.tabs.len() {
            return;
        }
        self.action_menu = None;
        let mut items = vec![TabAction::Rename];
        if self.tabs.len() > 1 {
            if idx > 0 {
                items.push(TabAction::MoveLeft);
            }
            if idx + 1 < self.tabs.len() {
                items.push(TabAction::MoveRight);
            }
            if idx != self.active_tab {
                items.push(TabAction::Merge);
            }
            items.push(TabAction::Detach);
            items.push(TabAction::CloseOthers);
        }
        items.push(TabAction::Close);
        self.tab_menu = Some(TabMenu { tab: idx, x: px, y: py, items, selected: 0 });
        self.needs_render = true;
    }

    fn close_tab_menu(&mut self) {
        if self.tab_menu.take().is_some() {
            self.needs_render = true;
        }
    }

    #[allow(clippy::type_complexity)]
    fn tab_menu_layout(&self, bw: i32, bh: i32) -> Option<(Rect, Vec<(Rect, TabAction, String)>)> {
        let m = self.tab_menu.as_ref()?;
        let labels: Vec<String> = m
            .items
            .iter()
            .enumerate()
            .map(|(i, a)| format!("{}. {}", i + 1, m.label(*a)))
            .collect();
        let (menu, rects) = self.layout_popup(bw, bh, m.x as f32, m.y as f32, &labels, self.px(110));
        let rows = rects.into_iter().zip(m.items.iter().copied().zip(labels)).map(|(r, (a, label))| (r, a, label)).collect();
        Some((menu, rows))
    }

    fn tab_menu_hit(&self, px: f64, py: f64) -> Option<(usize, TabAction)> {
        let m = self.tab_menu.as_ref()?;
        let (bw, bh) = self.buf_size();
        let (_menu, rows) = self.tab_menu_layout(bw, bh)?;
        for (r, a, _label) in rows {
            if r.contains(px, py) {
                return Some((m.tab, a));
            }
        }
        None
    }

    fn draw_popup_frame(&mut self, pixels: &mut [u32], bw: usize, bh: usize, full: Rect, menu: Rect) {
        let bg = self.renderer.theme.ui_active_bg;
        let border = self.renderer.theme.border;
        let sh = self.px(2).max(1);
        render::blend_rect(pixels, bw, bh, full, Rect::new(menu.x + sh, menu.y + sh, menu.w, menu.h), 0x000000, 120);
        render::fill_rect_opaque(pixels, bw, bh, full, menu, bg);
        render::draw_border(pixels, bw, bh, full, menu, border, self.px(1).max(1));
    }

    fn draw_popup_text(&mut self, pixels: &mut [u32], bw: usize, bh: usize, row: Rect, text: &str) {
        let fg = self.renderer.theme.ui_active_fg;
        let ch = self.renderer.fonts.cell_h as i32;
        let baseline_off = self.renderer.fonts.baseline;
        let base = row.y + (row.h - ch) / 2 + baseline_off;
        self.renderer.draw_ui_text(pixels, bw, bh, row, row.x, base, text, 0, fg);
    }

    fn layout_popup(&self, bw: i32, bh: i32, x: f32, y: f32, labels: &[String], min_w: i32) -> (Rect, Vec<Rect>) {
        let cw = self.renderer.cell_w().max(1) as i32;
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad_x = self.px(8).max(4);
        let pad_y = self.px(4).max(2);
        let max_chars = labels.iter().map(|s| display_width(s) as i32).max().unwrap_or(8);
        let w = (max_chars * cw + pad_x * 2).max(min_w);
        let row_h = ch + pad_y * 2;
        let h = row_h * labels.len() as i32 + pad_y * 2;
        let mut mx = x.round() as i32;
        let mut my = y.round() as i32;
        if mx + w > bw { mx = (bw - w).max(0); }
        if mx < 0 { mx = 0; }
        if my + h > bh { my = (bh - h).max(0); }
        if my < 0 { my = 0; }
        let menu = Rect::new(mx, my, w, h);
        let rows = (0..labels.len())
            .map(|i| Rect::new(menu.x + pad_x, menu.y + pad_y + i as i32 * row_h, (menu.w - 2 * pad_x).max(1), row_h))
            .collect();
        (menu, rows)
    }

    fn draw_tab_menu(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let Some((menu, rows)) = self.tab_menu_layout(bw as i32, bh as i32) else { return };
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        let selected = self.tab_menu.as_ref().map(|m| m.selected).unwrap_or(0);
        let sel_bg = palette_selected_bg(&self.renderer.theme);
        let accent = self.renderer.theme.accent;
        self.draw_popup_frame(pixels, bw, bh, full, menu);
        for (i, (r, _a, label)) in rows.into_iter().enumerate() {
            if i == selected {
                render::fill_rect_opaque(pixels, bw, bh, full, r, sel_bg);
                render::draw_border(pixels, bw, bh, full, r, accent, self.px(1).max(1));
            } else if r.contains(self.pointer_pos.0, self.pointer_pos.1) {
                render::fill_rect_opaque(pixels, bw, bh, full, r, sel_bg);
            }
            self.draw_popup_text(pixels, bw, bh, r, &label);
        }
    }

    fn handle_tab_menu_key(&mut self, ev: &KeyEvent) {
        if ev.keysym == KEY_Escape {
            self.close_tab_menu();
            return;
        }
        let n = self.tab_menu.as_ref().map(|m| m.items.len()).unwrap_or(0);
        match ev.keysym {
            KEY_Up | KEY_k => {
                if let Some(m) = self.tab_menu.as_mut() {
                    m.selected = wrap_selection(m.selected, n, -1);
                }
                self.needs_render = true;
                return;
            }
            KEY_Down | KEY_j => {
                if let Some(m) = self.tab_menu.as_mut() {
                    m.selected = wrap_selection(m.selected, n, 1);
                }
                self.needs_render = true;
                return;
            }
            KEY_Home => {
                if let Some(m) = self.tab_menu.as_mut() { m.selected = 0; }
                self.needs_render = true;
                return;
            }
            KEY_End => {
                if let Some(m) = self.tab_menu.as_mut() { m.selected = n.saturating_sub(1); }
                self.needs_render = true;
                return;
            }
            KEY_Return | KEY_KP_Enter | KEY_space => {
                if let Some(menu) = self.tab_menu.take() {
                    if let Some(a) = menu.items.get(menu.selected).copied() {
                        self.run_tab_menu_action(menu.tab, a);
                    } else {
                        self.tab_menu = Some(menu);
                    }
                }
                self.needs_render = true;
                return;
            }
            _ => {}
        }
        let choose = menu_choice(ev);
        if let Some(i) = choose {
            if let Some(menu) = self.tab_menu.take() {
                if let Some(a) = menu.items.get(i).copied() {
                    self.run_tab_menu_action(menu.tab, a);
                } else {
                    self.tab_menu = Some(menu);
                }
            }
            self.needs_render = true;
        } else {
            self.close_tab_menu();
        }
    }

    fn run_tab_menu_action(&mut self, tab: usize, action: TabAction) {
        match action {
            TabAction::Rename => self.open_tab_rename(tab),
            TabAction::MoveLeft => if tab > 0 { self.move_tab_to(tab, tab - 1); },
            TabAction::MoveRight => if tab + 1 < self.tabs.len() { self.move_tab_to(tab, tab + 1); },
            TabAction::Merge => self.merge_tab_into_current(tab),
            TabAction::Detach => self.detach_tab(tab),
            TabAction::CloseOthers => {
                if self.tabs.len() > 1 {
                    self.request_close_other_tabs(tab);
                }
            }
            TabAction::Close => self.request_close_tab(tab),
        }
        self.tab_menu = None;
        self.needs_render = true;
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
        self.reset_modal();
        self.tabs[self.active_tab].focus = id;
        self.clear_urgency(id);
        if let Some(p) = self.panes.get_mut(&id) {
            p.term.sync_output = false;
            p.sync_since = None;
            p.dirty = true;
        }
        self.cursor_on = true;
        self.blink_at = now_ms(self.start) + 530;
        // Recompute layout so a zoomed tab shows the newly focused pane.
        self.relayout();
        self.needs_render = true;
    }

    fn focus_direction(&mut self, dir: u32) {
        let cur = self.focus_id();
        let Some(tab) = self.tabs.get(self.active_tab) else { return };
        if tab.zoomed || self.pane_rects.len() < 2 {
            let d = if dir == KEY_Left || dir == KEY_Up { -1 } else { 1 };
            self.cycle_focus(d);
            return;
        }
        let Some(cr) = self.pane_rects.get(&cur).copied() else {
            self.cycle_focus(1);
            return;
        };
        let (cx, cy) = (cr.x + cr.w / 2, cr.y + cr.h / 2);
        let mut best: Option<(i64, u64)> = None;
        for (&id, r) in &self.pane_rects {
            if id == cur {
                continue;
            }
            let (ox, oy) = (r.x + r.w / 2, r.y + r.h / 2);
            let (dx, dy) = (ox - cx, oy - cy);
            let (primary, cross) = match dir {
                KEY_Left if dx < 0 => (-dx, dy.abs()),
                KEY_Right if dx > 0 => (dx, dy.abs()),
                KEY_Up if dy < 0 => (-dy, dx.abs()),
                KEY_Down if dy > 0 => (dy, dx.abs()),
                _ => continue,
            };
            let score = primary as i64 * 4 + cross as i64;
            if best.map(|(s, _)| score < s).unwrap_or(true) {
                best = Some((score, id));
            }
        }
        if let Some((_, id)) = best {
            if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                tab.focus = id;
            }
            self.reset_modal();
            self.clear_urgency(id);
            if let Some(p) = self.panes.get_mut(&id) {
                p.term.sync_output = false;
                p.sync_since = None;
                p.dirty = true;
            }
            self.cursor_on = true;
            self.blink_at = now_ms(self.start) + 530;
            self.relayout();
            self.needs_render = true;
        }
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
        let px = if reset {
            self.cfg.font_px
        } else {
            self.renderer.fonts.px + delta
        };
        let px = px.clamp(crate::font::MIN_FONT_PX, crate::font::MAX_FONT_PX);
        self.renderer.set_px(px, self.scale);
        self.relayout();
        let note = if reset { " (reset)" } else { "" };
        self.set_status(format!("font size {:.1} px{}", px, note), 1600);
        self.needs_render = true;
    }

    /// Change the output scale (fractional protocol or integer fallback).
    fn set_scale(&mut self, new_scale: f32) {
        if self.force_scale.is_some() {
            return;
        }
        let new_scale = if self.use_viewport_scale {
            new_scale.clamp(1.0, 4.0)
        } else {
            new_scale.round().clamp(1.0, 4.0)
        };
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
        let scale = latest_scale(&self.entered_outputs, &self.output_scales)
            .unwrap_or(self.output_scale);
        self.set_scale(scale.max(1) as f32);
        self.update_output_transform();
    }

    fn update_output_transform(&mut self) {
        let t = self
            .entered_outputs
            .iter()
            .find_map(|id| self.output_transforms.get(id).copied())
            .unwrap_or(wl_output::Transform::Normal);
        if self.current_output_transform != t {
            self.current_output_transform = t;
            self.surface.set_buffer_transform(t);
            self.needs_render = true;
        }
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
            self.refresh_url_mode();
        }
    }

    fn scrollbar_metrics(&self, id: u64) -> Option<(i32, i32, i32, i32, i32, usize, usize)> {
        if !self.cfg.scrollbar {
            return None;
        }
        let p = self.panes.get(&id)?;
        let rect = *self.pane_rects.get(&id)?;
        let inner = self.inner_rect(rect);
        let sb = p.term.scrollback.len();
        let rows = p.term.rows();
        if sb == 0 || rows == 0 || inner.h <= 4 || inner.w <= 4 {
            return None;
        }
        let content = content_rect(rect, self.pad_px());
        let sw = self.px(3).max(2);
        let sx = (content.x + content.w - sw).max(inner.x + inner.w);
        let track_h = inner.h;
        let total = (sb + rows) as i64;
        let thumb_h = ((track_h as i64 * rows as i64) / total).max(4).min(track_h as i64) as i32;
        Some((sx, sx + sw, inner.y, track_h, thumb_h, sb, rows))
    }

    fn scrollbar_hit(&self, id: u64, px: f64, py: f64) -> bool {
        let Some((x0, x1, top, h, _, _, _)) = self.scrollbar_metrics(id) else { return false };
        px >= x0 as f64 - 4.0 && px <= x1 as f64 + 4.0 && py >= top as f64 && py <= (top + h) as f64
    }

    fn scrollbar_set_from_y(&mut self, id: u64, py: f64) {
        let Some((_, _, top, track_h, thumb_h, sb, _)) = self.scrollbar_metrics(id) else { return };
        let max_top = (track_h - thumb_h).max(0) as f64;
        if max_top <= 0.0 || sb == 0 {
            return;
        }
        let frac = ((py - top as f64 - thumb_h as f64 / 2.0) / max_top).clamp(0.0, 1.0);
        let view_start = (frac * sb as f64).round() as usize;
        let off = sb.saturating_sub(view_start).min(sb);
        let changed = if let Some(p) = self.panes.get_mut(&id) {
            if p.scroll_offset != off {
                p.scroll_offset = off;
                self.needs_render = true;
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            self.refresh_url_mode();
        }
    }

    fn tab_title(&self, idx: usize) -> String {
        let Some(tab) = self.tabs.get(idx) else { return String::new() };
        let id = tab.focus;
        let Some(p) = self.panes.get(&id) else { return "vesper".into() };
        let base = if let Some(custom) = &tab.custom_title {
            custom.clone()
        } else if !p.title.is_empty() {
            p.title.clone()
        } else if let Some(name) = p.proc_name.as_ref().filter(|s| !s.is_empty()) {
            name.clone()
        } else if let Some(cwd) = &p.cwd {
            std::path::Path::new(cwd)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| cwd.clone())
        } else {
            "vesper".into()
        };
        let base = if let Some(badge) = p.term.badge_text() {
            format!("{} [{}]", base, badge)
        } else {
            base
        };
        let base = if let Some((state, pr)) = p.term.progress {
            let suffix = match state {
                1 => format!(" [{}%]", pr),
                2 => format!(" [err {}%]", pr),
                3 => " […]".to_string(),
                4 => format!(" [paused {}%]", pr),
                _ => String::new(),
            };
            format!("{}{}", base, suffix)
        } else {
            base
        };
        let base = if self.broadcast_input {
            format!("⇄ {}", base)
        } else {
            base
        };
        let base = if self.dnd {
            format!("☾ {}", base)
        } else {
            base
        };
        if p.urgency {
            format!("• {}", base)
        } else {
            base
        }
    }

    fn window_buttons(&self) -> Option<[Rect; 3]> {
        if self.tab_bar_h <= 0 {
            return None;
        }
        if self.decor_configured && self.decor_server_side {
            return None;
        }
        let (bw, _) = self.buf_size();
        let bw = bw.max(1);
        let b = self.px(34).clamp(18, 60).min(bw / 4);
        if b <= 0 {
            return None;
        }
        let h = self.tab_bar_h;
        Some([
            Rect::new(bw - 3 * b, 0, b, h),
            Rect::new(bw - 2 * b, 0, b, h),
            Rect::new(bw - b, 0, b, h),
        ])
    }

    fn menu_button(&self) -> Option<Rect> {
        if self.tab_bar_h <= 0 {
            return None;
        }
        let h = (self.tab_bar_h - self.px(6)).max(self.px(14));
        let w = h.max(self.px(24));
        Some(Rect::new(self.px(4), self.px(3), w, h))
    }

    fn tab_layout(&self) -> (Vec<TabHit>, Rect) {
        let (hits, plus, _overflow) = self.tab_layout_full();
        (hits, plus)
    }

    fn tab_layout_full(&self) -> (Vec<TabHit>, Rect, Option<Rect>) {
        let cw = self.renderer.cell_w() as i32;
        let h = self.tab_bar_h;
        let m = self.px(3);
        let gap = self.px(2).max(1);
        let start_x = self.menu_button().map(|r| r.x + r.w + self.px(4)).unwrap_or_else(|| self.px(4));
        let (bw, _) = self.buf_size();
        let right_limit = self.window_buttons().map(|b| b[0].x).unwrap_or(bw);
        let plus_w = cw + self.px(14);
        let n = self.tabs.len().max(1) as i32;
        let min_w = self.px(84);
        let max_w = self.px(210);
        let widths: Vec<i32> = (0..self.tabs.len())
            .map(|i| {
                let title = self.tab_title(i);
                let ncols = display_width(&title).min(20) as i32;
                (ncols * cw + cw * 3 + self.px(14)).clamp(min_w, max_w)
            })
            .collect();
        let base_avail = (right_limit - start_x - plus_w).max(cw * 2);
        let natural_sum = widths.iter().sum::<i32>() + gap * (widths.len() as i32 - 1).max(0);
        let overflow = widths.len() > 1 && natural_sum > base_avail;
        let ov_w = if overflow { cw + self.px(14) } else { 0 };
        let avail = (right_limit - start_x - plus_w - if overflow { ov_w + gap } else { 0 }).max(cw * 2);
        let slot = ((avail - gap * (n - 1).max(0)) / n).max(1);
        let mut x = start_x;
        let mut hits = Vec::new();
        let min_w = min_w.min(slot);
        let max_w = max_w.min(slot);
        for (i, _) in self.tabs.iter().enumerate() {
            let natural = widths.get(i).copied().unwrap_or(min_w);
            let w = natural.clamp(min_w.max(1), max_w.max(min_w).max(1));
            let tab = Rect::new(x, m, w, (h - m).max(1));
            let close = Rect::new(x + w - cw - self.px(8), m, cw + self.px(8), (h - m).max(1));
            hits.push(TabHit { idx: i, tab, close });
            x += w + gap;
        }
        let overflow_rect = if overflow {
            let width = ov_w.min((right_limit - x - gap).max(cw));
            let r = Rect::new(x.min((right_limit - width - gap).max(0)), m, width.max(cw), (h - m).max(1));
            x = r.x + r.w + gap;
            Some(r)
        } else {
            None
        };
        let plus = Rect::new(x.min((right_limit - plus_w).max(0)), m, plus_w, (h - m).max(1));
        (hits, plus, overflow_rect)
    }

    fn toasts_layout(&self, bw: i32, bh: i32) -> Vec<(Rect, u64)> {
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad = self.px(8);
        let w = self.px(300).min(bw - self.px(20)).max(self.px(160));
        let h = ch * 2 + pad * 2 + self.px(4);
        let top = self.tab_bar_h;
        let mut y = top + self.px(8);
        let mut out = Vec::new();
        for t in self.toasts.iter().rev().take(3) {
            let r = Rect::new(bw - w - self.px(12), y, w, h);
            out.push((r, t.id));
            y += h + self.px(6);
            if y > bh - h { break; }
        }
        out
    }

    fn draw_toasts(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        if self.prefs.is_some() || self.palette.is_some() || self.notifications_state.is_some() || self.pending_confirm.is_some() || self.error_panel.is_some() || self.fatal_error.is_some() {
            return;
        }
        let layout = self.toasts_layout(bw as i32, bh as i32);
        if layout.is_empty() {
            return;
        }
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        let bg = self.renderer.theme.surface2;
        let fg = self.renderer.theme.ui_fg;
        let dim = self.renderer.theme.text_dim;
        let accent = self.renderer.theme.accent;
        let ch = self.renderer.cell_h() as i32;
        let cw = self.renderer.cell_w() as i32;
        for (r, id) in layout {
            let Some(t) = self.toasts.iter().find(|t| t.id == id) else { continue };
            render::blend_rect(pixels, bw, bh, full, full, 0, 0);
            let sh = self.px(2).max(1);
            render::blend_rect(pixels, bw, bh, full, Rect::new(r.x + sh, r.y + sh, r.w, r.h), 0x000000, 110);
            render::fill_rect_opaque(pixels, bw, bh, full, r, bg);
            render::draw_border(pixels, bw, bh, full, r, accent, self.px(1).max(1));
            let pad = self.px(8);
            let maxc = ((r.w - pad * 2 - cw).max(1) / cw) as usize;
            let base = r.y + pad + self.renderer.fonts.baseline;
            self.renderer.draw_ui_text(pixels, bw, bh, r, r.x + pad, base, &fit_text(&t.title, maxc), 0, fg);
            self.renderer.draw_ui_text(pixels, bw, bh, r, r.x + pad, base + ch, &fit_text(&t.body.replace('\n', " "), maxc), 0, dim);
            let close = Rect::new(r.x + r.w - cw - self.px(6), r.y + self.px(4), cw + self.px(4), ch);
            self.renderer.draw_ui_text(pixels, bw, bh, r, close.x, base, "x", 0, if close.contains(self.pointer_pos.0, self.pointer_pos.1) { accent } else { dim });
        }
    }

    fn toasts_hit(&self, px: f64, py: f64) -> Option<u64> {
        let (bw, bh) = self.buf_size();
        for (r, id) in self.toasts_layout(bw, bh) {
            if r.contains(px, py) {
                return Some(id);
            }
        }
        None
    }

    fn tooltip_text_at(&self, px: f64, py: f64) -> Option<String> {
        if let Some(l) = self.error_dialog_layout(self.buf_size().0, self.buf_size().1) {
            let (_, copy, close, fatal, _, _) = l;
            if copy.contains(px, py) { return Some("Copy error text".into()); }
            if close.contains(px, py) { return Some(if fatal { "Close window".into() } else { "Dismiss".into() }); }
        }
        if let Some(l) = self.prefs_layout(self.buf_size().0, self.buf_size().1) {
            if let Some(r) = l.edit_ok {
                if r.contains(px, py) { return Some("Apply setting".into()); }
            }
            if let Some(r) = l.edit_cancel {
                if r.contains(px, py) { return Some("Cancel edit".into()); }
            }
            for (r, c) in &l.color_chips {
                if r.contains(px, py) { return Some(format!("Use #{:06x}", c)); }
            }
            if l.close_btn.contains(px, py) { return Some("Close preferences".into()); }
            if l.reset_btn.contains(px, py) { return Some("Reset setting to default".into()); }
            for (i, r) in l.sidebar_rows.iter().enumerate() {
                if r.contains(px, py) {
                    return prefs_categories().get(i).map(|c| format!("Category: {}", c));
                }
            }
            if let Some(st) = self.prefs.as_ref() {
                for (r, idx) in &l.rows {
                    if r.contains(px, py) {
                        if let Some(&id) = prefs_settings(st.category).get(*idx) {
                            return Some(id.meta().hint.to_string());
                        }
                    }
                }
            }
        }
        if let Some((_panel, _header, close_btn, rows)) = self.notifications_layout(self.buf_size().0, self.buf_size().1) {
            if close_btn.contains(px, py) { return Some("Close notifications".into()); }
            for (r, _idx) in &rows {
                if r.contains(px, py) { return Some("Jump to pane (d DND, Delete removes, c clears all)".into()); }
            }
        }
        if let Some((_panel, _input, ok, cancel)) = self.palette_edit_buttons(self.buf_size().0, self.buf_size().1) {
            if ok.contains(px, py) { return Some("Apply setting".into()); }
            if cancel.contains(px, py) { return Some("Cancel edit".into()); }
        }
        if let Some((row, r)) = self.palette_row_hit(px, py) {
            if let Some(entry) = self.palette_entries().get(row) {
                if r.contains(px, py) { return Some(entry.label.clone()); }
            }
        }
        if let Some((_panel, _q, _buttons, rows)) = self.search_panel_layout(self.buf_size().0, self.buf_size().1) {
            for (r, idx) in rows {
                if r.contains(px, py) { return Some(format!("Match {}", idx + 1)); }
            }
        }
        if self.pending_confirm.is_some() {
            if let Some((_, yes, no, _)) = self.confirm_dialog_layout(self.buf_size().0, self.buf_size().1) {
                if yes.contains(px, py) { return Some("Confirm".into()); }
                if no.contains(px, py) { return Some("Cancel".into()); }
            }
        }
        if let Some((panel, buttons)) = self.copy_toolbar_layout(self.buf_size().0, self.buf_size().1) {
            if panel.contains(px, py) {
                for (r, act, label, _) in buttons {
                    if r.contains(px, py) {
                        let tip = match act {
                            DialogAction::CopyCopy => "Copy selection and exit copy mode",
                            DialogAction::CopyBlock => "Toggle block selection",
                            DialogAction::CopyLinewise => "Toggle linewise selection",
                            DialogAction::CopyEdit => "Edit selection before copying",
                            DialogAction::CopyQuit => "Exit copy mode",
                            _ => label,
                        };
                        return Some(tip.to_string());
                    }
                }
            }
        }
        if self.search_mode {
            if let Some((_panel, _q, buttons, _rows)) = self.search_panel_layout(self.buf_size().0, self.buf_size().1) {
                for (r, act, _label, _) in buttons {
                    if r.contains(px, py) {
                        let tip = match act {
                            DialogAction::SearchToggleCase => "Case sensitive",
                            DialogAction::SearchToggleRegex => "Regular expression",
                            DialogAction::SearchToggleWord => "Whole word",
                            DialogAction::SearchToggleScope => "Search all tabs/panes",
                            DialogAction::SearchPrev => "Previous match",
                            DialogAction::SearchNext => "Next match",
                            DialogAction::SearchClose => "Close search",
                            _ => "Search",
                        };
                        return Some(tip.to_string());
                    }
                }
            }
        }
        if let Some((_panel, _input, ok, cancel)) = self.rename_dialog_layout(self.buf_size().0, self.buf_size().1) {
            if ok.contains(px, py) { return Some("Rename".into()); }
            if cancel.contains(px, py) { return Some("Cancel".into()); }
        }
        if let Some((_panel, copy, cancel)) = self.copy_edit_buttons(self.buf_size().0, self.buf_size().1) {
            if copy.contains(px, py) { return Some("Copy edited text".into()); }
            if cancel.contains(px, py) { return Some("Cancel edit".into()); }
        }
        if self.tab_bar_h > 0 && (py as i32) < self.tab_bar_h {
            if let Some(mb) = self.menu_button() {
                if mb.contains(px, py) { return Some("Menu".into()); }
            }
            let (hits, plus, overflow) = self.tab_layout_full();
            if plus.contains(px, py) { return Some("New tab".into()); }
            if let Some(ov) = overflow {
                if ov.contains(px, py) { return Some("All tabs".into()); }
            }
            for h in hits {
                if h.close.contains(px, py) { return Some("Close tab".into()); }
                if h.tab.contains(px, py) { return Some("Switch tab (drag to reorder/detach, right-click for menu)".into()); }
            }
            if let Some(btns) = self.window_buttons() {
                let names = ["Minimize", "Maximize", "Close window"];
                for (i, b) in btns.iter().enumerate() {
                    if b.contains(px, py) { return Some(names[i].to_string()); }
                }
            }
        }
        None
    }

    fn refresh_hover_hint(&mut self) {
        let (px, py) = self.pointer_pos;
        let hint = if px < 0.0 || py < 0.0 { None } else { self.tooltip_text_at(px, py) };
        if hint != self.hover_hint {
            self.tooltip_shown = false;
            self.hover_since = if hint.is_some() { now_ms(self.start) } else { 0 };
            self.hover_hint = hint;
            self.tooltip_at = (px, py);
        }
    }

    fn draw_tooltip(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        if !self.tooltip_shown {
            return;
        }
        let Some(text) = self.hover_hint.clone() else { return };
        if self.error_panel.is_some()
            || self.fatal_error.is_some()
            || self.pending_confirm.is_some()
            || self.nav_menu.is_some()
            || self.action_menu.is_some()
            || self.tab_menu.is_some()
            || self.tab_rename.is_some()
        {
            return;
        }
        let cw = self.renderer.cell_w().max(1) as i32;
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad = self.px(6);
        let w = display_width(&text) as i32 * cw + pad * 2;
        let h = ch + pad * 2;
        let (mx, my) = self.tooltip_at;
        let mut x = mx as i32 + self.px(12);
        let mut y = my as i32 + self.px(18);
        if x + w > bw as i32 - self.px(4) { x = (bw as i32 - w - self.px(4)).max(0); }
        if y + h > bh as i32 - self.px(4) { y = (bh as i32 - h - self.px(4)).max(0); }
        if x < 0 { x = 0; }
        if y < 0 { y = 0; }
        let r = Rect::new(x, y, w, h);
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        render::fill_rect_opaque(pixels, bw, bh, full, r, self.renderer.theme.ui_active_bg);
        render::draw_border(pixels, bw, bh, full, r, self.renderer.theme.border, self.px(1).max(1));
        self.renderer.draw_ui_text(pixels, bw, bh, r, r.x + pad, r.y + pad + self.renderer.fonts.baseline, &text, 0, self.renderer.theme.ui_active_fg);
    }

    fn draw_palette(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let list = self.palette_entries();
        let Some(state) = self.palette.as_ref() else { return };
        let selected_action = list.get(state.selected).map(|e| e.action);
        let cw = self.renderer.cell_w().max(1) as i32;
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad = self.px(8);
        let row_h = ch + self.px(6);
        let w = self.px(560).min(bw as i32 - self.px(20)).max(self.px(220));
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        let bg = self.renderer.theme.ui_active_bg;
        let fg = self.renderer.theme.ui_active_fg;
        let border = self.renderer.theme.border;
        let dim = self.renderer.theme.text_dim;
        let sel_bg = palette_selected_bg(&self.renderer.theme);
        let pad_x = self.px(8);
        let sh = self.px(2).max(1);
        let baseline_off = self.renderer.fonts.baseline;
        if let Some((panel, edit, ok, cancel)) = self.palette_edit_buttons(bw as i32, bh as i32) {
            let _ = edit;
            let err = state.edit_error.as_ref();
            let Some(e) = state.edit.as_ref() else { return };
            let pad_x = self.px(8);
            let sh = self.px(2).max(1);
            let border = self.renderer.theme.border;
            let accent = self.renderer.theme.accent;
            let base0 = panel.y + pad + baseline_off;
            render::blend_rect(pixels, bw, bh, full, Rect::new(panel.x + sh, panel.y + sh, panel.w, panel.h), 0x000000, 120);
            render::fill_rect_opaque(pixels, bw, bh, full, panel, bg);
            render::draw_border(pixels, bw, bh, full, panel, border, self.px(1).max(1));
            let line = format!("> {} = {}", e.id.name(), text_with_cursor(&e.buffer, e.cursor));
            self.renderer.draw_ui_text(pixels, bw, bh, full, panel.x + pad_x, base0, &line, 0, fg);
            if let Some(e) = err {
                let maxc = ((panel.w - 2 * pad_x).max(1) / cw) as usize;
                let msg = fit_text(e, maxc);
                let base1 = base0 + ch + self.px(4);
                self.renderer.draw_ui_text(pixels, bw, bh, full, panel.x + pad_x, base1, &msg, 0, border);
            }
            for (r, label, primary) in [(ok, "OK", true), (cancel, "Cancel", false)] {
                let hover = r.contains(self.pointer_pos.0, self.pointer_pos.1);
                let fill = if primary { accent } else if hover { self.renderer.theme.surface } else { self.renderer.theme.hairline };
                render::fill_rect_opaque(pixels, bw, bh, full, r, fill);
                let col = if primary { self.renderer.theme.ui_active_fg } else { fg };
                let tw = display_width(label) as i32 * cw;
                self.renderer.draw_ui_text(pixels, bw, bh, r, r.x + (r.w - tw) / 2, r.y + (r.h - ch) / 2 + baseline_off, label, 0, col);
            }
            return;
        }
        let max_rows = 12usize.min(list.len().max(1));
        let h = pad * 2 + row_h * (max_rows as i32 + 1) + ch;
        let x = ((bw as i32 - w) / 2).max(0);
        let y = (self.px(28)).max(self.tab_bar_h / 2).min((bh as i32 - h).max(0));
        render::blend_rect(pixels, bw, bh, full, Rect::new(x + sh, y + sh, w, h), 0x000000, 120);
        render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(x, y, w, h), bg);
        render::draw_border(pixels, bw, bh, full, Rect::new(x, y, w, h), border, self.px(1).max(1));
        let base0 = y + pad + baseline_off;
        let shown_query = text_with_cursor(&state.query, state.cursor);
        let query = match state.mode {
            PaletteMode::Commands => format!("> {}", shown_query),
            PaletteMode::Fonts => format!("> font: {}", shown_query),
            PaletteMode::Presets(id) => format!("> {}: {}", id.name(), shown_query),
            PaletteMode::MoveToTab => format!("> move pane to tab: {}", shown_query),
            PaletteMode::Sessions => format!("> session: {}", shown_query),
        };
        self.renderer.draw_ui_text(pixels, bw, bh, full, x + pad_x, base0, &query, 0, fg);
        let scroll = if state.selected >= max_rows { state.selected + 1 - max_rows } else { 0 };
        for (row, entry) in list.iter().enumerate().skip(scroll).take(max_rows) {
            let ry = y + pad + row_h * (1 + (row - scroll) as i32);
            let r = Rect::new(x + pad_x, ry, w - 2 * pad_x, row_h);
            if row == state.selected {
                render::fill_rect_opaque(pixels, bw, bh, full, r, sel_bg);
                render::draw_border(pixels, bw, bh, full, r, self.renderer.theme.accent, self.px(1).max(1));
            }
            let text = if entry.key_hint.is_empty() {
                entry.label.clone()
            } else {
                format!("{}   [{}]", entry.label, entry.key_hint)
            };
            let base = ry + (row_h - ch) / 2 + baseline_off;
            let maxc = ((r.w / cw).max(1)) as usize;
            let short = fit_text(&text, maxc);
            self.renderer.draw_ui_text(pixels, bw, bh, r, r.x, base, &short, 0, fg);
        }
        if list.is_empty() {
            let ry = y + pad + row_h;
            let r = Rect::new(x + pad_x, ry, w - 2 * pad_x, row_h);
            let base = ry + (row_h - ch) / 2 + baseline_off;
            let maxc = ((r.w / cw).max(1)) as usize;
            self.renderer.draw_ui_text(pixels, bw, bh, r, r.x, base, &fit_text("No matching entries", maxc), 0, dim);
        }
        let footer = palette_footer_hint_for(state.mode, selected_action);
        let footer_y = y + pad + row_h * (1 + max_rows as i32);
        let footer_max = ((w - 2 * pad_x).max(1) / cw) as usize;
        self.renderer.draw_ui_text(pixels, bw, bh, full, x + pad_x, footer_y + baseline_off, &fit_text(footer, footer_max), 0, dim);
    }

    fn search_panel_layout(
        &self,
        bw: i32,
        bh: i32,
    ) -> Option<(Rect, Rect, Vec<(Rect, DialogAction, String, bool)>, Vec<(Rect, usize)>)> {
        if !self.search_mode {
            return None;
        }
        let cw = self.renderer.cell_w().max(1) as i32;
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad = self.px(8);
        let w = self.px(680).min(bw - self.px(20)).max(self.px(280));
        let x = ((bw - w) / 2).max(0);
        let y = (self.tab_bar_h + self.px(8)).min((bh - self.px(80)).max(self.px(8)));
        let row_h = ch + self.px(10);
        let btns = [
            ("Aa", DialogAction::SearchToggleCase, self.search_case),
            (".*", DialogAction::SearchToggleRegex, self.search_regex),
            ("W", DialogAction::SearchToggleWord, self.search_word),
            ("All", DialogAction::SearchToggleScope, self.cfg.search_all),
            ("<", DialogAction::SearchPrev, false),
            (">", DialogAction::SearchNext, false),
            ("x", DialogAction::SearchClose, false),
        ];
        let bw_btn = cw * 3 + self.px(8);
        let mut buttons = Vec::new();
        let mut bx = x + w - pad;
        for (label, action, active) in btns.into_iter().rev() {
            bx -= bw_btn;
            buttons.push((Rect::new(bx, y + pad, bw_btn, row_h), action, label.to_string(), active));
            bx -= self.px(4);
        }
        buttons.reverse();
        let query_rect = Rect::new(x + pad, y + pad, (bx - x - pad).max(cw), row_h);
        let list_top = y + pad * 2 + row_h;
        let mut results = Vec::new();
        if !self.search_results.is_empty() {
            let max_rows = 5usize;
            let n = self.search_results.len();
            let sel = self.search_index.min(n.saturating_sub(1));
            let start = if sel >= max_rows { sel + 1 - max_rows } else { 0 };
            for row in 0..max_rows.min(n - start) {
                let idx = start + row;
                let r = Rect::new(x + pad, list_top + row as i32 * row_h, (w - 2 * pad).max(1), row_h);
                results.push((r, idx));
            }
        }
        let h = pad * 2 + row_h + if results.is_empty() { 0 } else { self.px(1) + results.len() as i32 * row_h };
        let panel = Rect::new(x, y, w, h.max(pad * 2 + row_h));
        Some((panel, query_rect, buttons, results))
    }

    fn draw_search_panel(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let Some((panel, query_rect, buttons, results)) = self.search_panel_layout(bw as i32, bh as i32) else { return };
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        let bg = self.renderer.theme.surface2;
        let fg = self.renderer.theme.ui_fg;
        let accent = self.renderer.theme.accent;
        let border = self.renderer.theme.border;
        let ch = self.renderer.cell_h() as i32;
        let baseline = query_rect.y + (query_rect.h - ch) / 2 + self.renderer.fonts.baseline;
        let sh = self.px(2).max(1);
        render::blend_rect(pixels, bw, bh, full, Rect::new(panel.x + sh, panel.y + sh, panel.w, panel.h), 0x000000, 120);
        render::fill_rect_opaque(pixels, bw, bh, full, panel, bg);
        render::draw_border(pixels, bw, bh, full, panel, self.renderer.theme.hairline, self.px(1).max(1));
        render::draw_border(pixels, bw, bh, full, query_rect, accent, self.px(1).max(1));
        let mut query = format!("/ {}", text_with_cursor(&self.search_query, self.search_cursor));
        if self.search_error.is_some() {
            query.push_str("  [invalid regex]");
        } else if let Some(count) = search_count_label(&self.search_query, self.search_index, self.search_results.len()) {
            query.push_str("  [");
            query.push_str(&count);
            query.push(']');
        }
        let maxc = ((query_rect.w - self.px(4)).max(1) / self.renderer.cell_w().max(1) as i32) as usize;
        self.renderer.draw_ui_text(pixels, bw, bh, query_rect, query_rect.x, baseline, &fit_text(&query, maxc), 0, fg);
        let sel_bg = palette_selected_bg(&self.renderer.theme);
        let dim = self.renderer.theme.text_dim;
        for (r, action, label, active) in buttons {
            let hover = r.contains(self.pointer_pos.0, self.pointer_pos.1);
            let fill = if active { accent } else if hover { sel_bg } else { self.renderer.theme.surface };
            render::fill_rect_opaque(pixels, bw, bh, full, r, fill);
            let col = if active { self.renderer.theme.ui_active_fg } else if matches!(action, DialogAction::SearchClose) { border } else { fg };
            let tw = display_width(&label) as i32 * self.renderer.cell_w() as i32;
            let tx = r.x + (r.w - tw) / 2;
            self.renderer.draw_ui_text(pixels, bw, bh, r, tx, r.y + (r.h - ch) / 2 + self.renderer.fonts.baseline, &label, 0, col);
        }
        if !results.is_empty() {
            let sep_y = query_rect.y + query_rect.h + self.px(4);
            render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(panel.x + self.px(6), sep_y, panel.w - self.px(12), self.px(1).max(1)), self.renderer.theme.hairline);
            for (r, idx) in results {
                if idx == self.search_index {
                    render::fill_rect_opaque(pixels, bw, bh, full, r, sel_bg);
                    render::draw_border(pixels, bw, bh, full, r, accent, self.px(1).max(1));
                } else if r.contains(self.pointer_pos.0, self.pointer_pos.1) {
                    render::blend_rect(pixels, bw, bh, full, r, accent, 35);
                }
                let text = self.search_result_preview(idx);
                let maxc = ((r.w - self.px(6)).max(1) / self.renderer.cell_w().max(1) as i32) as usize;
                let base = r.y + (r.h - ch) / 2 + self.renderer.fonts.baseline;
                self.renderer.draw_ui_text(pixels, bw, bh, r, r.x + self.px(4), base, &fit_text(&text, maxc), 0, if idx == self.search_index { fg } else { dim });
            }
        }
    }

    fn copy_toolbar_layout(&self, bw: i32, bh: i32) -> Option<(Rect, Vec<(Rect, DialogAction, &'static str, bool)>)> {
        if !self.copy_mode || self.copy_edit.is_some() {
            return None;
        }
        let cw = self.renderer.cell_w().max(1) as i32;
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad = self.px(6);
        let items = [
            ("Copy", DialogAction::CopyCopy, false),
            ("Block", DialogAction::CopyBlock, self.copy_block),
            ("Line", DialogAction::CopyLinewise, self.copy_linewise),
            ("Edit", DialogAction::CopyEdit, false),
            ("Quit", DialogAction::CopyQuit, false),
        ];
        let widths: Vec<i32> = items.iter().map(|(s, _, _)| display_width(s) as i32 * cw + self.px(14)).collect();
        let total: i32 = widths.iter().sum::<i32>() + pad * (items.len() as i32 - 1) + pad * 2;
        let w = total.min(bw - self.px(16)).max(self.px(160));
        let h = ch + self.px(10);
        let x = ((bw - w) / 2).max(0);
        let y = (self.tab_bar_h + self.px(8)).min((bh - h - self.px(8)).max(0));
        let panel = Rect::new(x, y, w, h);
        let mut rects = Vec::new();
        let mut bx = x + pad;
        let avail = w - pad * 2;
        let scale_down = if total > bw - self.px(16) { avail as f32 / (total - pad * 2) as f32 } else { 1.0 };
        for ((label, action, active), bw0) in items.into_iter().zip(widths) {
            let bw_btn = ((bw0 as f32) * scale_down).round().max(1.0) as i32;
            rects.push((Rect::new(bx, y + self.px(5), bw_btn, ch), action, label, active));
            bx += bw_btn + pad;
        }
        Some((panel, rects))
    }

    fn draw_copy_toolbar(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let Some((panel, buttons)) = self.copy_toolbar_layout(bw as i32, bh as i32) else { return };
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        let bg = self.renderer.theme.surface2;
        let fg = self.renderer.theme.ui_fg;
        let accent = self.renderer.theme.accent;
        let sel_bg = palette_selected_bg(&self.renderer.theme);
        render::fill_rect_opaque(pixels, bw, bh, full, panel, bg);
        render::draw_border(pixels, bw, bh, full, panel, self.renderer.theme.hairline, self.px(1).max(1));
        let ch = self.renderer.cell_h() as i32;
        for (r, action, label, active) in buttons {
            let hover = r.contains(self.pointer_pos.0, self.pointer_pos.1);
            let fill = if active { accent } else if hover { sel_bg } else { self.renderer.theme.surface };
            render::fill_rect_opaque(pixels, bw, bh, full, r, fill);
            let col = if active { self.renderer.theme.ui_active_fg } else if matches!(action, DialogAction::CopyQuit) { self.renderer.theme.border } else { fg };
            let tw = display_width(label) as i32 * self.renderer.cell_w() as i32;
            let tx = r.x + (r.w - tw) / 2;
            self.renderer.draw_ui_text(pixels, bw, bh, r, tx, r.y + (r.h - ch) / 2 + self.renderer.fonts.baseline, label, 0, col);
        }
    }

    fn copy_edit_buttons(&self, bw: i32, bh: i32) -> Option<(Rect, Rect, Rect)> {
        self.copy_edit.as_ref()?;
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad = self.px(8);
        let w = self.px(560).min(bw - self.px(20)).max(self.px(220));
        let h = pad * 3 + ch * 3 + self.px(8);
        let x = ((bw - w) / 2).max(0);
        let y = (self.px(28)).max(self.tab_bar_h / 2).min((bh - h).max(0));
        let panel = Rect::new(x, y, w, h);
        let bw_btn = self.px(86).max(60);
        let bh_btn = ch + self.px(6);
        let by = y + h - pad - bh_btn;
        let copy = Rect::new(x + w - pad - bw_btn * 2 - self.px(6), by, bw_btn, bh_btn);
        let cancel = Rect::new(x + w - pad - bw_btn, by, bw_btn, bh_btn);
        Some((panel, copy, cancel))
    }

    fn confirm_dialog_layout(&self, bw: i32, bh: i32) -> Option<(Rect, Rect, Rect, String)> {
        let pc = self.pending_confirm.as_ref()?;
        let cw = self.renderer.cell_w().max(1) as i32;
        let ch = self.renderer.cell_h().max(1) as i32;
        let msg = match pc {
            PendingConfirm::CloseWindow => "Close the window and all running panes?",
            PendingConfirm::ClosePane(_) => "Close the focused pane?",
            PendingConfirm::CloseTab(_) => "Close this tab and all its panes?",
            PendingConfirm::CloseOtherPanes(_) => "Close all other panes in this tab?",
            PendingConfirm::CloseOtherTabs(_) => "Close all other tabs and their panes?",
        };
        let pad = self.px(16);
        let w = self.px(420).min(bw - self.px(24)).max(self.px(240));
        let h = pad * 2 + ch * 2 + self.px(22);
        let x = ((bw - w) / 2).max(0);
        let y = ((bh - h) / 2).max(0);
        let panel = Rect::new(x, y, w, h);
        let bw_btn = self.px(88).max(64);
        let bh_btn = ch + self.px(8);
        let by = y + h - pad - bh_btn;
        let yes = Rect::new(x + w - pad - bw_btn * 2 - self.px(8), by, bw_btn, bh_btn);
        let no = Rect::new(x + w - pad - bw_btn, by, bw_btn, bh_btn);
        let _ = cw;
        Some((panel, yes, no, msg.to_string()))
    }

    fn error_dialog_layout(&self, bw: i32, bh: i32) -> Option<(Rect, Rect, Rect, bool, String, String)> {
        let (fatal, title, message) = if let Some(err) = &self.fatal_error {
            (true, "Terminal exited".to_string(), err.clone())
        } else if let Some(ep) = &self.error_panel {
            (false, ep.title.clone(), ep.message.clone())
        } else {
            return None;
        };
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad = self.px(16);
        let w = self.px(620).min(bw - self.px(24)).max(self.px(280));
        let max_lines = 8usize;
        let lines = wrap_text_lines(&message, ((w - pad * 2) / self.renderer.cell_w().max(1) as i32).max(10) as usize);
        let shown = lines.len().min(max_lines) as i32;
        let h = pad * 2 + ch * 2 + ch * shown + self.px(20);
        let x = ((bw - w) / 2).max(0);
        let y = ((bh - h) / 2).max(0);
        let panel = Rect::new(x, y, w, h);
        let bw_btn = self.px(92).max(68);
        let bh_btn = ch + self.px(8);
        let by = y + h - pad - bh_btn;
        let copy = Rect::new(x + w - pad - bw_btn * 2 - self.px(8), by, bw_btn, bh_btn);
        let close = Rect::new(x + w - pad - bw_btn, by, bw_btn, bh_btn);
        let body = lines.into_iter().take(max_lines).collect::<Vec<_>>().join("\n");
        Some((panel, copy, close, fatal, title, body))
    }

    fn rename_dialog_layout(&self, bw: i32, bh: i32) -> Option<(Rect, Rect, Rect, Rect)> {
        self.tab_rename.as_ref()?;
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad = self.px(14);
        let w = self.px(440).min(bw - self.px(24)).max(self.px(240));
        let h = pad * 2 + ch * 3 + self.px(14);
        let x = ((bw - w) / 2).max(0);
        let y = ((bh - h) / 2).max(0);
        let panel = Rect::new(x, y, w, h);
        let input = Rect::new(x + pad, y + pad + ch + self.px(6), w - pad * 2, ch + self.px(8));
        let bw_btn = self.px(86).max(64);
        let bh_btn = ch + self.px(6);
        let by = y + h - pad - bh_btn;
        let ok = Rect::new(x + w - pad - bw_btn * 2 - self.px(6), by, bw_btn, bh_btn);
        let cancel = Rect::new(x + w - pad - bw_btn, by, bw_btn, bh_btn);
        Some((panel, input, ok, cancel))
    }

    fn notifications_layout(&self, bw: i32, bh: i32) -> Option<(Rect, Rect, Rect, Vec<(Rect, usize)>)> {
        self.notifications_state.as_ref()?;
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad = self.px(12);
        let w = self.px(680).min(bw - self.px(20)).max(self.px(280));
        let h = ((bh - self.px(40)).max(self.px(180))).min(self.px(520));
        let x = ((bw - w) / 2).max(0);
        let y = (self.px(28)).max(self.tab_bar_h / 2).min((bh - h).max(0));
        let panel = Rect::new(x, y, w, h);
        let row_h = ch * 2 + self.px(12);
        let header_h = ch + self.px(16);
        let footer_h = ch + self.px(16);
        let max_rows = (((h - header_h - footer_h - pad * 2) / row_h).max(1)) as usize;
        let st = self.notifications_state.as_ref().unwrap();
        let n = self.notifications.len();
        let sel = st.selected.min(n.saturating_sub(1));
        let start = if sel >= max_rows { sel + 1 - max_rows } else { 0 };
        let mut rows = Vec::new();
        for r in 0..max_rows.min(n.saturating_sub(start)) {
            let idx = start + r;
            let rect = Rect::new(x + pad, y + header_h + pad + r as i32 * row_h, (w - pad * 2).max(1), row_h);
            rows.push((rect, idx));
        }
        let close_btn = Rect::new(x + w - pad - (ch + self.px(10)), y + pad / 2 + self.px(4), ch + self.px(10), ch + self.px(4));
        Some((panel, Rect::new(x + pad, y + self.px(6), w - pad * 2, header_h), close_btn, rows))
    }

    fn draw_confirm_dialog(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let Some((panel, yes, no, msg)) = self.confirm_dialog_layout(bw as i32, bh as i32) else { return };
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        render::blend_rect(pixels, bw, bh, full, full, 0x000000, 90);
        let bg = self.renderer.theme.ui_active_bg;
        let fg = self.renderer.theme.ui_active_fg;
        let border = self.renderer.theme.border;
        let accent = self.renderer.theme.accent;
        render::fill_rect_opaque(pixels, bw, bh, full, panel, bg);
        render::draw_border(pixels, bw, bh, full, panel, border, self.px(1).max(1));
        let ch = self.renderer.cell_h() as i32;
        let baseline = panel.y + self.px(16) + self.renderer.fonts.baseline;
        self.renderer.draw_ui_text(pixels, bw, bh, panel, panel.x + self.px(16), baseline, "Confirm", 0, self.renderer.theme.text_dim);
        self.renderer.draw_ui_text(pixels, bw, bh, panel, panel.x + self.px(16), baseline + ch + self.px(6), &msg, 0, fg);
        for (r, label, is_yes) in [(yes, "Yes", true), (no, "No", false)] {
            let hover = r.contains(self.pointer_pos.0, self.pointer_pos.1);
            let fill = if is_yes { accent } else if hover { self.renderer.theme.surface } else { self.renderer.theme.hairline };
            render::fill_rect_opaque(pixels, bw, bh, full, r, fill);
            let col = if is_yes { self.renderer.theme.ui_active_fg } else { fg };
            let tw = display_width(label) as i32 * self.renderer.cell_w() as i32;
            self.renderer.draw_ui_text(pixels, bw, bh, r, r.x + (r.w - tw) / 2, r.y + (r.h - ch) / 2 + self.renderer.fonts.baseline, label, 0, col);
        }
    }

    fn draw_error_dialog(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let Some((panel, copy, close, fatal, title, body)) = self.error_dialog_layout(bw as i32, bh as i32) else { return };
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        render::blend_rect(pixels, bw, bh, full, full, 0x000000, 120);
        let bg = self.renderer.theme.ui_active_bg;
        let fg = self.renderer.theme.ui_active_fg;
        let border = self.renderer.theme.border;
        let accent = self.renderer.theme.accent;
        render::fill_rect_opaque(pixels, bw, bh, full, panel, bg);
        render::draw_border(pixels, bw, bh, full, panel, border, self.px(1).max(1));
        let ch = self.renderer.cell_h() as i32;
        let pad = self.px(16);
        let mut base = panel.y + pad + self.renderer.fonts.baseline;
        self.renderer.draw_ui_text(pixels, bw, bh, panel, panel.x + pad, base, &title, 0, if fatal { border } else { accent });
        base += ch + self.px(4);
        for line in body.lines() {
            self.renderer.draw_ui_text(pixels, bw, bh, panel, panel.x + pad, base, line, 0, fg);
            base += ch;
        }
        for (r, label, primary) in [(copy, "Copy", false), (close, if fatal { "Close" } else { "Dismiss" }, true)] {
            let hover = r.contains(self.pointer_pos.0, self.pointer_pos.1);
            let fill = if primary { accent } else if hover { self.renderer.theme.surface } else { self.renderer.theme.hairline };
            render::fill_rect_opaque(pixels, bw, bh, full, r, fill);
            let col = if primary { self.renderer.theme.ui_active_fg } else { fg };
            let tw = display_width(label) as i32 * self.renderer.cell_w() as i32;
            self.renderer.draw_ui_text(pixels, bw, bh, r, r.x + (r.w - tw) / 2, r.y + (r.h - ch) / 2 + self.renderer.fonts.baseline, label, 0, col);
        }
    }

    fn draw_rename_dialog(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let Some((panel, input, ok, cancel)) = self.rename_dialog_layout(bw as i32, bh as i32) else { return };
        let Some(st) = self.tab_rename.as_ref() else { return };
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        render::blend_rect(pixels, bw, bh, full, full, 0x000000, 100);
        let bg = self.renderer.theme.ui_active_bg;
        let fg = self.renderer.theme.ui_active_fg;
        let border = self.renderer.theme.border;
        let accent = self.renderer.theme.accent;
        render::fill_rect_opaque(pixels, bw, bh, full, panel, bg);
        render::draw_border(pixels, bw, bh, full, panel, border, self.px(1).max(1));
        let ch = self.renderer.cell_h() as i32;
        let pad = self.px(14);
        let base0 = panel.y + pad + self.renderer.fonts.baseline;
        self.renderer.draw_ui_text(pixels, bw, bh, panel, panel.x + pad, base0, "Rename tab", 0, self.renderer.theme.text_dim);
        render::fill_rect_opaque(pixels, bw, bh, full, input, self.renderer.theme.surface);
        render::draw_border(pixels, bw, bh, full, input, accent, self.px(1).max(1));
        let maxc = ((input.w - self.px(12)).max(1) / self.renderer.cell_w().max(1) as i32) as usize;
        let shown = fit_text(&text_with_cursor(&st.buffer, st.cursor), maxc);
        let in_base = input.y + (input.h - ch) / 2 + self.renderer.fonts.baseline;
        self.renderer.draw_ui_text(pixels, bw, bh, input, input.x + self.px(6), in_base, &shown, 0, fg);
        for (r, label, is_ok) in [(ok, "Rename", true), (cancel, "Cancel", false)] {
            let hover = r.contains(self.pointer_pos.0, self.pointer_pos.1);
            let fill = if is_ok { accent } else if hover { self.renderer.theme.surface } else { self.renderer.theme.hairline };
            render::fill_rect_opaque(pixels, bw, bh, full, r, fill);
            let col = if is_ok { self.renderer.theme.ui_active_fg } else { fg };
            let tw = display_width(label) as i32 * self.renderer.cell_w() as i32;
            self.renderer.draw_ui_text(pixels, bw, bh, r, r.x + (r.w - tw) / 2, r.y + (r.h - ch) / 2 + self.renderer.fonts.baseline, label, 0, col);
        }
    }

    fn draw_notifications(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let Some((panel, header, close_btn, rows)) = self.notifications_layout(bw as i32, bh as i32) else { return };
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        render::blend_rect(pixels, bw, bh, full, full, 0x000000, 100);
        let bg = self.renderer.theme.ui_active_bg;
        let fg = self.renderer.theme.ui_active_fg;
        let dim = self.renderer.theme.text_dim;
        let accent = self.renderer.theme.accent;
        let ch = self.renderer.cell_h() as i32;
        let cw = self.renderer.cell_w().max(1) as i32;
        let sel_bg = palette_selected_bg(&self.renderer.theme);
        render::fill_rect_opaque(pixels, bw, bh, full, panel, bg);
        render::draw_border(pixels, bw, bh, full, panel, self.renderer.theme.border, self.px(1).max(1));
        let count = self.notifications.len();
        let title = format!("Notifications ({})", count);
        self.renderer.draw_ui_text(pixels, bw, bh, header, header.x, header.y + (header.h - ch) / 2 + self.renderer.fonts.baseline, &title, 0, fg);
        let hover = close_btn.contains(self.pointer_pos.0, self.pointer_pos.1);
        render::fill_rect_opaque(pixels, bw, bh, full, close_btn, if hover { sel_bg } else { self.renderer.theme.surface });
        self.renderer.draw_ui_text(pixels, bw, bh, close_btn, close_btn.x + self.px(5), close_btn.y + (close_btn.h - ch) / 2 + self.renderer.fonts.baseline, "x", 0, fg);
        if rows.is_empty() {
            self.renderer.draw_ui_text(pixels, bw, bh, panel, panel.x + self.px(16), panel.y + self.px(56), "No notifications yet.", 0, dim);
        } else {
            let st = self.notifications_state.as_ref().unwrap();
            for (r, idx) in rows {
                let Some(n) = self.notifications.get(idx) else { continue };
                if idx == st.selected {
                    render::fill_rect_opaque(pixels, bw, bh, full, r, sel_bg);
                    render::draw_border(pixels, bw, bh, full, r, accent, self.px(1).max(1));
                } else if r.contains(self.pointer_pos.0, self.pointer_pos.1) {
                    render::blend_rect(pixels, bw, bh, full, r, accent, 30);
                }
                let maxc = ((r.w - self.px(10)).max(1) / cw) as usize;
                let base = r.y + self.px(5) + self.renderer.fonts.baseline;
                let head = fit_text(&format!("{}  {}", n.title, if n.body.is_empty() { String::new() } else { "—".into() }), maxc);
                self.renderer.draw_ui_text(pixels, bw, bh, r, r.x + self.px(6), base, &head, 0, fg);
                if !n.body.is_empty() {
                    let body = fit_text(&n.body.replace('\n', " "), maxc);
                    self.renderer.draw_ui_text(pixels, bw, bh, r, r.x + self.px(6), base + ch, &body, 0, dim);
                }
            }
        }
        let hint = "↑↓ select · Enter focus · Delete remove · c clear · d DND · Esc close";
        let maxc = ((panel.w - self.px(24)).max(1) / cw) as usize;
        let fy = panel.y + panel.h - ch - self.px(10) + self.renderer.fonts.baseline;
        self.renderer.draw_ui_text(pixels, bw, bh, panel, panel.x + self.px(12), fy, &fit_text(hint, maxc), 0, dim);
    }

    fn draw_copy_editor(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let Some((panel, copy_btn, cancel_btn)) = self.copy_edit_buttons(bw as i32, bh as i32) else { return };
        let Some(e) = self.copy_edit.as_ref() else { return };
        let cw = self.renderer.cell_w().max(1) as i32;
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad = self.px(8);
        let pad_x = self.px(10);
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        render::blend_rect(pixels, bw, bh, full, full, 0x000000, 100);
        let bg = self.renderer.theme.ui_active_bg;
        let fg = self.renderer.theme.ui_active_fg;
        let accent = self.renderer.theme.accent;
        render::fill_rect_opaque(pixels, bw, bh, full, panel, bg);
        render::draw_border(pixels, bw, bh, full, panel, accent, self.px(1).max(1));
        let base0 = panel.y + pad + self.renderer.fonts.baseline;
        let maxc = ((panel.w - 2 * pad_x).max(1) / cw) as usize;
        let title = fit_text("Edit copy (Enter copy, Esc cancel, Alt+Enter newline)", maxc);
        self.renderer.draw_ui_text(pixels, bw, bh, panel, panel.x + pad_x, base0, &title, 0, self.renderer.theme.text_dim);
        let shown: String = e
            .buffer
            .chars()
            .map(|c| match c {
                '\n' => '␊',
                '\t' => '→',
                _ => c,
            })
            .collect();
        let line = fit_text(&text_with_cursor(&shown, e.cursor), maxc);
        let base1 = base0 + ch + self.px(4);
        self.renderer.draw_ui_text(pixels, bw, bh, panel, panel.x + pad_x, base1, &line, 0, fg);
        for (r, label, primary) in [(copy_btn, "Copy", true), (cancel_btn, "Cancel", false)] {
            let hover = r.contains(self.pointer_pos.0, self.pointer_pos.1);
            let fill = if primary { accent } else if hover { self.renderer.theme.surface } else { self.renderer.theme.hairline };
            render::fill_rect_opaque(pixels, bw, bh, full, r, fill);
            let col = if primary { self.renderer.theme.ui_active_fg } else { fg };
            let tw = display_width(label) as i32 * cw;
            self.renderer.draw_ui_text(pixels, bw, bh, r, r.x + (r.w - tw) / 2, r.y + (r.h - ch) / 2 + self.renderer.fonts.baseline, label, 0, col);
        }
    }

    fn prefs_max_rows(&self, bh: i32) -> usize {
        let ch = self.renderer.cell_h().max(1) as i32;
        let panel_h = (bh - self.px(40)).max(self.px(260)).min(self.px(640)).min((bh - self.px(8)).max(self.px(220)));
        let header_h = ch + self.px(18);
        let footer_h = ch + self.px(14);
        let preview_h = ch + self.px(10);
        let rows_h = (panel_h - header_h - footer_h - preview_h - self.px(24)).max(self.px(40));
        let row_h = ch + self.px(12);
        ((rows_h / row_h).max(1)) as usize
    }

    fn prefs_layout(&self, bw: i32, bh: i32) -> Option<PrefsLayout> {
        self.prefs.as_ref()?;
        let cw = self.renderer.cell_w().max(1) as i32;
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad = self.px(12);
        let w = self.px(760).min(bw - self.px(24)).max(self.px(320));
        let h = (bh - self.px(40)).max(self.px(260)).min(self.px(640)).min((bh - self.px(8)).max(self.px(220)));
        let x = ((bw - w) / 2).max(0);
        let y = ((bh - h) / 2).max(0);
        let panel = Rect::new(x, y, w, h);
        let header_h = ch + self.px(18);
        let footer_h = ch + self.px(14);
        let header = Rect::new(x + pad, y + self.px(6), (w - pad * 2).max(1), header_h - self.px(6));
        let close_w = ch + self.px(10);
        let close_btn = Rect::new(x + w - pad - close_w, y + self.px(7), close_w, ch + self.px(4));
        let sidebar_w = self.px(150).min(w / 3).max(self.px(108));
        let sidebar = Rect::new(x + self.px(6), y + header_h, sidebar_w, (h - header_h - footer_h - self.px(6)).max(1));
        let cats = prefs_categories();
        let cat_h = ch + self.px(12);
        let sidebar_rows: Vec<Rect> = (0..cats.len())
            .map(|i| Rect::new(sidebar.x + self.px(4), sidebar.y + self.px(4) + i as i32 * cat_h, (sidebar.w - self.px(8)).max(1), cat_h))
            .collect();
        let inner_x = x + sidebar_w + self.px(12);
        let inner_w = (x + w - pad - inner_x).max(1);
        let preview_h = ch + self.px(10);
        let preview = Rect::new(inner_x, y + header_h + self.px(2), inner_w, preview_h);
        let rows_top = preview.y + preview_h + self.px(8);
        let rows_bottom = y + h - footer_h - self.px(4);
        let row_h = ch + self.px(12);
        let max_rows = (((rows_bottom - rows_top).max(row_h)) / row_h).max(1) as usize;
        let st = self.prefs.as_ref().unwrap();
        let settings = prefs_settings(st.category);
        let scroll = st.scroll.min(settings.len().saturating_sub(1));
        let mut rows = Vec::new();
        for r in 0..max_rows.min(settings.len().saturating_sub(scroll)) {
            let idx = scroll + r;
            rows.push((Rect::new(inner_x, rows_top + r as i32 * row_h, inner_w, row_h), idx));
        }
        let footer = Rect::new(x + pad, y + h - footer_h, (w - pad * 2).max(1), footer_h);
        let reset_btn = Rect::new(footer.x + footer.w - self.px(66), footer.y + self.px(2), self.px(64), (footer_h - self.px(4)).max(12));
        let st = self.prefs.as_ref().unwrap();
        let mut edit_panel = None;
        let mut edit_ok = None;
        let mut edit_cancel = None;
        let mut color_chips = Vec::new();
        if let Some(edit) = st.edit.as_ref() {
            let ew = self.px(560).min(w - self.px(30)).max(self.px(240));
            let is_color = is_color_setting(edit.id);
            let chip = (ch + self.px(4)).max(14);
            let err_h = if st.edit_error.is_some() { ch + self.px(8) } else { 0 };
            let chips_block = if is_color { self.px(10) + chip } else { 0 };
            let bh_btn = ch + self.px(6);
            let eh = pad * 2 + ch * 2 + self.px(4) + err_h + chips_block + self.px(14) + bh_btn;
            let ex = ((bw - ew) / 2).max(0);
            let ey = ((bh - eh) / 2).max(0);
            let ep = Rect::new(ex, ey, ew, eh);
            edit_panel = Some(ep);
            let bw_btn = self.px(86).max(64);
            let by = ey + eh - pad - bh_btn;
            edit_ok = Some(Rect::new(ex + ew - pad - bw_btn * 2 - self.px(6), by, bw_btn, bh_btn));
            edit_cancel = Some(Rect::new(ex + ew - pad - bw_btn, by, bw_btn, bh_btn));
            if is_color {
                let presets = prefs_color_presets();
                let cy = ey + pad + ch * 2 + self.px(4) + err_h + self.px(10);
                for (i, c) in presets.into_iter().enumerate() {
                    let cx = ex + pad + i as i32 * (chip + self.px(4));
                    if cx + chip <= ex + ew - pad {
                        color_chips.push((Rect::new(cx, cy, chip, chip), c));
                    }
                }
            }
        }
        let _ = cw;
        Some(PrefsLayout {
            panel,
            header,
            sidebar,
            sidebar_rows,
            preview,
            rows,
            footer,
            close_btn,
            reset_btn,
            edit_panel,
            edit_ok,
            edit_cancel,
            color_chips,
        })
    }

    fn prefs_row_control_rects(&self, row: Rect) -> (Rect, Rect, Rect) {
        // (control area, left/decrement, right/increment)
        let cw = self.renderer.cell_w().max(1) as i32;
        let ctrl_w = self.px(230).min((row.w * 52 / 100).max(cw * 8)).max(self.px(120));
        let control = Rect::new(row.x + row.w - ctrl_w - self.px(8), row.y + self.px(3), ctrl_w, row.h - self.px(6));
        let arrow_w = cw + self.px(12);
        let left = Rect::new(control.x, control.y, arrow_w, control.h);
        let right = Rect::new(control.x + control.w - arrow_w, control.y, arrow_w, control.h);
        (control, left, right)
    }

    fn prefs_slider_frac(&self, _id: SettingId, control: Rect, px: f64) -> f32 {
        let track = Rect::new(control.x + self.px(6), control.y, (control.w - self.px(56)).max(1), control.h);
        ((px - track.x as f64) / track.w.max(1) as f64).clamp(0.0, 1.0) as f32
    }

    fn prefs_slider_apply(&mut self, id: SettingId, frac: f32) {
        let v = match id {
            SettingId::Alpha => (0.1 + frac.clamp(0.0, 1.0) * 0.9) * 100.0,
            SettingId::LineHeight => (0.8 + frac.clamp(0.0, 1.0) * 1.2) * 100.0,
            SettingId::FontSize => 6.0 + frac.clamp(0.0, 1.0) * 90.0,
            _ => return,
        };
        let s = match id {
            SettingId::Alpha | SettingId::LineHeight => format!("{:.2}", v / 100.0),
            _ => format!("{:.1}", v),
        };
        if let Err(e) = self.apply_setting(id, &s) {
            self.set_status(e, 2500);
        }
        self.needs_render = true;
    }

    fn prefs_step(&mut self, id: SettingId, dir: i32) {
        if is_bool_setting(id) {
            if let Err(e) = self.cycle_setting(id) {
                self.set_status(e, 2500);
            }
            self.needs_render = true;
            return;
        }
        if is_slider_setting(id) {
            let frac = match id {
                SettingId::Alpha => ((self.cfg.alpha as f32 / 255.0 - 0.1) / 0.9).clamp(0.0, 1.0),
                SettingId::LineHeight => ((self.cfg.line_height - 0.8) / 1.2).clamp(0.0, 1.0),
                SettingId::FontSize => ((self.renderer.fonts.px - 6.0) / 90.0).clamp(0.0, 1.0),
                _ => 0.0,
            };
            let delta = match id {
                SettingId::FontSize => 0.01 * dir as f32,
                _ => 0.04 * dir as f32,
            };
            self.prefs_slider_apply(id, frac + delta);
            return;
        }
        if matches!(id, SettingId::Theme | SettingId::Scheme | SettingId::SearchScope | SettingId::TabBar) {
            if let Err(e) = self.cycle_setting(id) {
                self.set_status(e, 2500);
            }
            self.needs_render = true;
            return;
        }
        if let Some(vals) = preset_values(id) {
            let cur = self.numeric_setting_value(id).unwrap_or(0);
            let idx = vals.iter().position(|v| *v == cur).unwrap_or(0) as i32;
            let next = (idx + dir).clamp(0, vals.len() as i32 - 1) as usize;
            if let Err(e) = self.apply_setting(id, &vals[next].to_string()) {
                self.set_status(e, 2500);
            }
            self.needs_render = true;
            return;
        }
        if id == SettingId::Scale {
            let vals = ["auto", "0.75", "1", "1.25", "1.5", "2"];
            let cur = self.setting_value(id);
            let idx = vals.iter().position(|v| *v == cur).unwrap_or(0) as i32;
            let next = (idx + dir).rem_euclid(vals.len() as i32) as usize;
            if let Err(e) = self.apply_setting(id, vals[next]) {
                self.set_status(e, 2500);
            }
            self.needs_render = true;
        }
    }

    fn prefs_activate(&mut self, id: SettingId) {
        if is_bool_setting(id) || matches!(id, SettingId::Theme | SettingId::Scheme | SettingId::SearchScope | SettingId::TabBar) {
            self.prefs_step(id, 1);
        } else if id == SettingId::Font {
            let current = self.renderer.fonts.primary_path().map(|s| s.to_string());
            let choices = crate::font::mono_fonts();
            let sel = current.and_then(|c| choices.iter().position(|f| f.path == c)).unwrap_or(0);
            self.prefs = None;
            self.palette = Some(PaletteState {
                query: String::new(),
                cursor: 0,
                selected: sel,
                edit: None,
                edit_error: None,
                mode: PaletteMode::Fonts,
                sessions: Vec::new(),
            });
        } else if let SettingId::KeyBinding(_) = id {
            if let Some(st) = self.prefs.as_mut() {
                let cmd = match id {
                    SettingId::KeyBinding(id) => CMD_TABLE.iter().find(|c| c.id == id).map(|c| c.cmd),
                    _ => None,
                };
                st.capture = cmd;
                st.edit_error = None;
            }
        } else {
            let initial = self.setting_edit_value(id);
            if let Some(st) = self.prefs.as_mut() {
                st.edit = Some(SettingEdit { id, buffer: initial, cursor: 0 });
                if let Some(e) = st.edit.as_mut() {
                    e.cursor = e.buffer.chars().count();
                }
                st.edit_error = None;
            }
        }
        self.needs_render = true;
    }

    fn prefs_hit(&self, px: f64, py: f64) -> Option<DialogAction> {
        let (bw, bh) = self.buf_size();
        let l = self.prefs_layout(bw, bh)?;
        let st = self.prefs.as_ref()?;
        if let Some(ep) = l.edit_panel {
            if !ep.contains(px, py) {
                return Some(DialogAction::PrefsEditCancel);
            }
            if let Some(r) = l.edit_ok {
                if r.contains(px, py) {
                    return Some(DialogAction::PrefsEditAccept);
                }
            }
            if let Some(r) = l.edit_cancel {
                if r.contains(px, py) {
                    return Some(DialogAction::PrefsEditCancel);
                }
            }
            for (r, c) in l.color_chips {
                if r.contains(px, py) {
                    return Some(DialogAction::PrefsColorPreset(c));
                }
            }
            return None;
        }
        if l.close_btn.contains(px, py) {
            return Some(DialogAction::PrefsClose);
        }
        if l.reset_btn.contains(px, py) {
            return Some(DialogAction::PrefsReset);
        }
        for (i, r) in l.sidebar_rows.iter().enumerate() {
            if r.contains(px, py) {
                return Some(DialogAction::PrefsCategory(i));
            }
        }
        for (r, idx) in l.rows {
            if !r.contains(px, py) {
                continue;
            }
            let settings = prefs_settings(st.category);
            let Some(&id) = settings.get(idx) else { continue };
            if is_slider_setting(id) {
                let (control, _left, _right) = self.prefs_row_control_rects(r);
                if control.contains(px, py) {
                    return Some(DialogAction::PrefsSlider(id, self.prefs_slider_frac(id, control, px)));
                }
            }
            let (control, left, right) = self.prefs_row_control_rects(r);
            if (is_bool_setting(id) || matches!(id, SettingId::Theme | SettingId::Scheme | SettingId::SearchScope | SettingId::TabBar) || preset_values(id).is_some() || id == SettingId::Scale)
                && (left.contains(px, py) || right.contains(px, py))
            {
                if left.contains(px, py) {
                    return Some(DialogAction::PrefsLeft);
                }
                return Some(DialogAction::PrefsRight);
            }
            let _ = control;
            return Some(DialogAction::PrefsRow(idx));
        }
        let _ = l.footer;
        None
    }

    fn draw_prefs(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let Some(l) = self.prefs_layout(bw as i32, bh as i32) else { return };
        let (cat_sel, sel_row, focus_ring, capture_active, edit_snapshot, edit_error_snapshot) = {
            let Some(st) = self.prefs.as_ref() else { return };
            (
                st.category,
                st.selected,
                st.focus_ring,
                st.capture.is_some(),
                st.edit.as_ref().map(|e| (e.id, e.buffer.clone(), e.cursor)),
                st.edit_error.clone(),
            )
        };
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        let bg = self.renderer.theme.ui_active_bg;
        let fg = self.renderer.theme.ui_active_fg;
        let dim = self.renderer.theme.text_dim;
        let border = self.renderer.theme.border;
        let accent = self.renderer.theme.accent;
        let hair = self.renderer.theme.hairline;
        let sel_bg = palette_selected_bg(&self.renderer.theme);
        let ch = self.renderer.cell_h() as i32;
        let cw = self.renderer.cell_w() as i32;
        render::blend_rect(pixels, bw, bh, full, full, 0x000000, 110);
        render::fill_rect_opaque(pixels, bw, bh, full, l.panel, bg);
        render::draw_border(pixels, bw, bh, full, l.panel, border, self.px(1).max(1));
        // Header
        let title = "Preferences";
        self.renderer.draw_ui_text(pixels, bw, bh, l.header, l.header.x, l.header.y + (l.header.h - ch) / 2 + self.renderer.fonts.baseline, title, 0, fg);
        let hover_close = l.close_btn.contains(self.pointer_pos.0, self.pointer_pos.1);
        render::fill_rect_opaque(pixels, bw, bh, full, l.close_btn, if hover_close { sel_bg } else { self.renderer.theme.surface });
        self.renderer.draw_ui_text(pixels, bw, bh, l.close_btn, l.close_btn.x + (l.close_btn.w - cw) / 2, l.close_btn.y + (l.close_btn.h - ch) / 2 + self.renderer.fonts.baseline, "x", 0, fg);
        render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(l.panel.x, l.sidebar.y - self.px(2), l.panel.w, self.px(1).max(1)), hair);
        // Sidebar categories
        let cats = prefs_categories();
        for (i, r) in l.sidebar_rows.iter().enumerate() {
            let active = i == cat_sel;
            let hover = r.contains(self.pointer_pos.0, self.pointer_pos.1);
            if active {
                render::fill_rect_opaque(pixels, bw, bh, full, *r, sel_bg);
                render::draw_border(pixels, bw, bh, full, *r, accent, self.px(1).max(1));
            } else if hover {
                render::blend_rect(pixels, bw, bh, full, *r, accent, 30);
            }
            let label = cats.get(i).copied().unwrap_or("");
            self.renderer.draw_ui_text(pixels, bw, bh, *r, r.x + self.px(8), r.y + (r.h - ch) / 2 + self.renderer.fonts.baseline, label, 0, if active { fg } else { dim });
        }
        // Theme preview strip
        render::fill_rect_opaque(pixels, bw, bh, full, l.preview, self.renderer.theme.bg);
        render::draw_border(pixels, bw, bh, full, l.preview, hair, self.px(1).max(1));
        let sample = "Aa  The quick brown fox  0123456789  ~/vesper";
        let maxc = ((l.preview.w - self.px(12)).max(1) / cw) as usize;
        self.renderer.draw_ui_text(pixels, bw, bh, l.preview, l.preview.x + self.px(6), l.preview.y + (l.preview.h - ch) / 2 + self.renderer.fonts.baseline, &fit_text(sample, maxc), 0, self.renderer.theme.fg);
        // Setting rows
        let settings = prefs_settings(cat_sel);
        for (r, idx) in l.rows.iter().copied() {
            let Some(&id) = settings.get(idx) else { continue };
            let selected = idx == sel_row;
            let hover = r.contains(self.pointer_pos.0, self.pointer_pos.1);
            if selected {
                render::fill_rect_opaque(pixels, bw, bh, full, r, sel_bg);
                if focus_ring {
                    render::draw_border(pixels, bw, bh, full, r, accent, self.px(1).max(1));
                }
            } else if hover {
                render::blend_rect(pixels, bw, bh, full, r, accent, 28);
            }
            let label = id.name().replace('_', " ");
            let base = r.y + (r.h - ch) / 2 + self.renderer.fonts.baseline;
            self.renderer.draw_ui_text(pixels, bw, bh, r, r.x + self.px(8), base, &label, 0, fg);
            let (control, left, right) = self.prefs_row_control_rects(r);
            if is_bool_setting(id) {
                let on = match id {
                    SettingId::CursorBlink => self.cfg.cursor_blink,
                    SettingId::Bell => self.cfg.bell,
                    SettingId::Scrollbar => self.cfg.scrollbar,
                    SettingId::ConfirmClose => self.cfg.confirm_close,
                    SettingId::CopyOnSelect => self.cfg.copy_on_select,
                    SettingId::Fullscreen => self.is_fullscreen,
                    SettingId::InactiveDim => self.cfg.inactive_dim,
                    SettingId::FocusFollowMouse => self.cfg.focus_follow_mouse,
                    SettingId::Ligatures => self.cfg.ligatures,
                    SettingId::Osc52Write => self.cfg.osc52_write,
                    _ => false,
                };
                let pill_w = self.px(42).max(28);
                let pill_h = (ch - self.px(2)).max(12);
                let pill = Rect::new(right.x + right.w - pill_w, r.y + (r.h - pill_h) / 2, pill_w, pill_h);
                render::fill_rect_opaque(pixels, bw, bh, full, pill, if on { accent } else { hair });
                let knob = pill_h - self.px(4);
                let kx = if on { pill.x + pill.w - knob - self.px(2) } else { pill.x + self.px(2) };
                render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(kx, pill.y + self.px(2), knob.max(2), knob.max(2)), fg);
                let state = if on { "On" } else { "Off" };
                self.renderer.draw_ui_text(pixels, bw, bh, control, control.x + self.px(2), base, state, 0, dim);
            } else if is_slider_setting(id) {
                let track = Rect::new(control.x + self.px(6), control.y + control.h / 2 - self.px(2), (control.w - self.px(58)).max(1), self.px(4).max(2));
                let frac = match id {
                    SettingId::Alpha => ((self.cfg.alpha as f32 / 255.0 - 0.1) / 0.9).clamp(0.0, 1.0),
                    SettingId::LineHeight => ((self.cfg.line_height - 0.8) / 1.2).clamp(0.0, 1.0),
                    SettingId::FontSize => ((self.renderer.fonts.px - 6.0) / 90.0).clamp(0.0, 1.0),
                    _ => 0.0,
                };
                render::fill_rect_opaque(pixels, bw, bh, full, track, hair);
                let knob_x = track.x + (track.w as f32 * frac) as i32;
                render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(knob_x - self.px(3), track.y - self.px(4), self.px(7).max(4), self.px(12).max(6)), accent);
                let val = self.setting_value(id);
                let short = fit_text(&val, 5);
                let vx = track.x + track.w + self.px(8);
                self.renderer.draw_ui_text(pixels, bw, bh, control, vx, base, &short, 0, fg);
            } else if is_color_setting(id) {
                let val = self.setting_value(id);
                let c = self.color_value(id);
                let sw = (ch - self.px(4)).max(10);
                let sw_r = Rect::new(control.x, r.y + (r.h - sw) / 2, sw, sw);
                if let Some(rgb) = c {
                    render::fill_rect_opaque(pixels, bw, bh, full, sw_r, rgb);
                    render::draw_border(pixels, bw, bh, full, sw_r, border, self.px(1).max(1));
                } else {
                    render::fill_rect_opaque(pixels, bw, bh, full, sw_r, hair);
                }
                let edit_r = Rect::new(control.x + control.w - self.px(58), control.y, self.px(58), control.h);
                self.renderer.draw_ui_text(pixels, bw, bh, control, control.x + sw + self.px(6), base, &fit_text(&val, ((edit_r.x - control.x - sw - self.px(8)).max(1) / cw) as usize), 0, fg);
                self.draw_button(pixels, bw, bh, full, edit_r, "Edit", false, true);
            } else if matches!(id, SettingId::Theme | SettingId::Scheme | SettingId::SearchScope | SettingId::TabBar | SettingId::Scale) {
                let val = self.setting_value(id);
                self.draw_button(pixels, bw, bh, full, left, "<", true, false);
                self.draw_button(pixels, bw, bh, full, right, ">", true, false);
                let maxc = ((right.x - left.x - left.w - self.px(8)).max(1) / cw) as usize;
                self.renderer.draw_ui_text(pixels, bw, bh, control, left.x + left.w + self.px(4), base, &fit_text(&val, maxc), 0, fg);
            } else if let SettingId::KeyBinding(_) = id {
                let val = self.setting_value(id);
                let btn = Rect::new(control.x + control.w - self.px(72), control.y, self.px(72), control.h);
                if capture_active && selected {
                    let rec = Rect::new(control.x, control.y, (btn.x - control.x - self.px(6)).max(1), control.h);
                    render::fill_rect_opaque(pixels, bw, bh, full, rec, accent);
                    self.renderer.draw_ui_text(pixels, bw, bh, rec, rec.x + self.px(4), base, "press chord...", 0, self.renderer.theme.ui_active_fg);
                } else {
                    let maxc = ((btn.x - control.x - self.px(8)).max(1) / cw) as usize;
                    self.renderer.draw_ui_text(pixels, bw, bh, control, control.x, base, &fit_text(&val, maxc), 0, fg);
                }
                self.draw_button(pixels, bw, bh, full, btn, "Rebind", false, true);
            } else {
                let val = self.setting_value(id);
                let btn = Rect::new(control.x + control.w - self.px(52), control.y, self.px(52), control.h);
                let maxc = ((btn.x - control.x - self.px(8)).max(1) / cw) as usize;
                self.renderer.draw_ui_text(pixels, bw, bh, control, control.x, base, &fit_text(&val, maxc), 0, fg);
                self.draw_button(pixels, bw, bh, full, btn, "Edit", false, true);
            }
        }
        // Footer
        let help = prefs_footer_hint(capture_active);
        let maxc = (((l.reset_btn.x - l.footer.x - self.px(8)).max(1)) / cw) as usize;
        self.renderer.draw_ui_text(pixels, bw, bh, l.footer, l.footer.x, l.footer.y + (l.footer.h - ch) / 2 + self.renderer.fonts.baseline, &fit_text(help, maxc), 0, dim);
        self.draw_button(pixels, bw, bh, full, l.reset_btn, "Reset", false, true);
        // Edit overlay
        if let Some(ep) = l.edit_panel {
            if let Some((edit_id, edit_buf, edit_cur)) = edit_snapshot.as_ref() {
                render::blend_rect(pixels, bw, bh, full, full, 0x000000, 90);
                render::fill_rect_opaque(pixels, bw, bh, full, ep, bg);
                render::draw_border(pixels, bw, bh, full, ep, accent, self.px(1).max(1));
                let pad = self.px(12);
                let base0 = ep.y + pad + self.renderer.fonts.baseline;
                let label = if is_color_setting(*edit_id) {
                    format!("Edit {}  (#rrggbb, empty = theme)", edit_id.name())
                } else {
                    format!("Edit {}", edit_id.name())
                };
                self.renderer.draw_ui_text(pixels, bw, bh, ep, ep.x + pad, base0, &label, 0, dim);
                let line = format!("> {}", text_with_cursor(edit_buf, *edit_cur));
                let maxc = ((ep.w - pad * 2).max(1) / cw) as usize;
                self.renderer.draw_ui_text(pixels, bw, bh, ep, ep.x + pad, base0 + ch + self.px(4), &fit_text(&line, maxc), 0, fg);
                if let Some(err) = edit_error_snapshot.as_ref() {
                    self.renderer.draw_ui_text(pixels, bw, bh, ep, ep.x + pad, base0 + ch * 2 + self.px(8), &fit_text(err, maxc), 0, border);
                }
            }
            for (r, c) in l.color_chips.iter().copied() {
                render::fill_rect_opaque(pixels, bw, bh, full, r, c);
                let hover = r.contains(self.pointer_pos.0, self.pointer_pos.1);
                render::draw_border(pixels, bw, bh, full, r, if hover { fg } else { border }, self.px(1).max(1));
            }
            if let Some(r) = l.edit_ok {
                self.draw_button(pixels, bw, bh, full, r, "Apply", true, true);
            }
            if let Some(r) = l.edit_cancel {
                self.draw_button(pixels, bw, bh, full, r, "Cancel", false, true);
            }
        }
    }

    fn draw_button(&mut self, pixels: &mut [u32], bw: usize, bh: usize, full: Rect, r: Rect, label: &str, primary: bool, enabled: bool) {
        let hover = r.contains(self.pointer_pos.0, self.pointer_pos.1);
        let accent = self.renderer.theme.accent;
        let sel_bg = palette_selected_bg(&self.renderer.theme);
        let fill = if !enabled {
            self.renderer.theme.hairline
        } else if primary {
            accent
        } else if hover {
            sel_bg
        } else {
            self.renderer.theme.surface
        };
        render::fill_rect_opaque(pixels, bw, bh, full, r, fill);
        let col = if primary { self.renderer.theme.ui_active_fg } else if enabled { self.renderer.theme.ui_active_fg } else { self.renderer.theme.text_dim };
        let ch = self.renderer.cell_h() as i32;
        let cw = self.renderer.cell_w() as i32;
        let tw = display_width(label) as i32 * cw;
        let tx = r.x + ((r.w - tw) / 2).max(0);
        self.renderer.draw_ui_text(pixels, bw, bh, r, tx, r.y + (r.h - ch) / 2 + self.renderer.fonts.baseline, label, 0, col);
    }

    fn color_value(&self, id: SettingId) -> Option<u32> {
        match id {
            SettingId::ColorFg => self.cfg.color_fg.or(Some(self.renderer.theme.fg)),
            SettingId::ColorBg => self.cfg.color_bg.or(Some(self.renderer.theme.bg)),
            SettingId::ColorCursor => self.cfg.color_cursor.or(Some(self.renderer.theme.cursor)),
            SettingId::ColorSelection => self.cfg.color_selection.or(Some(self.renderer.theme.selection)),
            SettingId::ColorAnsi(i) => self.cfg.color_ansi.get(i as usize).copied().flatten().or_else(|| self.renderer.theme.palette.get(i as usize).copied()),
            _ => None,
        }
    }

    fn cheatsheet_rows(&self) -> Vec<(String, String)> {
        CMD_TABLE
            .iter()
            .filter_map(|c| {
                let key = self.binding_text(c.cmd);
                if key.is_empty() {
                    None
                } else {
                    Some((c.label.to_string(), key))
                }
            })
            .collect()
    }

    fn cheatsheet_max_rows(&self, bh: usize) -> usize {
        let ch = self.renderer.cell_h().max(1);
        let pad = self.px(8).max(0) as usize;
        let row_h = (ch + self.px(4).max(0) as usize).max(1);
        let avail = (bh as i32 - self.tab_bar_h - self.px(16)).max(0) as usize;
        let fixed = pad * 2 + ch + self.px(8).max(0) as usize;
        (avail.saturating_sub(fixed) / row_h).max(1)
    }

    fn cheatsheet_scroll_bounds(&self) -> (usize, usize) {
        let rows = self.cheatsheet_rows().len();
        let (_, bh) = self.buf_size();
        let max_rows = self.cheatsheet_max_rows(bh.max(1) as usize);
        let (_, visible, total) = cheatsheet_geometry(rows, max_rows);
        (visible, total.saturating_sub(visible))
    }

    fn draw_cheatsheet(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let cw = self.renderer.cell_w().max(1) as i32;
        let ch = self.renderer.cell_h().max(1) as i32;
        let rows = self.cheatsheet_rows();
        if rows.is_empty() {
            return;
        }
        let pad = self.px(8);
        let pad_x = self.px(10);
        let row_h = ch + self.px(4);
        let gap = self.px(12);
        let w = self.px(840).min(bw as i32 - self.px(20)).max(self.px(260));
        let avail_h = bh as i32 - self.tab_bar_h - self.px(16);
        let max_rows = self.cheatsheet_max_rows(bh);
        let (ncols, used_rows, total_rows) = cheatsheet_geometry(rows.len(), max_rows);
        let max_scroll = total_rows.saturating_sub(used_rows);
        let scroll = self.cheatsheet_scroll.min(max_scroll);
        let h = (pad * 2 + ch + self.px(8) + row_h * used_rows as i32).min(avail_h.max(row_h));
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        let bg = self.renderer.theme.surface2;
        let fg = self.renderer.theme.ui_fg;
        let accent = self.renderer.theme.accent;
        let title_col = self.renderer.theme.text_dim;
        let sh = self.px(2).max(1);
        let x = ((bw as i32 - w) / 2).max(0);
        let y = (self.tab_bar_h + self.px(8)).max(self.px(28)).min((bh as i32 - h).max(0));
        render::blend_rect(pixels, bw, bh, full, Rect::new(x + sh, y + sh, w, h), 0x000000, 120);
        render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(x, y, w, h), bg);
        render::draw_border(pixels, bw, bh, full, Rect::new(x, y, w, h), accent, self.px(1).max(1));
        let base0 = y + pad + self.renderer.fonts.baseline;
        let max_title = ((w - 2 * pad_x).max(1) / cw) as usize;
        let title_text = if total_rows > used_rows {
            format!(
                "Key bindings {}-{} of {} (Up/Down/PgUp/PgDn scroll, Esc close)",
                scroll + 1,
                (scroll + used_rows).min(total_rows),
                total_rows
            )
        } else {
            "Key bindings (press any key to close)".to_string()
        };
        let title = fit_text(&title_text, max_title);
        self.renderer.draw_ui_text(pixels, bw, bh, full, x + pad_x, base0, &title, 0, title_col);
        let col_w = ((w - 2 * pad_x - gap * (ncols as i32 - 1)) / ncols as i32).max(cw);
        let maxc = (col_w / cw).max(1) as usize;
        for dr in 0..used_rows {
            for col in 0..ncols {
                let idx = (scroll + dr) * ncols + col;
                let Some((label, key)) = rows.get(idx) else { continue };
                let text = fit_text(&format!("{}  {}", label, key), maxc);
                let ry = y + pad + ch + self.px(8) + row_h * dr as i32;
                let rx = x + pad_x + col as i32 * (col_w + gap);
                let base = ry + (row_h - ch) / 2 + self.renderer.fonts.baseline;
                self.renderer.draw_ui_text(pixels, bw, bh, full, rx, base, &text, 0, fg);
            }
        }
    }

    fn binding_text(&self, cmd: Cmd) -> String {
        let Some(b) = self.bindings.iter().find(|b| b.cmd == cmd) else { return String::new() };
        let mut s = String::new();
        if b.ctrl { s.push_str("ctrl+"); }
        if b.alt { s.push_str("alt+"); }
        if b.shift { s.push_str("shift+"); }
        let key = match b.key {
            KEY_Return => "enter".to_string(),
            KEY_Escape => "esc".to_string(),
            KEY_Tab => "tab".to_string(),
            KEY_BackSpace => "backspace".to_string(),
            KEY_Insert => "insert".to_string(),
            KEY_Delete => "delete".to_string(),
            KEY_Home => "home".to_string(),
            KEY_End => "end".to_string(),
            KEY_Page_Up => "page_up".to_string(),
            KEY_Page_Down => "page_down".to_string(),
            KEY_Left => "left".to_string(),
            KEY_Right => "right".to_string(),
            KEY_Up => "up".to_string(),
            KEY_Down => "down".to_string(),
            KEY_F1 => "f1".to_string(), KEY_F2 => "f2".to_string(), KEY_F3 => "f3".to_string(),
            KEY_F4 => "f4".to_string(), KEY_F5 => "f5".to_string(), KEY_F6 => "f6".to_string(),
            KEY_F7 => "f7".to_string(), KEY_F8 => "f8".to_string(), KEY_F9 => "f9".to_string(),
            KEY_F10 => "f10".to_string(), KEY_F11 => "f11".to_string(), KEY_F12 => "f12".to_string(),
            KEY_space => "space".to_string(),
            k if (0x20..0x7f).contains(&k) => (k as u8 as char).to_string(),
            k => format!("0x{:x}", k),
        };
        s.push_str(&key);
        s
    }

    fn update_ime_cursor_rect(&mut self) {
        let Some(ti) = self.text_input.as_ref() else { return };
        let id = self.focus_id();
        let Some(rect) = self.pane_rects.get(&id).copied() else { return };
        let Some(p) = self.panes.get(&id) else { return };
        let inner = self.inner_rect(rect);
        let cw = self.renderer.cell_w() as i32;
        let ch = self.renderer.cell_h() as i32;
        let sb = p.term.scrollback.len() as isize;
        let (cx, cy) = p.term.cursor();
        let row = (sb + cy as isize) - (sb - p.scroll_offset.min(p.term.scrollback.len()) as isize);
        let sx = self.scale.max(0.1);
        let x = ((inner.x + cx as i32 * cw) as f32 / sx).round() as i32;
        let y = ((inner.y + (row.max(0) as i32) * ch) as f32 / sx).round() as i32;
        let w = (cw as f32 / sx).round().max(1.0) as i32;
        let h = (ch as f32 / sx).round().max(1.0) as i32;
        let rect = (x, y, w, h);
        if self.ime_rect != Some(rect) {
            self.ime_rect = Some(rect);
            ti.set_cursor_rectangle(x, y, w, h);
            ti.commit();
        }
    }

    fn draw_status_bar(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let Some(text) = self.status_bar_text() else { return };
        let cw = self.renderer.cell_w().max(1) as i32;
        let ch = self.renderer.cell_h().max(1) as i32;
        let h = ch + self.px(8);
        let r = Rect::new(0, bh as i32 - h, bw as i32, h);
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        let bg = self.renderer.theme.surface;
        let fg = self.renderer.theme.ui_fg;
        render::fill_rect_opaque(pixels, bw, bh, full, r, bg);
        let base = r.y + (h - ch) / 2 + self.renderer.fonts.baseline;
        let maxc = ((r.w - self.px(8)) / cw).max(1) as usize;
        let short = fit_text(&text, maxc);
        self.renderer.draw_ui_text(pixels, bw, bh, r, self.px(4), base, &short, 0, fg);
    }

    /// Rows that change when only the blink state flips: the focused
    /// cursor row plus rows holding blink-attribute cells, per pane.
    fn blink_rows(&self, rects: &[(u64, Rect)], focus: u64) -> HashMap<u64, Vec<usize>> {
        let chh = (self.renderer.fonts.cell_h as i32).max(1);
        let mut out: HashMap<u64, Vec<usize>> = HashMap::new();
        for (id, rect) in rects {
            let Some(p) = self.panes.get(id) else { continue };
            let inner = self.inner_rect(*rect);
            let vis_rows = ((inner.h / chh).max(0) as usize).min(p.term.rows());
            let sb = p.term.scrollback.len();
            let top = sb.saturating_sub(p.scroll_offset.min(sb));
            let mut rows: Vec<usize> = Vec::new();
            if *id == focus && p.scroll_offset == 0 && p.term.cursor_visible {
                rows.push(p.term.cursor().1);
            }
            for y in 0..vis_rows {
                let has_blink = p
                    .term
                    .line_cells(top + y)
                    .map(|line| line.iter().any(|c| c.attrs() & A_BLINK != 0))
                    .unwrap_or(false);
                if has_blink && !rows.contains(&y) {
                    rows.push(y);
                }
            }
            rows.sort_unstable();
            rows.dedup();
            if !rows.is_empty() {
                out.insert(*id, rows);
            }
        }
        out
    }

    fn draw(&mut self) {
        if !self.configured || self.width <= 0 || self.height <= 0 {
            return;
        }
        let (bw, bh) = self.buf_size();
        if bw <= 0 || bh <= 0 {
            return;
        }
        // Prefer the last committed buffer when free: partial redraws
        // then skip the whole-frame copy from the previous frame.
        let preferred = self.last_committed.and_then(|id| {
            self.buffers.iter().position(|b| {
                b.id == id && !b.busy && !b.retired && b.width == bw && b.height == bh
            })
        });
        let mut buf = match preferred.or_else(|| {
            self.buffers
                .iter()
                .position(|b| !b.busy && !b.retired && b.width == bw && b.height == bh)
        }) {
            Some(i) => self.buffers.remove(i),
            None => {
                // Keep up to two live buffers: compositors may hold the current
                // buffer until the next commit replaces it, so waiting for its
                // release before committing again would deadlock. If both are
                // busy, leave needs_render set and retry after the next release.
                let live = self.buffers.iter().filter(|b| b.width == bw && b.height == bh && !b.retired).count();
                if live >= 2 {
                    return;
                }
                let id = self.next_buffer_id;
                self.next_buffer_id = self.next_buffer_id.wrapping_add(1);
                match self.make_buffer(bw, bh, id) {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("vesper: shm buffer: {}", e);
                        return;
                    }
                }
            }
        };
        let title = if let Some(t) = &self.cfg.title {
            t.clone()
        } else {
            self.tab_title(self.active_tab)
        };
        if title != self.last_title {
            self.last_title = title.clone();
            self.toplevel.set_title(title);
        }
        let bw = buf.width as usize;
        let bh = buf.height as usize;
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        let tab_h = self.tab_bar_h;
        let focus = self.focus_id();
        let (qfg, qbg) = (self.renderer.theme.fg, self.renderer.theme.bg);
        for p in self.panes.values_mut() {
            // Applications that set their own OSC 10/11 colors keep them; others
            // follow the configured theme, including after OSC 110/111 resets.
            p.term.set_theme_colors(qfg, qbg);
        }
        let theme_alpha = self.renderer.theme.alpha;
        let theme_bg = self.renderer.theme.bg;
        let base_bg = render::premult(theme_bg, theme_alpha);
        let mut rects = std::mem::take(&mut self.rects_buf);
        rects.clear();
        rects.extend(self.pane_rects.iter().map(|(k, v)| (*k, *v)));
        let mut synced_rects = std::mem::take(&mut self.synced_buf);
        synced_rects.clear();
        synced_rects.extend(
            rects
                .iter()
                .filter_map(|(id, r)| self.panes.get(id).filter(|p| p.term.sync_output).map(|_| *r)),
        );
        let mut sync_snaps: Vec<(Rect, Vec<u32>)> = Vec::new();
        if !synced_rects.is_empty() {
            let prev_pixels = self
                .last_committed
                .and_then(|id| {
                    self.buffers
                        .iter()
                        .find(|b| b.id == id && b.width == bw as i32 && b.height == bh as i32 && !b.retired)
                })
                .map(|b| b.pixels_ref());
            let src: Option<&[u32]> = prev_pixels.or_else(|| {
                if Some(buf.id) == self.last_committed { Some(buf.pixels_ref()) } else { None }
            });
            if let Some(src) = src {
                let bounds = Rect::new(0, 0, bw as i32, bh as i32);
                for r in &synced_rects {
                    let c = r.intersect(&bounds);
                    if c.w <= 0 || c.h <= 0 {
                        continue;
                    }
                    let mut data = Vec::with_capacity((c.w as usize) * (c.h as usize));
                    for y in c.y..c.y + c.h {
                        let a = y as usize * bw + c.x as usize;
                        data.extend_from_slice(&src[a..a + c.w as usize]);
                    }
                    sync_snaps.push((c, data));
                }
            }
        }
        let have_sync_snap = sync_snaps.len() == synced_rects.len();
        // Blink-only partial redraw: when nothing but the blink state
        // changed, reuse the previous frame and repaint only cursor /
        // blink rows. Any other change falls back to a full draw.
        let prev_ok = match self.last_committed {
            Some(id) if id == buf.id => true,
            Some(id) => self.buffers.iter().any(|b| {
                b.id == id && b.width == bw as i32 && b.height == bh as i32 && !b.retired
            }),
            None => false,
        };
        // Row signatures for this frame: changed rows vs the stored
        // ones are exactly what a dirty-row partial repaint must redo.
        // Full-screen TUIs rewrite the whole screen per keystroke but
        // change only a few rows, so this skips most shaping/blitting.
        let no_overlay = self.palette.is_none()
            && !self.search_mode
            && !self.url_mode
            && self.action_menu.is_none()
            && self.tab_menu.is_none()
            && self.nav_menu.is_none()
            && self.copy_edit.is_none()
            && !self.copy_mode
            && self.ime_preedit.is_empty()
            && self.dnd_offer.is_none()
            && self.pending_confirm.is_none()
            && self.prefs.is_none()
            && self.notifications_state.is_none()
            && self.tab_rename.is_none()
            && self.error_panel.is_none()
            && self.fatal_error.is_none()
            && self.toasts.is_empty()
            && !self.tooltip_shown
            && self.status_bar_text().is_none();
        let bell_now = now_ms(self.start) < self.bell_flash_at;
        let panes_plain = rects.iter().all(|(id, _)| {
            self.panes.get(id).map(|p| {
                p.selection.is_none() && p.scroll_offset == 0 && p.term.images.is_empty()
            }).unwrap_or(false)
        });
        let frame_clean_now = no_overlay && panes_plain && synced_rects.is_empty() && !bell_now;
        let cell_wi = (self.renderer.fonts.cell_w as i32).max(1);
        let cell_hi = (self.renderer.fonts.cell_h as i32).max(1);
        let mut theme_sig: u64 = 0xcbf29ce484222325;
        {
            let t = &self.renderer.theme;
            theme_sig = sig_mix(theme_sig, t.fg as u64);
            theme_sig = sig_mix(theme_sig, t.bg as u64);
            theme_sig = sig_mix(theme_sig, t.cursor as u64);
            theme_sig = sig_mix(theme_sig, t.selection as u64);
            theme_sig = sig_mix(theme_sig, t.alpha as u64);
            theme_sig = sig_mix(theme_sig, t.dark as u64);
            theme_sig = sig_mix(theme_sig, self.renderer.scheme as u64);
            theme_sig = sig_mix(theme_sig, self.renderer.fonts.cell_w as u64);
            theme_sig = sig_mix(theme_sig, self.renderer.fonts.cell_h as u64);
            theme_sig = sig_mix(theme_sig, self.renderer.fonts.baseline as u64);
            for o in self.renderer.overrides.ansi {
                theme_sig = sig_mix(theme_sig, o.map(|c| c as u64 + 1).unwrap_or(0));
            }
        }
        // Reuse last frame's scratch vectors instead of allocating
        // fresh maps/vecs per draw; only live pane ids survive.
        let mut pending_sigs = std::mem::take(&mut self.sigs_scratch);
        pending_sigs.retain(|id, _| rects.iter().any(|(r, _)| r == id));
        let mut changed_map = std::mem::take(&mut self.changed_buf);
        changed_map.retain(|id, _| rects.iter().any(|(r, _)| r == id));
        for (id, rect) in &rects {
            let Some(p) = self.panes.get(id) else { continue };
            let inner = self.inner_rect(*rect);
            let vis_rows = ((inner.h / cell_hi).max(0) as usize).min(p.term.rows());
            let vis_cols = ((inner.w / cell_wi).max(0) as usize).min(p.term.cols());
            let mut base = theme_sig;
            base = sig_mix(base, palette_sig(&p.term));
            base = sig_mix(base, vis_cols as u64);
            base = sig_mix(base, p.term.query_fg as u64);
            base = sig_mix(base, p.term.query_bg as u64);
            base = sig_mix(base, p.term.fg_explicit as u64);
            base = sig_mix(base, p.term.bg_explicit as u64);
            base = sig_mix(base, p.term.cursor_override.map(|c| c as u64 + 1).unwrap_or(0));
            let sb = p.term.scrollback.len();
            let top = sb.saturating_sub(p.scroll_offset.min(sb));
            let cursor_on = self.cursor_on && self.focused && *id == focus;
            let mut sigs = pending_sigs.remove(id).unwrap_or_default();
            sigs.clear();
            for y in 0..vis_rows {
                sigs.push(row_sig(&p.term, top + y, y, base, cursor_on, self.cursor_on));
            }
            let mut changed = changed_map.remove(id).unwrap_or_default();
            changed.clear();
            match self.pane_sigs.get(id) {
                Some(old) if old.len() == sigs.len() => {
                    changed.extend((0..vis_rows).filter(|&y| old[y] != sigs[y]));
                }
                _ => changed.extend(0..vis_rows),
            }
            changed_map.insert(*id, changed);
            pending_sigs.insert(*id, sigs);
        }
        let partial_rows: Option<HashMap<u64, Vec<usize>>> = if self.blink_pending
            && !self.needs_render
            && self.focused
            && prev_ok
            && !self.panes.values().any(|p| p.dirty)
            && synced_rects.is_empty()
            && no_overlay
        {
            Some(self.blink_rows(&rects, focus))
        } else if !self.needs_render
            && self.focused
            && prev_ok
            && self.frame_clean
            && frame_clean_now
        {
            Some(changed_map)
        } else {
            None
        };
        // Damage bands for partials come from the rows just repainted,
        // so no full-frame pixel hash is needed on this path.
        let partial_damage: Option<Vec<(i32, i32)>> = partial_rows.as_ref().map(|map| {
            let mut bands: Vec<(i32, i32)> = Vec::new();
            if !self.blink_pending && tab_h > 0 {
                bands.push((0, tab_h));
            }
            for (id, rect) in &rects {
                let inner = self.inner_rect(*rect);
                if let Some(rows) = map.get(id) {
                    for y in rows {
                        bands.push((inner.y + *y as i32 * cell_hi, cell_hi));
                    }
                }
                if let Some((_, _, top, track_h, _, _, _)) = self.scrollbar_metrics(*id) {
                    bands.push((top, track_h));
                }
            }
            bands.sort_unstable();
            let mut merged: Vec<(i32, i32)> = Vec::with_capacity(bands.len());
            for (y0, h) in bands {
                if h <= 0 {
                    continue;
                }
                match merged.last_mut() {
                    Some(last) if y0 <= last.0 + last.1 => {
                        let end = (last.0 + last.1).max(y0 + h);
                        last.1 = end - last.0;
                    }
                    _ => merged.push((y0, h)),
                }
            }
            merged
        });
        let partial = partial_rows.is_some();
        {
            let buf_id = buf.id;
            let pixels = buf.pixels();
            if partial {
                // Start from the previous committed frame; repainted
                // rows below overwrite the blink-affected cells. When
                // the chosen buffer is that frame, it is already in place.
                if Some(buf_id) != self.last_committed {
                    let copied = self.buffers.iter().find(|b| {
                        Some(b.id) == self.last_committed
                            && b.width == bw as i32
                            && b.height == bh as i32
                            && !b.retired
                    });
                    match copied {
                        Some(prev) => pixels.copy_from_slice(prev.pixels_ref()),
                        None => pixels.fill(base_bg),
                    }
                }
            } else {
                pixels.fill(base_bg);
            }
            // Preserve the last rendered pixels of panes holding DEC sync so updates
            // to other panes don't blank them during the sync window.
            for (c, data) in &sync_snaps {
                let row_w = c.w as usize;
                let mut di = 0usize;
                for y in c.y..c.y + c.h {
                    let a = y as usize * bw + c.x as usize;
                    pixels[a..a + row_w].copy_from_slice(&data[di..di + row_w]);
                    di += row_w;
                }
            }
            // Tab bar / CSD title strip. Skipped on blink-only partials
            // (previous frame holds it); dirty-row partials repaint it
            // because tab titles change with pane output.
            if !(partial && self.blink_pending) && tab_h > 0 {
                let ui_bg = self.renderer.theme.ui_bg;
                let ui_fg = self.renderer.theme.ui_fg;
                let active_bg = self.renderer.theme.ui_active_bg;
                let active_fg = self.renderer.theme.ui_active_fg;
                let split = self.renderer.theme.split;
                render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(0, 0, bw as i32, tab_h), ui_bg);
                let line_h = self.px(1).max(1);
                render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(0, tab_h - line_h, bw as i32, line_h), split);
                let (hits, plus, overflow) = self.tab_layout_full();
                let th = self.renderer.fonts.cell_h as i32;
                let baseline = (tab_h - th) / 2 + self.renderer.fonts.baseline;
                let cw = self.renderer.cell_w() as i32;
                let pad_title = self.px(6);
                let pad_close = self.px(4);
                let accent_h = self.px(2).max(1);
                let sel_bg = palette_selected_bg(&self.renderer.theme);
                if let Some(mb) = self.menu_button() {
                    let hover = mb.contains(self.pointer_pos.0, self.pointer_pos.1);
                    render::fill_rect_opaque(pixels, bw, bh, full, mb, if hover { sel_bg } else { ui_bg });
                    render::draw_border(pixels, bw, bh, full, mb, split, self.px(1).max(1));
                    let label = "≡";
                    let tw = display_width(label) as i32 * cw;
                    self.renderer.draw_ui_text(pixels, bw, bh, mb, mb.x + ((mb.w - tw) / 2).max(0), baseline, label, 0, ui_fg);
                }
                for hit in hits.iter() {
                    let active = hit.idx == self.active_tab;
                    let bg = if active { active_bg } else { ui_bg };
                    let fg = if active { active_fg } else { ui_fg };
                    let hover_tab = hit.tab.contains(self.pointer_pos.0, self.pointer_pos.1);
                    render::fill_rect_opaque(pixels, bw, bh, full, hit.tab, if hover_tab && !active { sel_bg } else { bg });
                    if active {
                        let accent = self.renderer.theme.cursor;
                        render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(hit.tab.x, hit.tab.y + hit.tab.h - accent_h, hit.tab.w, accent_h), accent);
                    }
                    let title = self.tab_title(hit.idx);
                    let max_cols = ((hit.close.x - hit.tab.x - pad_title - pad_close).max(cw) / cw).max(1) as usize;
                    let short = fit_text(&title, max_cols);
                    self.renderer.draw_ui_text(pixels, bw, bh, hit.tab, hit.tab.x + pad_title, baseline, &short, 0, fg);
                    let close_hover = hit.close.contains(self.pointer_pos.0, self.pointer_pos.1);
                    if close_hover {
                        render::blend_rect(pixels, bw, bh, full, hit.close, 0xb33a3a, 180);
                    }
                    let cx = hit.close.x + pad_close;
                    self.renderer.draw_ui_text(pixels, bw, bh, hit.close, cx, baseline, "x", 0, fg);
                }
                if let Some(ov) = overflow {
                    let hover = ov.contains(self.pointer_pos.0, self.pointer_pos.1);
                    render::fill_rect_opaque(pixels, bw, bh, full, ov, if hover { sel_bg } else { ui_bg });
                    let label = "»";
                    let tw = display_width(label) as i32 * cw;
                    self.renderer.draw_ui_text(pixels, bw, bh, ov, ov.x + ((ov.w - tw) / 2).max(0), baseline, label, 0, ui_fg);
                }
                let m3 = self.px(3);
                let plus_hover = plus.contains(self.pointer_pos.0, self.pointer_pos.1);
                render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(plus.x, m3, plus.w, (tab_h - m3).max(1)), if plus_hover { sel_bg } else { ui_bg });
                self.renderer.draw_ui_text(pixels, bw, bh, plus, plus.x + self.px(5), baseline, "+", 0, ui_fg);
                // Client-side window controls (minimize, maximize, close).
                if let Some(btns) = self.window_buttons() {
                    let glyphs = ["-", "□", "x"];
                    for (i, b) in btns.iter().enumerate() {
                        let hover = b.contains(self.pointer_pos.0, self.pointer_pos.1);
                        let bg = if i == 2 && hover {
                            0xb33a3a
                        } else if hover {
                            sel_bg
                        } else {
                            ui_bg
                        };
                        render::fill_rect_opaque(pixels, bw, bh, full, *b, bg);
                        let text = glyphs[i];
                        let tw = display_width(text) as i32 * cw;
                        let tx = b.x + (b.w - tw) / 2;
                        self.renderer.draw_ui_text(pixels, bw, bh, *b, tx, baseline, text, 0, ui_fg);
                    }
                }
            }
            // Panes.
            let bell_flash = now_ms(self.start) < self.bell_flash_at;
            for (id, rect) in rects.iter() {
                let Some(p) = self.panes.get(id) else { continue };
                // DEC synchronized output: skip this pane until it flushes or the
                // timeout expires; other tabs/panes stay live.
                if p.term.sync_output && have_sync_snap {
                    continue;
                }
                let view = View {
                    cursor_on: self.cursor_on && self.focused && *id == focus,
                    scroll_offset: p.scroll_offset,
                    selection: p.selection,
                    cursor_style: p.term.cursor_shape(),
                    dim: self.cfg.inactive_dim && *id != focus,
                    blink_on: self.cursor_on,
                };
                let inner = self.inner_rect(*rect);
                let only = partial_rows.as_ref().map(|m| {
                    m.get(id).map(|v| v.as_slice()).unwrap_or(&[])
                });
                self.renderer.render_pane(pixels, bw, bh, inner, &p.term, &view, only);
                if let Some((sx, x1, top, track_h, thumb_h, metric_sb, rows)) = self.scrollbar_metrics(*id) {
                    let total = (metric_sb + rows) as i64;
                    let max_top = (track_h - thumb_h).max(0);
                    let view_start = (metric_sb - p.scroll_offset.min(metric_sb)) as i64;
                    let denom = (total - rows as i64).max(1);
                    let ty = top + (max_top as i64 * view_start / denom) as i32;
                    let sw = (x1 - sx).max(1);
                    if partial {
                        // Erase the copied track first: it is alpha-blended,
                        // so drawing it over the previous frame would darken it.
                        render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(sx, top, sw, track_h), base_bg);
                    }
                    let track = self.renderer.theme.split;
                    let thumb = self.renderer.theme.cursor;
                    render::blend_rect(pixels, bw, bh, full, Rect::new(sx, top, sw, track_h), track, 150);
                    render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(sx, ty, sw, thumb_h), thumb);
                    let accent = self.renderer.theme.accent;
                    for my in self.scrollbar_search_marks(*id, top, track_h) {
                        render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(sx.saturating_sub(self.px(1)), my - self.px(1).max(1), sw + self.px(2), self.px(2).max(2)), accent);
                    }
                }
            }
            // Inline IME preedit at the focused cursor cell.
            if !self.ime_preedit.is_empty() {
                if let (Some(rect), Some(p)) = (self.pane_rects.get(&focus).copied(), self.panes.get(&focus)) {
                    let inner = self.inner_rect(rect);
                    let cw = self.renderer.cell_w() as i32;
                    let ch = self.renderer.cell_h() as i32;
                    let sb = p.term.scrollback.len() as isize;
                    let (cx, cy) = p.term.cursor();
                    let row = ((sb + cy as isize) - (sb - p.scroll_offset.min(p.term.scrollback.len()) as isize)).max(0) as i32;
                    let x = inner.x + cx as i32 * cw;
                    let y = inner.y + row * ch;
                    let w = (display_width(&self.ime_preedit) as i32 * cw).max(cw).min((inner.x + inner.w - x).max(cw));
                    let bg = self.renderer.theme.ui_active_bg;
                    let fg = self.renderer.theme.ui_active_fg;
                    render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(x, y, w, ch), bg);
                    let base = y + self.renderer.fonts.baseline;
                    self.renderer.draw_ui_text(pixels, bw, bh, inner, x, base, &self.ime_preedit, 0, fg);
                }
            }
            if bell_flash {
                if let Some(rect) = self.pane_rects.get(&focus).copied() {
                    let accent = self.renderer.theme.cursor;
                    render::draw_border(pixels, bw, bh, full, rect, accent, self.px(2).max(2));
                }
            }
            if rects.len() > 1 {
                let border = self.renderer.theme.border;
                let split = self.renderer.theme.hairline;
                let t = self.px(1).max(1);
                for (id, rect) in rects.iter() {
                    let col = if *id == focus { border } else { split };
                    render::draw_border(pixels, bw, bh, full, *rect, col, t);
                }
            }
            if self.copy_mode && self.copy_edit.is_none() {
                self.draw_copy_toolbar(pixels, bw, bh);
            }
            if self.search_mode {
                self.draw_search_panel(pixels, bw, bh);
            }
            if self.url_mode {
                self.draw_url_overlays(pixels, bw, bh);
            }
            if self.action_menu.is_some() {
                self.draw_action_menu(pixels, bw, bh);
            }
            if self.tab_menu.is_some() {
                self.draw_tab_menu(pixels, bw, bh);
            }
            if self.nav_menu.is_some() {
                self.draw_nav_menu(pixels, bw, bh);
            }
            if self.dnd_offer.is_some() {
                if let Some(id) = self.pane_at(self.dnd_pos.0, self.dnd_pos.1) {
                    if let Some(rect) = self.pane_rects.get(&id).copied() {
                        let accent = self.renderer.theme.accent;
                        render::blend_rect(pixels, bw, bh, full, rect, accent, 35);
                        render::draw_border(pixels, bw, bh, full, rect, accent, self.px(2).max(2));
                    }
                }
            }
            if let Some(drag) = &self.pane_drag {
                if let (Some(target), Some(zone)) = (drag.target, drag.zone) {
                    if let Some(rect) = self.pane_rects.get(&target).copied() {
                        let accent = self.renderer.theme.accent;
                        if zone == DropZone::Swap {
                            render::blend_rect(pixels, bw, bh, full, rect, accent, 25);
                        } else if let Some(pr) = drop_preview_rect(rect, zone) {
                            render::blend_rect(pixels, bw, bh, full, pr, accent, 70);
                        }
                        render::draw_border(pixels, bw, bh, full, rect, accent, self.px(2).max(2));
                    }
                }
            }
            if self.status_bar_text().is_some() {
                self.draw_status_bar(pixels, bw, bh);
            }
            self.draw_toasts(pixels, bw, bh);
            if self.palette.is_some() {
                self.draw_palette(pixels, bw, bh);
            }
            if self.copy_edit.is_some() {
                self.draw_copy_editor(pixels, bw, bh);
            }
            if self.prefs.is_some() {
                self.draw_prefs(pixels, bw, bh);
            }
            if self.notifications_state.is_some() {
                self.draw_notifications(pixels, bw, bh);
            }
            if self.tab_rename.is_some() {
                self.draw_rename_dialog(pixels, bw, bh);
            }
            if self.pending_confirm.is_some() {
                self.draw_confirm_dialog(pixels, bw, bh);
            }
            if self.error_panel.is_some() || self.fatal_error.is_some() {
                self.draw_error_dialog(pixels, bw, bh);
            }
            if self.cheatsheet {
                self.draw_cheatsheet(pixels, bw, bh);
            }
            self.draw_tooltip(pixels, bw, bh);
        }
        // Damage only rows that changed since the previous committed frame. We keep
        // one 64-bit hash per row instead of a full-frame shadow buffer.
        // Partial redraws already know their bands, so they skip the
        // full-frame hash and only refresh hashes inside those bands.
        let mut spans: Vec<(i32, i32)> = Vec::new();
        if let Some(bands) = &partial_damage {
            let cur = buf.pixels_ref();
            let bw_u = buf.width as usize;
            for &(y0, h) in bands.iter() {
                for y in y0..y0 + h {
                    if y < 0 {
                        continue;
                    }
                    let yu = y as usize;
                    if yu < self.row_hashes.len() {
                        self.row_hashes[yu] = hash_row(&cur[yu * bw_u..(yu + 1) * bw_u]);
                    }
                }
            }
            spans.clone_from(bands);
        } else {
            let cur = buf.pixels_ref();
            let bw_u = buf.width as usize;
            let rows = buf.height as usize;
            let first_frame = self.row_hashes.len() != rows;
            if first_frame {
                self.row_hashes.clear();
            }
            let mut in_span = false;
            let mut span_start = 0i32;
            for y in 0..rows {
                let h = hash_row(&cur[y * bw_u..(y + 1) * bw_u]);
                let changed = first_frame || self.row_hashes[y] != h;
                if first_frame {
                    self.row_hashes.push(h);
                } else {
                    self.row_hashes[y] = h;
                }
                if changed {
                    if !in_span {
                        in_span = true;
                        span_start = y as i32;
                    }
                } else if in_span {
                    in_span = false;
                    spans.push((span_start, y as i32 - span_start));
                }
            }
            if in_span {
                spans.push((span_start, rows as i32 - span_start));
            }
        }
        let surface = &self.surface;
        surface.attach(Some(&buf.buffer), 0, 0);
        for (y0, h) in &spans {
            surface.damage_buffer(0, *y0, buf.width, *h);
        }
        buf.busy = true;
        self.last_committed = Some(buf.id);
        self.needs_render = false;
        self.blink_pending = false;
        std::mem::swap(&mut self.pane_sigs, &mut pending_sigs);
        self.sigs_scratch = pending_sigs;
        self.changed_buf = partial_rows.unwrap_or_default();
        self.rects_buf = rects;
        self.synced_buf = synced_rects;
        self.frame_clean = frame_clean_now;
        surface.commit();
        self.buffers.push(buf);
        if self.buffers.len() > 1 {
            self.buffer_trim_at = now_ms(self.start) + 250;
        }
        self.idle_trim_at = now_ms(self.start) + 600;
        if !self.activation_requested {
            self.activation_requested = true;
            self.request_activation();
        }
    }

    fn request_activation(&mut self) {
        let Some(act) = self.activation.clone() else {
            return;
        };
        if let Some(tok) = self.pending_activation.take() {
            act.activate(tok, &self.surface);
        } else if self.activation_token.is_none() {
            let tok = act.get_activation_token(&self.qh, ());
            tok.set_surface(&self.surface);
            tok.set_app_id("vesper".into());
            tok.commit();
            self.activation_token = Some(tok);
        }
    }

    fn handle_ime_commit(&mut self, text: &str) {
        if self.cheatsheet {
            return;
        }
        if self.pending_confirm.is_some() {
            let accept = text.chars().any(|c| c.eq_ignore_ascii_case(&'y') || c == '\n' || c == '\r');
            let cancel = text.chars().any(|c| c.eq_ignore_ascii_case(&'n'));
            if accept || cancel {
                if let Some(pc) = self.pending_confirm.take() {
                    if accept {
                        self.execute_pending_confirm(pc);
                    }
                }
                self.relayout();
                self.needs_render = true;
            }
            return;
        }
        if self.palette.is_some() {
            let clean: String = text.chars().filter(|c| !c.is_control()).collect();
            if !clean.is_empty() {
                if let Some(st) = self.palette.as_mut() {
                    if let Some(e) = st.edit.as_mut() {
                        insert_text_at(&mut e.buffer, &mut e.cursor, &clean);
                    } else {
                        insert_text_at(&mut st.query, &mut st.cursor, &clean);
                        st.selected = 0;
                    }
                    st.edit_error = None;
                }
                self.needs_render = true;
            }
            return;
        }
        if self.search_mode {
            let clean: String = text.chars().filter(|c| !c.is_control()).collect();
            if !clean.is_empty() {
                insert_text_at(&mut self.search_query, &mut self.search_cursor, &clean);
                self.search_query_changed();
            }
            return;
        }
        if self.tab_rename.is_some() {
            let clean: String = text.chars().filter(|c| !c.is_control()).collect();
            if !clean.is_empty() {
                if let Some(st) = self.tab_rename.as_mut() {
                    insert_text_at(&mut st.buffer, &mut st.cursor, &clean);
                }
                self.needs_render = true;
            }
            return;
        }
        if self.prefs.is_some() {
            if let Some(e) = self.prefs.as_mut().and_then(|st| st.edit.as_mut()) {
                let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                if !clean.is_empty() {
                    insert_text_at(&mut e.buffer, &mut e.cursor, &clean);
                    self.needs_render = true;
                }
            }
            return;
        }
        if self.copy_edit.is_some() {
            let clean: String = text
                .chars()
                .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
                .collect();
            if !clean.is_empty() {
                if let Some(e) = self.copy_edit.as_mut() {
                    insert_text_at(&mut e.buffer, &mut e.cursor, &clean);
                }
                self.needs_render = true;
            }
            return;
        }
        if self.copy_mode {
            return;
        }
        if let Some(p) = self.focus_pane_mut() {
            p.queue_write(text.as_bytes());
            p.scroll_offset = 0;
            p.selection = None;
        }
        self.cursor_on = true;
        self.blink_at = now_ms(self.start) + 530;
        self.needs_render = true;
    }

    /// Handle IME DeleteSurroundingText inside modal inputs; returns true when
    /// consumed by a modal (so the PTY must not receive backspaces).
    fn delete_ime_surrounding(&mut self, before: u32, after: u32) -> bool {
        let before = before.min(4096) as usize;
        let after = after.min(4096) as usize;
        if let Some(st) = self.palette.as_mut() {
            if let Some(e) = st.edit.as_mut() {
                delete_chars_before(&mut e.buffer, &mut e.cursor, before);
                delete_chars_after(&mut e.buffer, &mut e.cursor, after);
            } else {
                delete_chars_before(&mut st.query, &mut st.cursor, before);
                delete_chars_after(&mut st.query, &mut st.cursor, after);
            }
            st.selected = 0;
            self.needs_render = true;
            return true;
        }
        if self.search_mode {
            delete_chars_before(&mut self.search_query, &mut self.search_cursor, before);
            delete_chars_after(&mut self.search_query, &mut self.search_cursor, after);
            self.search_query_changed();
            return true;
        }
        if self.tab_rename.is_some() {
            if let Some(st) = self.tab_rename.as_mut() {
                delete_chars_before(&mut st.buffer, &mut st.cursor, before);
                delete_chars_after(&mut st.buffer, &mut st.cursor, after);
            }
            self.needs_render = true;
            return true;
        }
        if self.prefs.is_some() {
            if let Some(e) = self.prefs.as_mut().and_then(|st| st.edit.as_mut()) {
                delete_chars_before(&mut e.buffer, &mut e.cursor, before);
                delete_chars_after(&mut e.buffer, &mut e.cursor, after);
                self.needs_render = true;
            }
            return true;
        }
        if let Some(e) = self.copy_edit.as_mut() {
            delete_chars_before(&mut e.buffer, &mut e.cursor, before);
            delete_chars_after(&mut e.buffer, &mut e.cursor, after);
            self.needs_render = true;
            return true;
        }
        self.copy_mode || self.pending_confirm.is_some() || self.url_mode || self.cheatsheet
    }

    fn handle_action_key(&mut self, ev: &KeyEvent) {
        if ev.keysym == KEY_Escape {
            self.close_action_menu();
            return;
        }
        let n = self.action_menu.as_ref().map(|m| m.items.len()).unwrap_or(0);
        match ev.keysym {
            KEY_Up | KEY_k => {
                if let Some(m) = self.action_menu.as_mut() {
                    m.selected = wrap_selection(m.selected, n, -1);
                }
                self.needs_render = true;
                return;
            }
            KEY_Down | KEY_j => {
                if let Some(m) = self.action_menu.as_mut() {
                    m.selected = wrap_selection(m.selected, n, 1);
                }
                self.needs_render = true;
                return;
            }
            KEY_Home => {
                if let Some(m) = self.action_menu.as_mut() { m.selected = 0; }
                self.needs_render = true;
                return;
            }
            KEY_End => {
                if let Some(m) = self.action_menu.as_mut() { m.selected = n.saturating_sub(1); }
                self.needs_render = true;
                return;
            }
            KEY_Return | KEY_KP_Enter | KEY_space => {
                if let Some(menu) = self.action_menu.take() {
                    if let Some(a) = menu.items.get(menu.selected).copied() {
                        self.run_menu_action(a, &menu.token, menu.kind, menu.pane);
                    } else {
                        self.action_menu = Some(menu);
                    }
                }
                self.needs_render = true;
                return;
            }
            _ => {}
        }
        let choose = menu_choice(ev);
        if let Some(i) = choose {
            if let Some(menu) = self.action_menu.take() {
                if let Some(a) = menu.items.get(i).copied() {
                    self.run_menu_action(a, &menu.token, menu.kind, menu.pane);
                } else {
                    self.action_menu = Some(menu);
                }
            }
            self.needs_render = true;
        } else {
            self.close_action_menu();
        }
    }

    fn enter_search(&mut self) {
        self.search_mode = true;
        self.search_query.clear();
        self.search_cursor = 0;
        self.search_pos = None;
        self.search_matches = 0;
        self.search_index = 0;
        self.relayout();
        self.needs_render = true;
    }

    fn exit_search(&mut self) {
        self.search_mode = false;
        self.search_query.clear();
        self.search_cursor = 0;
        self.search_pos = None;
        self.search_matches = 0;
        self.search_index = 0;
        self.search_results.clear();
        self.search_buf.clear();
        self.search_error = None;
        self.relayout();
        self.needs_render = true;
    }

    fn search_query_changed(&mut self) {
        self.search_pos = None;
        if self.search_query.is_empty() {
            self.search_matches = 0;
            self.search_index = 0;
            self.search_error = None;
            if let Some(p) = self.focus_pane_mut() {
                p.selection = None;
            }
            self.needs_render = true;
            return;
        }
        self.search_step(true);
    }

    fn handle_search_key(&mut self, ev: &KeyEvent) {
        match ev.keysym {
            KEY_F3 => self.search_step(!ev.shift),
            KEY_Escape => self.exit_search(),
            KEY_Return | KEY_KP_Enter => self.search_step(true),
            KEY_Up if ev.alt => self.search_history_nav(true),
            KEY_Down if ev.alt => self.search_history_nav(false),
            KEY_Down => self.search_step(true),
            KEY_Up => self.search_step(false),
            KEY_Left => {
                self.search_cursor = self.search_cursor.saturating_sub(1);
                self.needs_render = true;
            }
            KEY_Right => {
                self.search_cursor = clamp_cursor(&self.search_query, self.search_cursor + 1);
                self.needs_render = true;
            }
            KEY_Home => {
                self.search_cursor = 0;
                self.needs_render = true;
            }
            KEY_End => {
                self.search_cursor = self.search_query.chars().count();
                self.needs_render = true;
            }
            KEY_BackSpace => {
                delete_chars_before(&mut self.search_query, &mut self.search_cursor, 1);
                self.search_query_changed();
            }
            KEY_Delete => {
                delete_chars_after(&mut self.search_query, &mut self.search_cursor, 1);
                self.search_query_changed();
            }
            _ => {
                if ev.ctrl && key_is_letter(ev, 'v') {
                    let text = String::from_utf8_lossy(&self.clipboard_data).into_owned();
                    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                    if !clean.is_empty() {
                        insert_text_at(&mut self.search_query, &mut self.search_cursor, &clean);
                        self.search_query_changed();
                    }
                    return;
                }
                if !ev.ctrl && !ev.alt {
                    let clean: String = ev.utf8.chars().filter(|c| !c.is_control()).collect();
                    if !clean.is_empty() {
                        insert_text_at(&mut self.search_query, &mut self.search_cursor, &clean);
                        self.search_query_changed();
                    }
                }
            }
        }
    }

    fn repeat_search(&mut self, forward: bool) {
        if self.search_last.is_empty() {
            return;
        }
        if !self.search_mode {
            self.search_mode = true;
            self.search_query = self.search_last.clone();
            self.search_cursor = self.search_query.chars().count();
            self.search_pos = None;
            self.search_matches = 0;
            self.search_index = 0;
            self.relayout();
        }
        self.search_step(forward);
        self.needs_render = true;
    }

    fn search_step(&mut self, forward: bool) {
        let query = self.search_query.clone();
        if self.search_regex {
            if let Some(err) = smart::regex_error(&query) {
                self.search_error = Some(err);
                self.search_matches = 0;
                self.search_index = 0;
                self.search_results.clear();
                self.search_buf.clear();
                self.search_pos = None;
                if let Some(p) = self.focus_pane_mut() {
                    p.selection = None;
                }
                self.needs_render = true;
                return;
            }
        }
        self.search_error = None;
        if !query.is_empty() {
            self.search_last = query.clone();
            self.search_history.retain(|h| h != &query);
            self.search_history.insert(0, query.clone());
            self.search_history.truncate(20);
            self.search_history_idx = None;
        }
        let mut results: Vec<(usize, u64, usize, usize, usize, usize)> = Vec::new();
        if self.cfg.search_all {
            for (ti, tab) in self.tabs.iter().enumerate() {
                let mut leaves = Vec::new();
                leaves_of(&tab.root, &mut leaves);
                for id in leaves {
                    let Some(p) = self.panes.get(&id) else { continue };
                    for m in smart::find_matches_opts(&p.term, &query, self.search_case, self.search_word, self.search_regex) {
                        results.push((ti, id, m.0 .0, m.0 .1, m.1 .0, m.1 .1));
                    }
                }
            }
        } else {
            let ti = self.active_tab;
            let id = self.focus_id();
            if let Some(p) = self.panes.get(&id) {
                for m in smart::find_matches_opts(&p.term, &query, self.search_case, self.search_word, self.search_regex) {
                    results.push((ti, id, m.0 .0, m.0 .1, m.1 .0, m.1 .1));
                }
            }
        }
        self.search_matches = results.len();
        self.search_results = results.clone();
        if results.is_empty() {
            self.search_pos = None;
            self.search_index = 0;
            self.search_buf.clear();
            self.needs_render = true;
            return;
        }
        let cur_tab = self.active_tab;
        let cur_pane = self.focus_id();
        let cur_pos = self.search_pos;
        let cur = results.iter().position(|r| {
            r.0 == cur_tab
                && r.1 == cur_pane
                && (r.2, r.3) == cur_pos.unwrap_or((usize::MAX, usize::MAX))
        });
        let n = results.len();
        let idx = match cur {
            Some(i) => {
                if forward { (i + 1) % n } else { (i + n - 1) % n }
            }
            None => if forward { 0 } else { n - 1 },
        };
        self.search_apply_result(idx);
        self.needs_render = true;
    }

    fn search_apply_result(&mut self, idx: usize) {
        let Some(&(tab_idx, pane_id, sline, scol, eline, ecol)) = self.search_results.get(idx) else { return };
        if tab_idx != self.active_tab {
            self.last_tab = Some(self.active_tab);
            self.active_tab = tab_idx;
        }
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.focus = pane_id;
        }
        self.clear_urgency(pane_id);
        if let Some(p) = self.panes.get_mut(&pane_id) {
            p.term.sync_output = false;
            p.sync_since = None;
            p.selection = Some(Selection::ordered((sline, scol), (eline, ecol)));
            p.select_block = false;
            p.selecting = false;
        }
        self.relayout();
        self.scroll_line_into_view(sline);
        self.search_pos = Some((sline, scol));
        self.search_last_pos = (sline, scol);
        self.search_index = idx;
        self.refresh_search_buf();
    }

    fn refresh_search_buf(&mut self) {
        self.search_buf.clear();
        let focus = self.focus_id();
        for &(_, pane, sline, scol, _, _) in &self.search_results {
            if pane == focus {
                self.search_buf.push((sline, scol));
            }
        }
    }

    fn search_result_preview(&self, idx: usize) -> String {
        let Some(&(tab_idx, pane_id, sline, scol, _, _)) = self.search_results.get(idx) else {
            return String::new();
        };
        let Some(p) = self.panes.get(&pane_id) else { return String::new() };
        let text = p
            .term
            .line_cells(sline)
            .map(|cells| {
                cells
                    .iter()
                    .map(|c| if c.attrs() & crate::term::A_WIDECONT != 0 { '\0' } else { c.ch() })
                    .filter(|c| *c != '\0')
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .unwrap_or_default();
        let prefix = if self.cfg.search_all { format!("T{} ", tab_idx + 1) } else { String::new() };
        let text: String = text.chars().skip(scol.saturating_sub(12)).take(60).collect();
        format!("{}{}:{}  {}", prefix, sline + 1, scol + 1, text)
    }

    fn scrollbar_search_marks(&self, id: u64, top: i32, track_h: i32) -> Vec<i32> {
        if !self.search_mode || id != self.focus_id() {
            return Vec::new();
        }
        let Some(p) = self.panes.get(&id) else { return Vec::new() };
        let sb = p.term.scrollback.len();
        let rows = p.term.rows();
        let total = (sb + rows).max(1) as i64;
        let mut ys = Vec::new();
        for &(line, _) in &self.search_buf {
            if line <= sb {
                let y = top + (((track_h as i64 - 2) * line as i64) / total) as i32 + 1;
                ys.push(y.clamp(top + 1, top + track_h - 2));
            }
        }
        ys.sort_unstable();
        ys.dedup();
        ys
    }

    fn scroll_line_into_view(&mut self, line: usize) {
        let id = self.focus_id();
        let Some(p) = self.panes.get_mut(&id) else { return };
        let sb = p.term.scrollback.len();
        let rows = p.term.rows().max(1);
        let total = sb + rows;
        let line = line.min(total.saturating_sub(1));
        let view_start = sb.saturating_sub(p.scroll_offset.min(sb));
        if line < view_start {
            p.scroll_offset = sb - line;
        } else if line >= view_start + rows {
            let target_start = line + 1 - rows;
            p.scroll_offset = sb.saturating_sub(target_start);
        }
        if p.scroll_offset > sb {
            p.scroll_offset = sb;
        }
    }

    fn copy_mode_refresh_selection(&mut self) {
        let id = self.focus_id();
        let Some(p) = self.panes.get_mut(&id) else { return };
        let sel = if self.copy_block {
            Selection::block(self.copy_anchor, self.copy_pos)
        } else if self.copy_linewise {
            let l0 = self.copy_anchor.0.min(self.copy_pos.0);
            let l1 = self.copy_anchor.0.max(self.copy_pos.0);
            let end_col = p.term.line_cells(l1).map(|c| c.len().saturating_sub(1)).unwrap_or(0);
            Selection::ordered((l0, 0), (l1, end_col))
        } else {
            Selection::ordered(self.copy_anchor, self.copy_pos)
        };
        p.selection = Some(sel);
        p.select_block = self.copy_block;
        p.selecting = false;
    }

    fn enter_copy_mode(&mut self) {
        let id = self.focus_id();
        let Some(p) = self.panes.get_mut(&id) else { return };
        let sb = p.term.scrollback.len();
        let (cx, cy) = p.term.cursor();
        let pos = (sb + cy, cx);
        self.copy_mode = true;
        self.copy_pos = pos;
        self.copy_anchor = pos;
        self.copy_block = false;
        self.copy_linewise = false;
        self.copy_edit = None;
        p.selection = Some(Selection::ordered(pos, pos));
        p.select_block = false;
        p.selecting = false;
        self.relayout();
        self.needs_render = true;
    }

    fn exit_copy_mode(&mut self) {
        if self.copy_mode || self.copy_edit.is_some() {
            self.copy_mode = false;
            self.copy_block = false;
            self.copy_linewise = false;
            self.copy_edit = None;
            self.relayout();
            self.needs_render = true;
        }
    }

    fn copy_mode_to(&mut self, line: usize, col: usize) {
        let id = self.focus_id();
        let Some(p) = self.panes.get(&id) else { return };
        let sb = p.term.scrollback.len();
        let total = sb + p.term.rows();
        if total == 0 { return; }
        let line = line.min(total - 1);
        let col = match p.term.line_cells(line) {
            Some(cells) => col.min(cells.len().saturating_sub(1)),
            None => return,
        };
        self.copy_pos = (line, col);
        self.copy_mode_refresh_selection();
        self.scroll_line_into_view(line);
        self.needs_render = true;
    }

    fn copy_mode_move_word(&mut self, kind: i32) {
        let id = self.focus_id();
        let (line, col) = self.copy_pos;
        let Some(p) = self.panes.get(&id) else { return };
        let next = match kind {
            1 => smart::word_next(&p.term, line, col),
            -1 => smart::word_prev(&p.term, line, col),
            _ => smart::word_end(&p.term, line, col),
        };
        self.copy_mode_to(next.0, next.1);
    }

    fn copy_mode_paragraph(&mut self, forward: bool) {
        let id = self.focus_id();
        let line = self.copy_pos.0;
        let Some(p) = self.panes.get(&id) else { return };
        let total = p.term.scrollback.len() + p.term.rows();
        let target = if let Some(((sl, _), (el, last))) = smart::paragraph_bounds(&p.term, line) {
            if forward {
                if line < el {
                    (el, last)
                } else if el + 1 < total {
                    smart::paragraph_bounds(&p.term, el + 1)
                        .map(|(_, e)| e)
                        .unwrap_or((el, last))
                } else {
                    (total.saturating_sub(1), p.term.cols().saturating_sub(1))
                }
            } else if line > sl {
                (sl, 0)
            } else if sl > 0 {
                smart::paragraph_bounds(&p.term, sl - 1)
                    .map(|(s, _)| s)
                    .unwrap_or((sl - 1, 0))
            } else {
                (0, 0)
            }
        } else {
            (line, 0)
        };
        self.copy_mode_to(target.0, target.1);
    }

    fn copy_mode_yank_selection(&mut self) {
        let id = self.focus_id();
        let sel = self
            .panes
            .get(&id)
            .and_then(|p| p.selection.map(|s| p.selected_text(s)))
            .unwrap_or_default();
        if !sel.is_empty() {
            let bytes = sel.into_bytes();
            self.set_clipboard(bytes.clone());
            self.set_primary(bytes);
            self.set_status("copied selection".into(), 1500);
        } else {
            self.set_status("no selection to copy".into(), 1600);
        }
    }

    fn open_copy_editor(&mut self) {
        let id = self.focus_id();
        let text = self.panes.get(&id).and_then(|p| p.selection.map(|sel| p.selected_text(sel))).unwrap_or_default();
        if text.is_empty() {
            self.set_status("no selection to edit".into(), 1800);
            return;
        }
        let cursor = text.chars().count();
        self.copy_edit = Some(CopyEditState { buffer: text, cursor });
        self.needs_render = true;
    }

    fn handle_copy_edit_key(&mut self, ev: &KeyEvent) {
        if self.copy_edit.is_none() { return; }
        match ev.keysym {
            KEY_Escape => {
                self.copy_edit = None;
            }
            KEY_Return | KEY_KP_Enter if ev.alt => {
                if let Some(e) = self.copy_edit.as_mut() {
                    insert_text_at(&mut e.buffer, &mut e.cursor, "\n");
                }
            }
            KEY_Return | KEY_KP_Enter => {
                let text = self.copy_edit.take().map(|e| e.buffer).unwrap_or_default();
                if !text.is_empty() {
                    let n = text.chars().count();
                    let bytes = text.into_bytes();
                    self.set_clipboard(bytes.clone());
                    self.set_primary(bytes);
                    self.set_status(format!("copied {} char{}", n, if n == 1 { "" } else { "s" }), 1800);
                } else {
                    self.set_status("copy is empty".into(), 1800);
                }
                self.exit_copy_mode();
                return;
            }
            KEY_Left => {
                if let Some(e) = self.copy_edit.as_mut() {
                    e.cursor = e.cursor.saturating_sub(1);
                }
            }
            KEY_Right => {
                if let Some(e) = self.copy_edit.as_mut() {
                    e.cursor = clamp_cursor(&e.buffer, e.cursor + 1);
                }
            }
            KEY_Home => {
                if let Some(e) = self.copy_edit.as_mut() {
                    e.cursor = 0;
                }
            }
            KEY_End => {
                if let Some(e) = self.copy_edit.as_mut() {
                    e.cursor = e.buffer.chars().count();
                }
            }
            KEY_BackSpace => {
                if let Some(e) = self.copy_edit.as_mut() {
                    delete_chars_before(&mut e.buffer, &mut e.cursor, 1);
                }
            }
            KEY_Delete => {
                if let Some(e) = self.copy_edit.as_mut() {
                    delete_chars_after(&mut e.buffer, &mut e.cursor, 1);
                }
            }
            _ => {
                if ev.ctrl && key_is_letter(ev, 'u') {
                    if let Some(e) = self.copy_edit.as_mut() {
                        delete_chars_before(&mut e.buffer, &mut e.cursor, usize::MAX);
                    }
                } else if ev.ctrl && key_is_letter(ev, 'v') {
                    let text = String::from_utf8_lossy(&self.clipboard_data).into_owned();
                    let clean: String = text
                        .chars()
                        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
                        .collect();
                    if !clean.is_empty() {
                        if let Some(e) = self.copy_edit.as_mut() {
                            insert_text_at(&mut e.buffer, &mut e.cursor, &clean);
                        }
                    }
                } else if !ev.ctrl && !ev.alt {
                    let clean: String = ev
                        .utf8
                        .chars()
                        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
                        .collect();
                    if !clean.is_empty() {
                        if let Some(e) = self.copy_edit.as_mut() {
                            insert_text_at(&mut e.buffer, &mut e.cursor, &clean);
                        }
                    }
                }
            }
        }
        self.needs_render = true;
    }

    /// End of the logical (soft-wrap joined) line containing `line`:
    /// returns the (line, col) of the last non-blank cell.
    fn copy_logical_end_pos(&self, line: usize) -> (usize, usize) {
        let Some(p) = self.focus_pane() else { return (line, 0) };
        let cols = p.term.cols().saturating_sub(1);
        match smart::logical_line_bounds(&p.term, line) {
            Some((_, (end_line, last_col))) => (end_line, last_col.min(cols)),
            None => (line, cols),
        }
    }

    fn copy_mode_move(&mut self, dl: i32, dc: i32) {
        let id = self.focus_id();
        let Some(p) = self.panes.get(&id) else { return };
        let total = (p.term.scrollback.len() + p.term.rows()) as isize;
        if total <= 0 { return; }
        let cols = p.term.cols() as isize;
        let (line, col) = self.copy_pos;
        let nl = (line as isize + dl as isize).clamp(0, total - 1) as usize;
        let nc = (col as isize + dc as isize).clamp(0, cols - 1) as usize;
        self.copy_mode_to(nl, nc);
    }

    fn copy_mode_yank(&mut self) {
        let id = self.focus_id();
        let sel = self
            .panes
            .get(&id)
            .and_then(|p| p.selection)
            .unwrap_or_else(|| Selection::ordered(self.copy_anchor, self.copy_pos));
        let text = self.panes.get(&id).map(|p| p.selected_text(sel)).unwrap_or_default();
        if !text.is_empty() {
            let n = text.chars().count();
            let bytes = text.into_bytes();
            self.set_clipboard(bytes.clone());
            self.set_primary(bytes);
            self.set_status(format!("copied {} char{}", n, if n == 1 { "" } else { "s" }), 1800);
        } else {
            self.set_status("selection is empty".into(), 1800);
        }
        if let Some(p) = self.panes.get_mut(&id) {
            p.selection = Some(sel);
        }
        self.exit_copy_mode();
    }

    fn handle_copy_key(&mut self, ev: &KeyEvent) {
        if self.copy_edit.is_some() {
            self.handle_copy_edit_key(ev);
            return;
        }
        if ev.ctrl && key_is_letter(ev, 'v') {
            self.copy_block = !self.copy_block;
            if self.copy_block {
                self.copy_linewise = false;
            }
            self.copy_mode_refresh_selection();
            self.needs_render = true;
            return;
        }
        match ev.keysym {
            KEY_Escape => self.exit_copy_mode(),
            KEY_Left => self.copy_mode_move(0, -1),
            KEY_Right => self.copy_mode_move(0, 1),
            KEY_Up => self.copy_mode_move(-1, 0),
            KEY_Down => self.copy_mode_move(1, 0),
            KEY_Home => self.copy_mode_to(self.copy_pos.0, 0),
            KEY_End => {
                let (el, ec) = self.copy_logical_end_pos(self.copy_pos.0);
                self.copy_mode_to(el, ec);
            }
            KEY_Page_Up => {
                let rows = self.focus_pane().map(|p| p.term.rows() as i32).unwrap_or(1);
                self.copy_mode_move(-rows, 0);
            }
            KEY_Page_Down => {
                let rows = self.focus_pane().map(|p| p.term.rows() as i32).unwrap_or(1);
                self.copy_mode_move(rows, 0);
            }
            KEY_Return | KEY_KP_Enter => self.copy_mode_yank(),
            _ => {
                let Some(ch) = layout_char(ev) else { return };
                let (line, col) = self.copy_pos;
                match ch {
                    'h' => self.copy_mode_move(0, -1),
                    'l' => self.copy_mode_move(0, 1),
                    'k' => self.copy_mode_move(-1, 0),
                    'j' => self.copy_mode_move(1, 0),
                    'w' => self.copy_mode_move_word(1),
                    'b' => self.copy_mode_move_word(-1),
                    'e' => self.copy_mode_move_word(2),
                    '{' => self.copy_mode_paragraph(false),
                    '}' => self.copy_mode_paragraph(true),
                    '0' => self.copy_mode_to(line, 0),
                    '^' => {
                        let id = self.focus_id();
                        let first = self
                            .panes
                            .get(&id)
                            .map(|p| smart::line_first_nonblank(&p.term, line))
                            .unwrap_or(0);
                        self.copy_mode_to(line, first);
                    }
                    '$' => {
                        let (el, ec) = self.copy_logical_end_pos(line);
                        self.copy_mode_to(el, ec);
                    }
                    'g' => self.copy_mode_to(0, col),
                    'G' => {
                        let last = self.focus_pane().map(|p| p.term.scrollback.len() + p.term.rows().saturating_sub(1)).unwrap_or(0);
                        self.copy_mode_to(last, col);
                    }
                    'v' | ' ' => {
                        self.copy_anchor = self.copy_pos;
                        self.copy_mode_to(line, col);
                    }
                    'V' => {
                        self.copy_linewise = !self.copy_linewise;
                        if self.copy_linewise {
                            self.copy_block = false;
                        }
                        self.copy_mode_refresh_selection();
                        self.needs_render = true;
                    }
                    'i' => self.open_copy_editor(),
                    'y' => self.copy_mode_yank(),
                    'q' | 'Q' => self.exit_copy_mode(),
                    _ => {}
                }
            }
        }
    }

    fn open_prefs(&mut self) {
        self.reset_modal();
        self.prefs = Some(PrefsState {
            category: 0,
            selected: 0,
            scroll: 0,
            edit: None,
            edit_error: None,
            focus_ring: true,
            capture: None,
        });
        self.needs_render = true;
    }

    fn open_notifications(&mut self) {
        self.reset_modal();
        self.notifications_state = Some(NotificationsState { selected: 0, scroll: 0 });
        self.needs_render = true;
    }

    fn push_toast(&mut self, title: &str, body: &str) {
        let id = self.next_toast_id;
        self.next_toast_id = self.next_toast_id.wrapping_add(1);
        self.toasts.push(Toast {
            id,
            title: title.to_string(),
            body: body.to_string(),
            until: now_ms(self.start) + 5200,
        });
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
        if self.cfg.screen_reader {
            let text = if body.is_empty() {
                format!("Notification: {}", title)
            } else {
                format!("Notification: {}. {}", title, body)
            };
            crate::a11y::announce(&text);
        }
        self.needs_render = true;
    }

    fn show_error_panel(&mut self, title: &str, message: &str) {
        self.error_panel = Some(ErrorPanel {
            title: title.to_string(),
            message: message.to_string(),
        });
        self.needs_render = true;
    }

    /// Build the semantic accessibility tree of the current UI state.
    fn accessibility_tree(&self) -> crate::a11y::Tree {
        use crate::a11y::{Role, Tree};
        let mut t = Tree::new();
        if let Some(err) = &self.fatal_error {
            t.push(0, Role::Dialog, "Terminal exited", None, err.clone(), true, false);
            t.push(1, Role::Button, "Copy", None, "Copy error message", false, false);
            t.push(1, Role::Button, "Close", None, "Close window", false, false);
            return t;
        }
        if let Some(ep) = &self.error_panel {
            t.push(0, Role::Dialog, ep.title.clone(), None, ep.message.clone(), true, false);
            t.push(1, Role::Button, "Copy", None, "Copy error message", false, false);
            t.push(1, Role::Button, "Dismiss", None, "Dismiss error dialog", false, false);
            return t;
        }
        if let Some(st) = self.prefs.as_ref() {
            let cats = prefs_categories();
            let cat = st.category.min(cats.len().saturating_sub(1));
            t.push(0, Role::Dialog, "Preferences", None, "", false, false);
            t.push(1, Role::List, "Categories", None, "", false, false);
            for (i, c) in cats.iter().enumerate() {
                t.push(2, Role::Tab, *c, None, "", false, i == cat);
            }
            let settings = prefs_settings(cat);
            if let Some(cmd) = st.capture {
                let label = cmd_label(cmd);
                let desc = "Press a key chord, Backspace to disable, Escape to cancel";
                t.push(1, Role::TextField, format!("Rebind {}", label), None, desc, true, false);
                return t;
            }
            if let Some(edit) = st.edit.as_ref() {
                let desc = st
                    .edit_error
                    .clone()
                    .unwrap_or_else(|| "Press Enter to save, Escape to cancel".into());
                t.push(1, Role::TextField, edit.id.name(), Some(&edit.buffer), desc, true, false);
                if is_color_setting(edit.id) {
                    t.push(1, Role::Button, "Color presets", None, "Click a swatch or type a hex color", false, false);
                }
                t.push(1, Role::Button, "OK", None, "Apply value", false, false);
                t.push(1, Role::Button, "Cancel", None, "Discard changes", false, false);
                return t;
            }
            let selected = st.selected.min(settings.len().saturating_sub(1));
            for (i, &id) in settings.iter().enumerate() {
                let role = if is_bool_setting(id) {
                    Role::Toggle
                } else if is_slider_setting(id) {
                    Role::Slider
                } else if id.cycles() {
                    Role::ComboBox
                } else {
                    Role::TextField
                };
                let value = self.setting_value(id);
                let focus = i == selected;
                t.push(2, role, id.name(), Some(&value), "", focus, focus);
            }
            t.push(1, Role::Button, "Reset", None, "Reset selected setting to default", false, false);
            t.push(1, Role::Button, "Close", None, "Close preferences", false, false);
            return t;
        }
        if let Some(st) = self.notifications_state.as_ref() {
            let n = self.notifications.len();
            t.push(0, Role::Dialog, "Notifications", Some(&format!("{} items", n)), "", n == 0, false);
            if n == 0 {
                t.nodes.last_mut().unwrap().description = "No notifications".into();
            }
            let sel = st.selected.min(n.saturating_sub(1));
            for (i, item) in self.notifications.iter().enumerate() {
                let focus = n > 0 && i == sel;
                t.push(1, Role::ListItem, item.title.clone(), None, item.body.clone(), focus, focus);
            }
            t.push(1, Role::Button, "Close", None, "Close notifications", false, false);
            return t;
        }
        if let Some(st) = self.tab_rename.as_ref() {
            t.push(0, Role::Dialog, "Rename tab", None, "", false, false);
            t.push(1, Role::TextField, "Tab name", Some(&st.buffer), "Press Enter to rename, Escape to cancel", true, false);
            t.push(1, Role::Button, "Rename", None, "Apply tab name", false, false);
            t.push(1, Role::Button, "Cancel", None, "Cancel rename", false, false);
            return t;
        }
        if let Some(m) = self.nav_menu.as_ref() {
            let title = m.title.clone().unwrap_or_else(|| "Menu".into());
            let sel = m.selected.min(m.items.len().saturating_sub(1));
            t.push(0, Role::Menu, title, None, "Use arrow keys and Enter", m.items.is_empty(), false);
            for (i, item) in m.items.iter().enumerate() {
                let label = self.nav_label(*item);
                let focus = i == sel;
                t.push(1, Role::MenuItem, label, None, "", focus, focus);
            }
            return t;
        }
        if let Some(pc) = self.pending_confirm.as_ref() {
            let msg = match pc {
                PendingConfirm::CloseWindow => "Close the window and all running panes?",
                PendingConfirm::ClosePane(_) => "Close the focused pane?",
                PendingConfirm::CloseTab(_) => "Close this tab and all its panes?",
                PendingConfirm::CloseOtherPanes(_) => "Close all other panes in this tab?",
                PendingConfirm::CloseOtherTabs(_) => "Close all other tabs and their panes?",
            };
            t.push(0, Role::Dialog, "Confirm", None, msg, true, false);
            t.push(1, Role::Button, "Yes", None, "Confirm action", false, false);
            t.push(1, Role::Button, "No", None, "Cancel action", false, false);
            return t;
        }
        if self.cheatsheet {
            let rows = self.cheatsheet_rows();
            t.push(0, Role::Dialog, "Key bindings", None, format!("{} shortcuts. Escape or q closes.", rows.len()), true, false);
            for (name, text) in rows {
                t.push(1, Role::ListItem, name, None, text, false, false);
            }
            return t;
        }
        if let Some(st) = self.palette.as_ref() {
            let list = self.palette_entries();
            let mode = match st.mode {
                PaletteMode::Commands => "commands",
                PaletteMode::Fonts => "fonts",
                PaletteMode::Presets(_) => "presets",
                PaletteMode::MoveToTab => "move to tab",
                PaletteMode::Sessions => "sessions",
            };
            t.push(0, Role::Dialog, "Command palette", Some(&format!("{} results", list.len())), format!("mode: {}", mode), false, false);
            if let Some(edit) = st.edit.as_ref() {
                let desc = st
                    .edit_error
                    .clone()
                    .unwrap_or_else(|| "Press Enter to save, Escape to cancel".into());
                t.push(1, Role::TextField, edit.id.name(), Some(&edit.buffer), desc, true, false);
                t.push(1, Role::Button, "OK", None, "Apply value", false, false);
                t.push(1, Role::Button, "Cancel", None, "Discard changes", false, false);
                return t;
            }
            let empty = list.is_empty();
            t.push(1, Role::TextField, "Palette query", Some(&st.query), "", empty, false);
            let sel = st.selected.min(list.len().saturating_sub(1));
            for (i, entry) in list.iter().enumerate().take(80) {
                let label = if entry.key_hint.is_empty() {
                    entry.label.clone()
                } else {
                    format!("{} [{}]", entry.label, entry.key_hint)
                };
                let focus = i == sel;
                t.push(1, Role::ListItem, label, None, "", focus, focus);
            }
            return t;
        }
        if let Some(ce) = self.copy_edit.as_ref() {
            t.push(0, Role::Dialog, "Edit selection", None, "", false, false);
            t.push(
                1,
                Role::TextField,
                "Selection text",
                Some(&ce.buffer),
                "Enter copies, Alt+Enter inserts newline, Escape cancels",
                true,
                false,
            );
            t.push(1, Role::Button, "Copy", None, "Copy edited selection", false, false);
            t.push(1, Role::Button, "Cancel", None, "Return to copy mode", false, false);
            return t;
        }
        if self.search_mode {
            let count = self.search_results.len().max(self.search_matches);
            t.push(0, Role::Dialog, "Search", Some(&format!("{} matches", count)), "", false, false);
            let mut desc = format!("{} matches", count);
            if !self.search_results.is_empty() {
                let sel = self.search_index.min(self.search_results.len() - 1);
                desc = format!("{}, result {} of {}", desc, sel + 1, self.search_results.len());
                let preview = self.search_result_preview(sel);
                if !preview.is_empty() {
                    desc.push_str(". ");
                    desc.push_str(&preview);
                }
            }
            t.push(1, Role::TextField, "Search query", Some(&self.search_query), desc, true, false);
            t.push(1, Role::Toggle, "Case sensitive", Some(if self.search_case { "on" } else { "off" }), "", false, self.search_case);
            t.push(1, Role::Toggle, "Regular expression", Some(if self.search_regex { "on" } else { "off" }), "", false, self.search_regex);
            t.push(1, Role::Toggle, "Whole word", Some(if self.search_word { "on" } else { "off" }), "", false, self.search_word);
            t.push(1, Role::Button, "Previous match", None, "", false, false);
            t.push(1, Role::Button, "Next match", None, "", false, false);
            t.push(1, Role::Button, "Close search", None, "", false, false);
            let sel = self.search_index.min(self.search_results.len().saturating_sub(1));
            for idx in 0..self.search_results.len().min(80) {
                let preview = self.search_result_preview(idx);
                let focus = idx == sel && !self.search_results.is_empty();
                t.push(1, Role::ListItem, preview, None, "", focus, focus);
            }
            return t;
        }
        if self.copy_mode {
            let desc = format!(
                "line {}, column {}, block {}, linewise {}. h j k l move, v select, y copy, i edit, Escape quits.",
                self.copy_pos.0, self.copy_pos.1, self.copy_block, self.copy_linewise
            );
            t.push(0, Role::Dialog, "Copy mode", None, desc, true, false);
            t.push(1, Role::Button, "Copy", None, "Copy selection and exit", false, false);
            t.push(1, Role::Toggle, "Block selection", Some(if self.copy_block { "on" } else { "off" }), "", false, self.copy_block);
            t.push(1, Role::Toggle, "Linewise selection", Some(if self.copy_linewise { "on" } else { "off" }), "", false, self.copy_linewise);
            t.push(1, Role::Button, "Edit selection", None, "Edit text before copying", false, false);
            t.push(1, Role::Button, "Quit copy mode", None, "Escape", false, false);
            return t;
        }
        if let Some(m) = self.action_menu.as_ref() {
            let sel = 0;
            t.push(0, Role::Menu, "Actions", None, "", m.items.is_empty(), false);
            for (i, item) in m.items.iter().enumerate() {
                let focus = i == sel;
                t.push(1, Role::MenuItem, m.label(*item), None, "", focus, focus);
            }
            return t;
        }
        if let Some(m) = self.tab_menu.as_ref() {
            let sel = 0;
            t.push(0, Role::Menu, "Tab actions", None, "", m.items.is_empty(), false);
            for (i, item) in m.items.iter().enumerate() {
                let focus = i == sel;
                t.push(1, Role::MenuItem, m.label(*item), None, "", focus, focus);
            }
            return t;
        }
        let active_title = self.tab_title(self.active_tab);
        let title = if active_title.is_empty() { "vesper".to_string() } else { active_title };
        t.push(0, Role::Window, "vesper", None, "", false, false);
        t.push(1, Role::TabList, "Tabs", Some(&format!("{} tabs", self.tabs.len())), "", false, false);
        for i in 0..self.tabs.len() {
            let label = format!("{}: {}", i + 1, self.tab_title(i));
            let selected = i == self.active_tab;
            t.push(2, Role::Tab, label, None, "", false, selected);
        }
        let pane_id = self.focus_id();
        let pane_idx = self.active_tab;
        let tab_count = self.tabs.len();
        let pane_count = self.tabs.get(self.active_tab).map(|tab| {
            let mut leaves = Vec::new();
            crate::tree::leaves_of(&tab.root, &mut leaves);
            leaves.len()
        }).unwrap_or(0);
        let zoomed = self.tabs.get(self.active_tab).map(|t| t.zoomed).unwrap_or(false);
        let cwd = self
            .tabs
            .get(self.active_tab)
            .and_then(|t| t.cwd.clone())
            .or_else(|| self.cfg.cwd.clone())
            .unwrap_or_default();
        let desc = format!(
            "tab {} of {}, pane {} of {}{}",
            pane_idx + 1,
            tab_count.max(1),
            pane_count.max(1),
            if zoomed { ", zoomed" } else { "" },
            if cwd.is_empty() { String::new() } else { format!(", cwd {}", cwd) }
        );
        t.push(1, Role::Terminal, title, None, desc, true, false);
        if let Some((msg, _)) = &self.status_msg {
            t.push(1, Role::Status, msg.clone(), None, "", false, false);
        }
        if let Some(toast) = self.toasts.last() {
            t.push(1, Role::Status, format!("Notification: {}", toast.title), None, toast.body.clone(), false, false);
        }
        let _ = pane_id;
        t
    }

    fn sync_accessibility(&mut self) {
        if !self.cfg.screen_reader {
            return;
        }
        let spoken = self.accessibility_tree().spoken_focus();
        if spoken.is_empty() || spoken == self.a11y_last_focus {
            return;
        }
        self.a11y_last_focus = spoken.clone();
        crate::a11y::announce(&spoken);
    }

    fn open_nav_menu(&mut self, x: f64, y: f64, title: Option<String>, items: Vec<NavItem>) {
        self.action_menu = None;
        self.tab_menu = None;
        self.nav_menu = Some(NavMenu { x, y, items, title, selected: 0 });
        self.needs_render = true;
    }

    fn open_main_menu(&mut self, x: f64, y: f64) {
        let items = vec![
            NavItem::Cmd(Cmd::Preferences),
            NavItem::Cmd(Cmd::Palette),
            NavItem::Cmd(Cmd::Search),
            NavItem::Cmd(Cmd::NewTab),
            NavItem::Cmd(Cmd::PickTab),
            NavItem::Cmd(Cmd::CloseTab),
            NavItem::Cmd(Cmd::SplitLr),
            NavItem::Cmd(Cmd::SplitTb),
            NavItem::Cmd(Cmd::PaneZoom),
            NavItem::Cmd(Cmd::ClosePane),
            NavItem::Cmd(Cmd::CopyMode),
            NavItem::Cmd(Cmd::Cheatsheet),
            NavItem::Cmd(Cmd::Notifications),
            NavItem::Cmd(Cmd::CycleScheme),
            NavItem::Cmd(Cmd::ToggleTabBar),
            NavItem::Cmd(Cmd::ToggleDnd),
            NavItem::Cmd(Cmd::Fullscreen),
            NavItem::Cmd(Cmd::Quit),
        ];
        self.open_nav_menu(x, y, Some("Vesper".into()), items);
    }

    fn open_tab_overflow_menu(&mut self, x: f64, y: f64) {
        let mut items: Vec<NavItem> = (0..self.tabs.len()).map(NavItem::Tab).collect();
        if !self.tabs.is_empty() {
            items.push(NavItem::RenameTab(self.active_tab));
        }
        self.open_nav_menu(x, y, Some("Tabs".into()), items);
    }

    fn open_tab_picker(&mut self) {
        if self.tabs.len() <= 1 {
            self.set_status("only one tab".into(), 1600);
            return;
        }
        let (bw, bh) = self.buf_size();
        let x = (bw as f64 * 0.28).max(0.0);
        let y = (bh as f64 * 0.18).max(self.tab_bar_h as f64 + 8.0);
        let items: Vec<NavItem> = (0..self.tabs.len()).map(NavItem::Tab).collect();
        self.open_nav_menu(x, y, Some("Switch tab".into()), items);
    }

    fn open_tab_rename(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        self.reset_modal();
        let current = self.tabs[idx]
            .custom_title
            .clone()
            .unwrap_or_else(|| self.tab_title(idx));
        let cursor = current.chars().count();
        self.tab_rename = Some(TabRenameState { tab: idx, buffer: current, cursor });
        self.needs_render = true;
    }

    fn nav_label(&self, item: NavItem) -> String {
        match item {
            NavItem::Cmd(c) => {
                let info = CMD_TABLE.iter().find(|i| i.cmd == c);
                let label = info.map(|i| i.label).unwrap_or("Command");
                let key = self.binding_text(c);
                if key.is_empty() { label.to_string() } else { format!("{}   [{}]", label, key) }
            }
            NavItem::Tab(i) => {
                let title = self.tab_title(i);
                let mark = if i == self.active_tab { "●" } else { " " };
                format!("{} {}: {}", mark, i + 1, title)
            }
            NavItem::RenameTab(_) => "Rename tab...".into(),
        }
    }

    #[allow(clippy::type_complexity)]
    fn nav_menu_layout(&self, bw: i32, bh: i32) -> Option<(Rect, Rect, Vec<(Rect, NavItem, String)>)> {
        let m = self.nav_menu.as_ref()?;
        let mut labels: Vec<String> = Vec::new();
        let header = m.title.clone().unwrap_or_default();
        let header_h = if header.is_empty() { 0 } else { self.renderer.cell_h() as i32 + self.px(8) };
        // Build layout manually so the title row does not become selectable.
        let cw = self.renderer.cell_w().max(1) as i32;
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad_x = self.px(8).max(4);
        let pad_y = self.px(4).max(2);
        for it in &m.items {
            labels.push(self.nav_label(*it));
        }
        let max_chars = labels.iter().map(|s| display_width(s) as i32).max().unwrap_or(8)
            .max(display_width(&header) as i32);
        let min_w = self.px(200);
        let w = (max_chars * cw + pad_x * 2).max(min_w);
        let row_h = ch + pad_y * 2;
        let h = header_h + row_h * labels.len() as i32 + pad_y;
        let mut mx = m.x.round() as i32;
        let mut my = m.y.round() as i32;
        if mx + w > bw { mx = (bw - w).max(0); }
        if mx < 0 { mx = 0; }
        if my + h > bh { my = (bh - h).max(0); }
        if my < 0 { my = 0; }
        let menu = Rect::new(mx, my, w, h);
        let hdr = Rect::new(mx + pad_x, my + pad_y / 2, (w - 2 * pad_x).max(1), header_h.max(1));
        let rows = m
            .items
            .iter()
            .copied()
            .zip(labels)
            .enumerate()
            .map(|(i, (it, label))| {
                let r = Rect::new(
                    menu.x + pad_x,
                    menu.y + header_h + pad_y + i as i32 * row_h,
                    (menu.w - 2 * pad_x).max(1),
                    row_h,
                );
                (r, it, label)
            })
            .collect();
        Some((menu, hdr, rows))
    }

    fn nav_menu_hit(&self, px: f64, py: f64) -> Option<NavItem> {
        let (bw, bh) = self.buf_size();
        let (_menu, _hdr, rows) = self.nav_menu_layout(bw, bh)?;
        for (r, it, _label) in rows {
            if r.contains(px, py) {
                return Some(it);
            }
        }
        None
    }

    fn run_nav_item(&mut self, item: NavItem) {
        self.nav_menu = None;
        match item {
            NavItem::Cmd(c) => self.run_command(c),
            NavItem::Tab(i) => {
                self.select_tab(i);
                self.cursor_on = true;
                self.blink_at = now_ms(self.start) + 530;
            }
            NavItem::RenameTab(i) => self.open_tab_rename(i),
        }
        self.needs_render = true;
    }

    fn handle_nav_menu_key(&mut self, ev: &KeyEvent) {
        if ev.keysym == KEY_Escape {
            self.nav_menu = None;
            self.needs_render = true;
            return;
        }
        let n = self.nav_menu.as_ref().map(|m| m.items.len()).unwrap_or(0);
        if ev.keysym == KEY_Home {
            if let Some(m) = self.nav_menu.as_mut() {
                m.selected = 0;
            }
            self.needs_render = true;
            return;
        }
        if ev.keysym == KEY_End {
            if let Some(m) = self.nav_menu.as_mut() {
                m.selected = n.saturating_sub(1);
            }
            self.needs_render = true;
            return;
        }
        if matches!(ev.keysym, KEY_Up | KEY_k) {
            if let Some(m) = self.nav_menu.as_mut() {
                if n > 0 {
                    m.selected = if m.selected == 0 { n - 1 } else { m.selected - 1 };
                }
            }
            self.needs_render = true;
            return;
        }
        if matches!(ev.keysym, KEY_Down | KEY_j) {
            if let Some(m) = self.nav_menu.as_mut() {
                if n > 0 {
                    m.selected = (m.selected + 1) % n;
                }
            }
            self.needs_render = true;
            return;
        }
        if matches!(ev.keysym, KEY_Return | KEY_KP_Enter | KEY_space) {
            let item = self.nav_menu.as_ref().and_then(|m| m.items.get(m.selected).copied());
            if let Some(item) = item {
                self.run_nav_item(item);
            }
            return;
        }
        let choose = menu_choice(ev);
        if let Some(i) = choose {
            let item = self.nav_menu.as_ref().and_then(|m| m.items.get(i).copied());
            if let Some(item) = item {
                self.run_nav_item(item);
            }
        } else {
            self.nav_menu = None;
            self.needs_render = true;
        }
    }

    fn draw_nav_menu(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let Some((menu, hdr, rows)) = self.nav_menu_layout(bw as i32, bh as i32) else { return };
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        self.draw_popup_frame(pixels, bw, bh, full, menu);
        let dim = self.renderer.theme.text_dim;
        let bg = self.renderer.theme.ui_active_bg;
        let title = self.nav_menu.as_ref().and_then(|m| m.title.clone()).unwrap_or_default();
        if !title.is_empty() {
            self.renderer.draw_ui_text(pixels, bw, bh, hdr, hdr.x, hdr.y + (hdr.h - self.renderer.cell_h() as i32) / 2 + self.renderer.fonts.baseline, &title, 0, dim);
            render::fill_rect_opaque(pixels, bw, bh, full, Rect::new(menu.x, hdr.y + hdr.h, menu.w, self.px(1).max(1)), self.renderer.theme.hairline);
        }
        let sel_bg = palette_selected_bg(&self.renderer.theme);
        let selected = self.nav_menu.as_ref().map(|m| m.selected).unwrap_or(0);
        let accent = self.renderer.theme.accent;
        for (i, (r, it, label)) in rows.into_iter().enumerate() {
            let hover = r.contains(self.pointer_pos.0, self.pointer_pos.1);
            if i == selected {
                render::fill_rect_opaque(pixels, bw, bh, full, r, sel_bg);
                render::draw_border(pixels, bw, bh, full, r, accent, self.px(1).max(1));
            } else if hover {
                render::fill_rect_opaque(pixels, bw, bh, full, r, sel_bg);
            }
            let _ = (it, bg);
            self.draw_popup_text(pixels, bw, bh, r, &label);
        }
        render::draw_border(pixels, bw, bh, full, menu, accent, self.px(1).max(1));
    }

    fn open_palette(&mut self) {
        self.palette = Some(PaletteState {
            query: String::new(),
            cursor: 0,
            selected: 0,
            edit: None,
            edit_error: None,
            mode: PaletteMode::Commands,
            sessions: Vec::new(),
        });
        self.needs_render = true;
    }

    fn palette_entries(&self) -> Vec<PaletteEntry> {
        let q = self.palette.as_ref().map(|p| p.query.to_lowercase()).unwrap_or_default();
        let mode = self.palette.as_ref().map(|p| p.mode).unwrap_or(PaletteMode::Commands);
        if mode == PaletteMode::MoveToTab {
            let cur = self.active_tab;
            let mut out = Vec::new();
            for i in 0..self.tabs.len() {
                if i == cur {
                    continue;
                }
                let title = self.tab_title(i);
                let label = format!("{}: {}", i + 1, title);
                if q.is_empty()
                    || label.to_lowercase().contains(&q)
                    || (i + 1).to_string().contains(&q)
                {
                    out.push(PaletteEntry {
                        label,
                        key_hint: "move".into(),
                        action: PaletteAction::Tab(i),
                    });
                }
            }
            return out;
        }
        if mode == PaletteMode::Sessions {
            let sessions = self.palette.as_ref().map(|p| p.sessions.clone()).unwrap_or_default();
            return sessions
                .into_iter()
                .enumerate()
                .filter(|(_, (name, hint))| {
                    q.is_empty()
                        || name.to_lowercase().contains(&q)
                        || hint.to_lowercase().contains(&q)
                })
                .map(|(i, (name, hint))| PaletteEntry {
                    label: name,
                    key_hint: hint,
                    action: PaletteAction::Session(i),
                })
                .collect();
        }
        if mode == PaletteMode::Fonts {
            let current = self.renderer.fonts.primary_path();
            return crate::font::mono_fonts()
                .iter()
                .enumerate()
                .filter(|(_, f)| {
                    q.is_empty()
                        || f.name.to_lowercase().contains(&q)
                        || f.path.to_lowercase().contains(&q)
                })
                .map(|(i, f)| PaletteEntry {
                    label: f.name.clone(),
                    key_hint: if current == Some(f.path.as_str()) { "current".into() } else { String::new() },
                    action: PaletteAction::Font(i),
                })
                .collect();
        }
        if let PaletteMode::Presets(id) = mode {
            let current = self.numeric_setting_value(id);
            return preset_values(id)
                .unwrap_or(&[])
                .iter()
                .filter(|v| q.is_empty() || v.to_string().contains(&q))
                .map(|v| PaletteEntry {
                    label: format!("{}: {}", id.name(), v),
                    key_hint: if Some(*v) == current { "current".into() } else { String::new() },
                    action: PaletteAction::Preset(id, *v),
                })
                .collect();
        }
        let mut cmds = filter_commands(&q);
        if q.is_empty() && !self.recent_commands.is_empty() {
            let mut ordered = Vec::with_capacity(cmds.len());
            for &rc in &self.recent_commands {
                if let Some(pos) = cmds.iter().position(|c| c.cmd == rc) {
                    ordered.push(cmds.remove(pos));
                }
            }
            ordered.append(&mut cmds);
            cmds = ordered;
        }
        let mut out: Vec<PaletteEntry> = cmds
            .into_iter()
            .map(|c| PaletteEntry {
                label: c.label.to_string(),
                key_hint: self.binding_text(c.cmd),
                action: PaletteAction::Cmd(c.cmd),
            })
            .collect();
        for id in setting_list() {
            let meta = id.meta();
            let name = meta.name;
            let env_key = format!("VESPER_{}", name.to_uppercase());
            let env_override = self.cfg.env_overrides.iter().any(|k| k.eq_ignore_ascii_case(&env_key));
            let env_tail = if env_override { " [env]" } else { "" };
            let label = format!("{}: {} = {}{}", meta.prefix, name, self.setting_value(id), env_tail);
            if q.is_empty()
                || label.to_lowercase().contains(&q)
                || name.to_lowercase().contains(&q)
                || meta.alias.contains(&q)
            {
                let hint = if env_override { format!("{} env", meta.hint) } else { meta.hint.to_string() };
                out.push(PaletteEntry {
                    label,
                    key_hint: hint,
                    action: PaletteAction::Setting(id),
                });
            }
        }
        out
    }

    fn color_text(v: Option<u32>) -> String {
        v.map(|c| format!("#{:06x}", c)).unwrap_or_else(|| "(theme)".into())
    }

    fn setting_value(&self, id: SettingId) -> String {
        match id {
            SettingId::Theme => match self.cfg.theme {
                ThemePref::Auto => "auto",
                ThemePref::Dark => "dark",
                ThemePref::Light => "light",
            }
            .into(),
            SettingId::Scheme => self.cfg.scheme.name().into(),
            SettingId::SearchScope => if self.cfg.search_all { "all" } else { "pane" }.into(),
            SettingId::CursorBlink => self.cfg.cursor_blink.to_string(),
            SettingId::Bell => self.cfg.bell.to_string(),
            SettingId::Scrollbar => self.cfg.scrollbar.to_string(),
            SettingId::ConfirmClose => self.cfg.confirm_close.to_string(),
            SettingId::CopyOnSelect => self.cfg.copy_on_select.to_string(),
            SettingId::Ligatures => self.cfg.ligatures.to_string(),
            SettingId::Osc52Write => self.cfg.osc52_write.to_string(),
            SettingId::ScreenReader => self.cfg.screen_reader.to_string(),
            SettingId::Fullscreen => self.is_fullscreen.to_string(),
            SettingId::TabBar => match self.cfg.tab_bar {
                crate::config::TabBarPref::Auto => "auto",
                crate::config::TabBarPref::Always => "always",
                crate::config::TabBarPref::Never => "never",
            }
            .into(),
            SettingId::InactiveDim => self.cfg.inactive_dim.to_string(),
            SettingId::FocusFollowMouse => self.cfg.focus_follow_mouse.to_string(),
            SettingId::LineHeight => format!("{:.2}", self.cfg.line_height),
            SettingId::Alpha => format!("{:.2}", self.cfg.alpha as f32 / 255.0),
            SettingId::Padding => self.cfg.padding.to_string(),
            SettingId::PaneGap => self.cfg.pane_gap.to_string(),
            SettingId::Margin => self.cfg.margin.to_string(),
            SettingId::Font => self.renderer.fonts.primary_path()
                .map(crate::font::font_label)
                .unwrap_or_else(|| "(none)".into()),
            SettingId::FontBold => self.cfg.font_bold.as_deref().map(crate::font::font_label).unwrap_or_else(|| "(auto)".into()),
            SettingId::FontItalic => self.cfg.font_italic.as_deref().map(crate::font::font_label).unwrap_or_else(|| "(auto)".into()),
            SettingId::FontBoldItalic => self.cfg.font_bold_italic.as_deref().map(crate::font::font_label).unwrap_or_else(|| "(auto)".into()),
            SettingId::FontSize => format!("{:.1}", self.renderer.fonts.px),
            SettingId::Scale => match self.force_scale {
                Some(v) => format!("{:.2}", v),
                None => "auto".into(),
            },
            SettingId::Geometry => format!("{}x{}", self.cfg.init_w, self.cfg.init_h),
            SettingId::AppId => self.cfg.app_id.clone().unwrap_or_else(|| "(default)".into()),
            SettingId::KeyRepeatRate => self.kb.rate.to_string(),
            SettingId::KeyRepeatDelay => self.kb.delay.to_string(),
            SettingId::ScrollbackKb => (self.cfg.scrollback_cap / 1024).to_string(),
            SettingId::Shell => self.cfg.shell.clone().unwrap_or_else(|| "(none)".into()),
            SettingId::Title => self.cfg.title.clone().unwrap_or_else(|| "(auto)".into()),
            SettingId::ColorFg => Self::color_text(self.cfg.color_fg),
            SettingId::ColorBg => Self::color_text(self.cfg.color_bg),
            SettingId::ColorCursor => Self::color_text(self.cfg.color_cursor),
            SettingId::ColorSelection => Self::color_text(self.cfg.color_selection),
            SettingId::ColorAnsi(i) => Self::color_text(self.cfg.color_ansi[i as usize]),
            SettingId::KeyBinding(id) => match CMD_TABLE.iter().find(|c| c.id == id) {
                Some(c) => {
                    let b = self.binding_text(c.cmd);
                    if b.is_empty() { "none".into() } else { b }
                }
                None => "none".into(),
            },
        }
    }

    fn setting_edit_value(&self, id: SettingId) -> String {
        match id {
            SettingId::FontBold => self.cfg.font_bold.clone().unwrap_or_default(),
            SettingId::FontItalic => self.cfg.font_italic.clone().unwrap_or_default(),
            SettingId::FontBoldItalic => self.cfg.font_bold_italic.clone().unwrap_or_default(),
            SettingId::AppId => self.cfg.app_id.clone().unwrap_or_default(),
            SettingId::Geometry => format!("{}x{}", self.cfg.init_w, self.cfg.init_h),
            SettingId::Scale => match self.force_scale {
                Some(v) => format!("{:.2}", v),
                None => "auto".into(),
            },
            SettingId::Shell => self.cfg.shell.clone().unwrap_or_default(),
            SettingId::Title => self.cfg.title.clone().unwrap_or_default(),
            SettingId::ColorFg => self.cfg.color_fg.map(|c| format!("#{:06x}", c)).unwrap_or_default(),
            SettingId::ColorBg => self.cfg.color_bg.map(|c| format!("#{:06x}", c)).unwrap_or_default(),
            SettingId::ColorCursor => self.cfg.color_cursor.map(|c| format!("#{:06x}", c)).unwrap_or_default(),
            SettingId::ColorSelection => self.cfg.color_selection.map(|c| format!("#{:06x}", c)).unwrap_or_default(),
            SettingId::ColorAnsi(i) => self.cfg.color_ansi[i as usize].map(|c| format!("#{:06x}", c)).unwrap_or_default(),
            SettingId::KeyBinding(id) => match CMD_TABLE.iter().find(|c| c.id == id) {
                Some(c) => self.binding_text(c.cmd),
                None => String::new(),
            },
            _ => self.setting_value(id),
        }
    }

    fn cycle_setting(&mut self, id: SettingId) -> Result<(), String> {
        match id {
            SettingId::Theme => {
                let next = match self.cfg.theme {
                    ThemePref::Auto => ThemePref::Dark,
                    ThemePref::Dark => ThemePref::Light,
                    ThemePref::Light => ThemePref::Auto,
                };
                self.cfg.theme = next;
                match next {
                    ThemePref::Auto => self.enable_auto_theme(),
                    ThemePref::Dark => {
                        self.follow_system = false;
                        self.renderer.set_dark(true);
                    }
                    ThemePref::Light => {
                        self.follow_system = false;
                        self.renderer.set_dark(false);
                    }
                }
            }
            SettingId::Scheme => {
                let next = next_scheme(self.cfg.scheme);
                self.cfg.scheme = next;
                self.renderer.set_scheme(next);
            }
            SettingId::SearchScope => self.cfg.search_all = !self.cfg.search_all,
            SettingId::CursorBlink => self.cfg.cursor_blink = !self.cfg.cursor_blink,
            SettingId::Bell => self.cfg.bell = !self.cfg.bell,
            SettingId::Scrollbar => {
                self.cfg.scrollbar = !self.cfg.scrollbar;
                self.relayout();
            }
            SettingId::ConfirmClose => self.cfg.confirm_close = !self.cfg.confirm_close,
            SettingId::CopyOnSelect => self.cfg.copy_on_select = !self.cfg.copy_on_select,
            SettingId::Ligatures => {
                self.cfg.ligatures = !self.cfg.ligatures;
                self.renderer.ligatures = self.cfg.ligatures;
                self.renderer.trim_caches();
            }
            SettingId::Osc52Write => self.cfg.osc52_write = !self.cfg.osc52_write,
            SettingId::ScreenReader => {
                self.cfg.screen_reader = !self.cfg.screen_reader;
                if !self.cfg.screen_reader {
                    self.a11y_last_focus.clear();
                }
            }
            SettingId::Fullscreen => {
                self.run_command(Cmd::Fullscreen);
                self.cfg.fullscreen = self.is_fullscreen;
            }
            SettingId::TabBar => {
                use crate::config::TabBarPref;
                self.cfg.tab_bar = match self.cfg.tab_bar {
                    TabBarPref::Auto => TabBarPref::Always,
                    TabBarPref::Always => TabBarPref::Never,
                    TabBarPref::Never => TabBarPref::Auto,
                };
                self.update_chrome();
                self.relayout();
            }
            SettingId::InactiveDim => {
                self.cfg.inactive_dim = !self.cfg.inactive_dim;
                self.needs_render = true;
            }
            SettingId::FocusFollowMouse => {
                self.cfg.focus_follow_mouse = !self.cfg.focus_follow_mouse;
            }
            _ => return Err(format!("{} is edited as text", id.name())),
        }
        let key = id.name();
        let value = self.setting_value(id);
        self.persist_setting(&key, &value);
        Ok(())
    }

    fn apply_setting(&mut self, id: SettingId, raw: &str) -> Result<(), String> {
        let v = raw.trim();
        match id {
            SettingId::Alpha => {
                let f = v.parse::<f32>().map_err(|_| format!("invalid alpha `{}`", v))?;
                if !f.is_finite() {
                    return Err(format!("invalid alpha `{}`", v));
                }
                let a = (f.clamp(0.1, 1.0) * 255.0).round() as u8;
                self.cfg.alpha = a;
                self.renderer.theme.alpha = a;
                self.renderer.refresh_theme();
                self.rebuild_buffer();
            }
            SettingId::LineHeight => {
                let f = v.parse::<f32>().map_err(|_| format!("invalid line_height `{}`", v))?;
                if !f.is_finite() {
                    return Err(format!("invalid line_height `{}`", v));
                }
                let lh = f.clamp(0.8, 2.0);
                self.cfg.line_height = lh;
                self.renderer.fonts.line_height = lh;
                let px = self.renderer.fonts.px;
                let dpi = self.force_scale.unwrap_or(self.scale);
                self.renderer.set_px(px, dpi);
                self.update_chrome();
                self.rebuild_buffer();
                self.relayout();
            }
            SettingId::Padding => {
                let n = v.parse::<i32>().map_err(|_| format!("invalid padding `{}`", v))?;
                self.cfg.padding = n.clamp(0, 64);
                self.relayout();
            }
            SettingId::PaneGap => {
                let n = v.parse::<i32>().map_err(|_| format!("invalid pane_gap `{}`", v))?;
                self.cfg.pane_gap = n.clamp(0, 64);
                self.relayout();
            }
            SettingId::Margin => {
                let n = v.parse::<i32>().map_err(|_| format!("invalid margin `{}`", v))?;
                self.cfg.margin = n.clamp(0, 64);
                self.relayout();
            }
            SettingId::FontSize => {
                let f = v.parse::<f32>().map_err(|_| format!("invalid font_size `{}`", v))?;
                if !f.is_finite() {
                    return Err(format!("invalid font_size `{}`", v));
                }
                let px = f.clamp(crate::font::MIN_FONT_PX, crate::font::MAX_FONT_PX);
                self.cfg.font_px = px;
                self.renderer.set_px(px, self.scale);
                self.relayout();
            }
            SettingId::FontBold | SettingId::FontItalic | SettingId::FontBoldItalic => {
                let path = if v.is_empty() || v == "(auto)" { None } else { Some(expand_tilde(v)) };
                if let Some(p) = &path {
                    if !std::path::Path::new(p).exists() {
                        return Err(format!("font file not found `{}`", v));
                    }
                }
                match id {
                    SettingId::FontBold => self.cfg.font_bold = path,
                    SettingId::FontItalic => self.cfg.font_italic = path,
                    SettingId::FontBoldItalic => self.cfg.font_bold_italic = path,
                    _ => {}
                }
                let dark = self.renderer.theme.dark;
                match Renderer::new_with_config(&self.cfg, dark) {
                    Some(mut r) => {
                        let px = self.renderer.fonts.px;
                        let dpi = self.force_scale.unwrap_or(self.scale);
                        r.set_px(px, dpi);
                        self.renderer = r;
                        self.update_chrome();
                        self.rebuild_buffer();
                        self.relayout();
                    }
                    None => return Err("cannot load font variant".into()),
                }
            }
            SettingId::Scale => {
                if v.eq_ignore_ascii_case("auto") || v.is_empty() {
                    self.cfg.force_scale = None;
                    self.force_scale = None;
                    self.update_scale_from_outputs();
                } else {
                    let f = v.parse::<f32>().map_err(|_| format!("invalid scale `{}`", v))?;
                    if !f.is_finite() || !(0.5..=4.0).contains(&f) {
                        return Err("scale must be auto or 0.5..4.0".into());
                    }
                    self.cfg.force_scale = Some(f);
                    self.force_scale = Some(f);
                    self.set_scale(f);
                    self.rebuild_buffer();
                    self.relayout();
                }
            }
            SettingId::Geometry => {
                let (w, h) = v.split_once(['x', 'X']).ok_or_else(|| "geometry must be WxH".to_string())?;
                let w: i32 = w.trim().parse().map_err(|_| "invalid width".to_string())?;
                let h: i32 = h.trim().parse().map_err(|_| "invalid height".to_string())?;
                if !(200..=32768).contains(&w) || !(100..=32768).contains(&h) {
                    return Err("geometry width 200..32768, height 100..32768".into());
                }
                self.cfg.init_w = w;
                self.cfg.init_h = h;
                self.set_status("geometry saved (applies next start)".into(), 2500);
            }
            SettingId::AppId => {
                self.cfg.app_id = if v.is_empty() { None } else { Some(v.to_string()) };
                self.set_status("app_id saved (applies next start)".into(), 2500);
            }
            SettingId::KeyRepeatRate => {
                let n = v.parse::<i32>().map_err(|_| format!("invalid key_repeat_rate `{}`", v))?;
                if n < 0 {
                    return Err("key_repeat_rate must be >= 0".into());
                }
                self.cfg.key_repeat_rate = Some(n);
                self.kb.rate = n;
            }
            SettingId::KeyRepeatDelay => {
                let n = v.parse::<i32>().map_err(|_| format!("invalid key_repeat_delay `{}`", v))?;
                if n < 0 {
                    return Err("key_repeat_delay must be >= 0".into());
                }
                self.cfg.key_repeat_delay = Some(n);
                self.kb.delay = n;
            }
            SettingId::ScrollbackKb => {
                let kb = v.parse::<usize>().map_err(|_| format!("invalid scrollback_kb `{}`", v))?;
                if kb > 65536 {
                    return Err("scrollback_kb max is 65536".into());
                }
                let cap = kb.saturating_mul(1024);
                self.cfg.scrollback_cap = cap;
                for p in self.panes.values_mut() {
                    p.term.scrollback_cap = cap;
                }
            }
            SettingId::Shell => {
                self.cfg.shell = if v.is_empty() { None } else { Some(expand_tilde(v)) };
            }
            SettingId::Title => {
                self.cfg.title = if v.is_empty() { None } else { Some(v.to_string()) };
                self.last_title.clear();
            }
            SettingId::ColorFg => {
                let c = Self::parse_optional_color(v)?;
                self.cfg.color_fg = c;
                self.renderer.overrides.fg = c;
                self.renderer.refresh_theme();
            }
            SettingId::ColorBg => {
                let c = Self::parse_optional_color(v)?;
                self.cfg.color_bg = c;
                self.renderer.overrides.bg = c;
                self.renderer.refresh_theme();
            }
            SettingId::ColorCursor => {
                let c = Self::parse_optional_color(v)?;
                self.cfg.color_cursor = c;
                self.renderer.overrides.cursor = c;
                self.renderer.refresh_theme();
            }
            SettingId::ColorSelection => {
                let c = Self::parse_optional_color(v)?;
                self.cfg.color_selection = c;
                self.renderer.overrides.selection = c;
                self.renderer.refresh_theme();
            }
            SettingId::ColorAnsi(i) => {
                let idx = i as usize;
                if idx >= 16 {
                    return Err("invalid ANSI color index".into());
                }
                let c = Self::parse_optional_color(v)?;
                self.cfg.color_ansi[idx] = c;
                self.renderer.overrides.ansi[idx] = c;
                self.renderer.refresh_theme();
            }
            SettingId::KeyBinding(id) => {
                let Some(info) = CMD_TABLE.iter().find(|c| c.id == id) else {
                    return Err(format!("unknown command `{}`", id));
                };
                let val = v.to_ascii_lowercase();
                if !val.is_empty() && val != "none" && parse_binding(&val, info.cmd).is_none() {
                    return Err(format!("invalid chord `{}`", v));
                }
                let cfg_id = id.replace('-', "_");
                self.cfg.key_bindings.retain(|(k, _)| k.to_ascii_lowercase().replace('-', "_") != cfg_id);
                let stored = if val.is_empty() { "none".to_string() } else { val };
                self.cfg.key_bindings.push((cfg_id.clone(), stored.clone()));
                self.bindings = build_bindings(&self.cfg.key_bindings);
                self.persist_setting(&format!("key_{}", cfg_id), &stored);
                return Ok(());
            }
            _ => return Err(format!("{} is toggled with Enter", id.name())),
        }
        let key = id.name();
        let value = if matches!(
            id,
            SettingId::ColorFg
                | SettingId::ColorBg
                | SettingId::ColorCursor
                | SettingId::ColorSelection
                | SettingId::ColorAnsi(_)
                | SettingId::Shell
                | SettingId::Title
                | SettingId::FontBold
                | SettingId::FontItalic
                | SettingId::FontBoldItalic
                | SettingId::AppId
        ) {
            v.to_string()
        } else if id == SettingId::Geometry {
            format!("{}x{}", self.cfg.init_w, self.cfg.init_h)
        } else {
            self.setting_value(id)
        };
        self.persist_setting(&key, &value);
        Ok(())
    }

    fn numeric_setting_value(&self, id: SettingId) -> Option<i32> {
        match id {
            SettingId::Padding => Some(self.cfg.padding),
            SettingId::PaneGap => Some(self.cfg.pane_gap),
            SettingId::Margin => Some(self.cfg.margin),
            _ => None,
        }
    }

    fn apply_font_choice(&mut self, idx: usize) {
        let Some(choice) = crate::font::mono_fonts().get(idx) else { return };
        let path = choice.path.clone();
        if !std::path::Path::new(&path).exists() {
            self.set_status(format!("font: missing {}", path), 3000);
            return;
        }
        self.cfg.font = Some(path.clone());
        self.cfg.font_bold = None;
        self.cfg.font_italic = None;
        self.cfg.font_bold_italic = None;
        let dark = self.renderer.theme.dark;
        match Renderer::new_with_config(&self.cfg, dark) {
            Some(mut r) => {
                let px = self.renderer.fonts.px;
                let dpi = self.force_scale.unwrap_or(self.scale);
                r.set_px(px, dpi);
                self.renderer = r;
                self.relayout();
                self.needs_render = true;
                self.set_status(format!("font: {}", crate::font::font_label(&path)), 2000);
                self.persist_setting("font", &path);
                self.persist_remove_setting("font_bold");
                self.persist_remove_setting("font_italic");
                self.persist_remove_setting("font_bold_italic");
            }
            None => self.set_status(format!("font: cannot load {}", path), 3000),
        }
    }

    fn persist_setting(&mut self, key: &str, value: &str) {
        let Some(path) = self.cfg.config_file.clone() else {
            self.set_status("config file disabled: setting not saved".into(), 2500);
            return;
        };
        match crate::config::save_setting(&path, key, value) {
            Ok(()) => {
                if !value.is_empty() {
                    self.set_status(format!("saved {} -> {}", key, path.display()), 1400);
                }
            }
            Err(e) => {
                let msg = format!("config save: {}: {}", path.display(), e);
                eprintln!("vesper: {}", msg);
                self.set_status(msg, 3500);
            }
        }
    }

    fn persist_remove_setting(&mut self, key: &str) {
        let Some(path) = self.cfg.config_file.clone() else { return };
        if let Err(e) = crate::config::remove_setting(&path, key) {
            let msg = format!("config save: {}: {}", path.display(), e);
            eprintln!("vesper: {}", msg);
            self.set_status(msg, 3500);
        }
    }

    fn reset_setting(&mut self, id: SettingId) {
        let name = id.name();
        let Some(path) = self.cfg.config_file.clone() else {
            self.set_status("reset failed: no config file".into(), 2500);
            return;
        };
        let mut keys = vec![name.clone()];
        if matches!(id, SettingId::Font) {
            keys.extend(["font_bold".into(), "font_italic".into(), "font_bold_italic".into()]);
        }
        for key in keys {
            if let Err(e) = crate::config::remove_setting(&path, &key) {
                let msg = format!("config reset: {}: {}", path.display(), e);
                eprintln!("vesper: {}", msg);
                self.set_status(msg, 3500);
                return;
            }
        }
        self.reload_config();
        self.palette = None;
        self.set_status(format!("reset {} to default", name), 2000);
    }

    fn parse_optional_color(v: &str) -> Result<Option<u32>, String> {
        if v.is_empty() {
            Ok(None)
        } else {
            parse_color(v).map(Some).ok_or_else(|| format!("invalid color `{}`", v))
        }
    }

    fn palette_activate(&mut self, action: Option<PaletteAction>) {
        match action {
            Some(PaletteAction::Cmd(c)) => {
                self.palette = None;
                self.run_command(c);
            }
            Some(PaletteAction::Setting(id)) => {
                if id == SettingId::Font {
                    let current = self.renderer.fonts.primary_path().map(|s| s.to_string());
                    let choices = crate::font::mono_fonts();
                    let sel = current
                        .and_then(|c| choices.iter().position(|f| f.path == c))
                        .unwrap_or(0);
                    if let Some(st) = self.palette.as_mut() {
                        st.mode = PaletteMode::Fonts;
                        st.query.clear();
                        st.cursor = 0;
                        st.selected = sel;
                        st.edit_error = None;
                    }
                } else if let Some(values) = preset_values(id) {
                    let sel = self
                        .numeric_setting_value(id)
                        .and_then(|c| values.iter().position(|v| *v == c))
                        .unwrap_or(0);
                    if let Some(st) = self.palette.as_mut() {
                        st.mode = PaletteMode::Presets(id);
                        st.query.clear();
                        st.cursor = 0;
                        st.selected = sel;
                        st.edit_error = None;
                    }
                } else if id.cycles() {
                    let res = self.cycle_setting(id);
                    if let Some(st) = self.palette.as_mut() {
                        st.edit_error = res.err();
                    }
                } else {
                    let initial = self.setting_edit_value(id);
                    if let Some(st) = self.palette.as_mut() {
                        st.edit = Some(SettingEdit { id, buffer: initial, cursor: 0 });
                        if let Some(e) = st.edit.as_mut() {
                            e.cursor = e.buffer.chars().count();
                        }
                        st.edit_error = None;
                    }
                }
            }
            Some(PaletteAction::Font(idx)) => {
                self.palette = None;
                self.apply_font_choice(idx);
            }
            Some(PaletteAction::Preset(id, v)) => {
                self.palette = None;
                if let Err(e) = self.apply_setting(id, &v.to_string()) {
                    self.set_status(e, 3000);
                }
            }
            Some(PaletteAction::Tab(idx)) => {
                self.palette = None;
                self.move_pane_to_tab_idx(idx);
            }
            Some(PaletteAction::Session(idx)) => {
                let name = self.palette.as_ref().and_then(|st| st.sessions.get(idx)).map(|(n, _)| n.clone());
                self.palette = None;
                if let Some(name) = name {
                    self.spawn_session_window(&name);
                }
            }
            None => self.palette = None,
        }
        self.needs_render = true;
    }

    fn palette_edit_buttons(&self, bw: i32, bh: i32) -> Option<(Rect, Rect, Rect, Rect)> {
        let st = self.palette.as_ref()?;
        let edit = st.edit.as_ref()?;
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad = self.px(8);
        let w = self.px(560).min(bw - self.px(20)).max(self.px(220));
        let bh_btn = ch + self.px(6);
        let err_h = if st.edit_error.is_some() { ch + self.px(4) } else { 0 };
        let h = pad * 2 + ch + self.px(8) + bh_btn + err_h;
        let x = ((bw - w) / 2).max(0);
        let y = (self.px(28)).max(self.tab_bar_h / 2).min((bh - h).max(0));
        let panel = Rect::new(x, y, w, h);
        let input = Rect::new(x + pad, y + pad, (w - pad * 2).max(1), ch);
        let bw_btn = self.px(86).max(64);
        let by = y + h - pad - bh_btn;
        let ok = Rect::new(x + w - pad - bw_btn * 2 - self.px(6), by, bw_btn, bh_btn);
        let cancel = Rect::new(x + w - pad - bw_btn, by, bw_btn, bh_btn);
        let _ = edit;
        Some((panel, input, ok, cancel))
    }

    fn palette_row_hit(&self, px: f64, py: f64) -> Option<(usize, Rect)> {
        let st = self.palette.as_ref()?;
        if st.edit.is_some() {
            return None;
        }
        let (bw, bh) = self.buf_size();
        let bw_i = bw;
        let bh_i = bh;
        let cw = self.renderer.cell_w().max(1) as i32;
        let ch = self.renderer.cell_h().max(1) as i32;
        let pad = self.px(8);
        let row_h = ch + self.px(6);
        let w = self.px(560).min(bw_i - self.px(20)).max(self.px(220));
        let list_len = self.palette_entries().len();
        let max_rows = 12usize.min(list_len.max(1));
        let h = pad * 2 + row_h * (max_rows as i32 + 1) + ch;
        let x = ((bw_i - w) / 2).max(0);
        let y = (self.px(28)).max(self.tab_bar_h / 2).min((bh_i - h).max(0));
        let scroll = if st.selected >= max_rows { st.selected + 1 - max_rows } else { 0 };
        let pad_x = self.px(8);
        for row in scroll..(scroll + max_rows).min(list_len) {
            let ry = y + pad + row_h * (1 + (row - scroll) as i32);
            let r = Rect::new(x + pad_x, ry, w - 2 * pad_x, row_h);
            if r.contains(px, py) {
                return Some((row, r));
            }
        }
        let _ = cw;
        None
    }

    fn key_chord_string(ev: &KeyEvent) -> Option<String> {
        let mut s = String::new();
        if ev.ctrl { s.push_str("ctrl+"); }
        if ev.alt { s.push_str("alt+"); }
        if ev.shift { s.push_str("shift+"); }
        let key = match ev.keysym {
            KEY_Return => "return".to_string(),
            KEY_KP_Enter => "kp_enter".to_string(),
            KEY_Escape => "escape".to_string(),
            KEY_Tab => "tab".to_string(),
            KEY_ISO_Left_Tab => "iso_left_tab".to_string(),
            KEY_BackSpace => "backspace".to_string(),
            KEY_Insert => "insert".to_string(),
            KEY_Delete => "delete".to_string(),
            KEY_Home => "home".to_string(),
            KEY_End => "end".to_string(),
            KEY_Page_Up => "page_up".to_string(),
            KEY_Page_Down => "page_down".to_string(),
            KEY_Left => "left".to_string(),
            KEY_Right => "right".to_string(),
            KEY_Up => "up".to_string(),
            KEY_Down => "down".to_string(),
            KEY_F1 => "f1".to_string(), KEY_F2 => "f2".to_string(), KEY_F3 => "f3".to_string(),
            KEY_F4 => "f4".to_string(), KEY_F5 => "f5".to_string(), KEY_F6 => "f6".to_string(),
            KEY_F7 => "f7".to_string(), KEY_F8 => "f8".to_string(), KEY_F9 => "f9".to_string(),
            KEY_F10 => "f10".to_string(), KEY_F11 => "f11".to_string(), KEY_F12 => "f12".to_string(),
            KEY_space => "space".to_string(),
            k if (0x20..0x7f).contains(&k) => (k as u8 as char).to_ascii_lowercase().to_string(),
            _ => {
                let ch = ev.utf8.chars().next()?;
                if ch.is_control() { return None; }
                ch.to_ascii_lowercase().to_string()
            }
        };
        s.push_str(&key);
        Some(s)
    }

    fn handle_prefs_key(&mut self, ev: &KeyEvent) {
        let Some(st) = self.prefs.as_ref() else { return };
        if let Some(cmd) = st.capture {
            if ev.keysym == KEY_Escape {
                if let Some(st) = self.prefs.as_mut() { st.capture = None; }
                self.needs_render = true;
                return;
            }
            if ev.keysym == KEY_BackSpace || ev.keysym == KEY_Delete {
                if let Some(id) = CMD_TABLE.iter().find(|c| c.cmd == cmd).map(|c| c.id) {
                    let _ = self.apply_setting(SettingId::KeyBinding(id), "none");
                }
                if let Some(st) = self.prefs.as_mut() { st.capture = None; }
                self.needs_render = true;
                return;
            }
            if let Some(chord) = Self::key_chord_string(ev) {
                let id = CMD_TABLE.iter().find(|c| c.cmd == cmd).map(|c| c.id);
                if let Some(id) = id {
                    match self.apply_setting(SettingId::KeyBinding(id), &chord) {
                        Ok(()) => {
                            if let Some(st) = self.prefs.as_mut() {
                                st.capture = None;
                                st.edit_error = None;
                            }
                            self.set_status(format!("bound {} to {}", cmd_label(cmd), chord), 1600);
                        }
                        Err(e) => {
                            if let Some(st) = self.prefs.as_mut() {
                                st.edit_error = Some(e);
                            }
                        }
                    }
                }
            }
            self.needs_render = true;
            return;
        }
        if let Some(edit) = st.edit.as_ref() {
            let id = edit.id;
            match ev.keysym {
                KEY_Escape => {
                    if let Some(st) = self.prefs.as_mut() {
                        st.edit = None;
                        st.edit_error = None;
                    }
                }
                KEY_Return | KEY_KP_Enter => {
                    let buf = self.prefs.as_ref().and_then(|st| st.edit.as_ref()).map(|e| e.buffer.clone()).unwrap_or_default();
                    match self.apply_setting(id, &buf) {
                        Ok(()) => {
                            if let Some(st) = self.prefs.as_mut() {
                                st.edit = None;
                                st.edit_error = None;
                            }
                        }
                        Err(e) => {
                            if let Some(st) = self.prefs.as_mut() {
                                st.edit_error = Some(e);
                            }
                        }
                    }
                }
                KEY_Left => {
                    if let Some(e) = self.prefs.as_mut().and_then(|st| st.edit.as_mut()) { e.cursor = e.cursor.saturating_sub(1); }
                }
                KEY_Right => {
                    if let Some(e) = self.prefs.as_mut().and_then(|st| st.edit.as_mut()) { e.cursor = clamp_cursor(&e.buffer, e.cursor + 1); }
                }
                KEY_Home => {
                    if let Some(e) = self.prefs.as_mut().and_then(|st| st.edit.as_mut()) { e.cursor = 0; }
                }
                KEY_End => {
                    if let Some(e) = self.prefs.as_mut().and_then(|st| st.edit.as_mut()) { e.cursor = e.buffer.chars().count(); }
                }
                KEY_BackSpace => {
                    if let Some(e) = self.prefs.as_mut().and_then(|st| st.edit.as_mut()) { delete_chars_before(&mut e.buffer, &mut e.cursor, 1); }
                    if let Some(st) = self.prefs.as_mut() { st.edit_error = None; }
                }
                KEY_Delete => {
                    if let Some(e) = self.prefs.as_mut().and_then(|st| st.edit.as_mut()) { delete_chars_after(&mut e.buffer, &mut e.cursor, 1); }
                    if let Some(st) = self.prefs.as_mut() { st.edit_error = None; }
                }
                _ => {
                    if ev.ctrl && key_is_letter(ev, 'u') {
                        if let Some(e) = self.prefs.as_mut().and_then(|st| st.edit.as_mut()) { delete_chars_before(&mut e.buffer, &mut e.cursor, usize::MAX); }
                    } else if ev.ctrl && key_is_letter(ev, 'v') {
                        let text = String::from_utf8_lossy(&self.clipboard_data).into_owned();
                        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                        if !clean.is_empty() {
                            if let Some(e) = self.prefs.as_mut().and_then(|st| st.edit.as_mut()) { insert_text_at(&mut e.buffer, &mut e.cursor, &clean); }
                        }
                    } else if !ev.ctrl && !ev.alt {
                        let clean: String = ev.utf8.chars().filter(|c| !c.is_control()).collect();
                        if !clean.is_empty() {
                            if let Some(e) = self.prefs.as_mut().and_then(|st| st.edit.as_mut()) { insert_text_at(&mut e.buffer, &mut e.cursor, &clean); }
                        }
                    }
                    if let Some(st) = self.prefs.as_mut() { st.edit_error = None; }
                }
            }
            self.needs_render = true;
            return;
        }
        let cat = st.category;
        let selected = st.selected;
        let settings = prefs_settings(cat);
        let (_bw, bh) = self.buf_size();
        let max_rows = self.prefs_max_rows(bh);
        match ev.keysym {
            KEY_Escape => {
                self.prefs = None;
            }
            KEY_Tab => {
                let n = prefs_categories().len();
                let c = if ev.shift { (cat + n - 1) % n } else { (cat + 1) % n };
                if let Some(st) = self.prefs.as_mut() {
                    st.category = c;
                    st.selected = 0;
                    st.scroll = 0;
                    st.focus_ring = true;
                }
            }
            KEY_ISO_Left_Tab => {
                let n = prefs_categories().len();
                let c = (cat + n - 1) % n;
                if let Some(st) = self.prefs.as_mut() {
                    st.category = c;
                    st.selected = 0;
                    st.scroll = 0;
                    st.focus_ring = true;
                }
            }
            KEY_Up | KEY_k => {
                if let Some(st) = self.prefs.as_mut() {
                    if !settings.is_empty() {
                        st.selected = if st.selected == 0 { settings.len() - 1 } else { st.selected - 1 };
                        st.focus_ring = true;
                        st.scroll = ensure_scroll(st.selected, st.scroll, max_rows);
                    }
                }
            }
            KEY_Down | KEY_j => {
                if let Some(st) = self.prefs.as_mut() {
                    if !settings.is_empty() {
                        st.selected = (st.selected + 1) % settings.len();
                        st.focus_ring = true;
                        st.scroll = ensure_scroll(st.selected, st.scroll, max_rows);
                    }
                }
            }
            KEY_Page_Up => {
                if let Some(st) = self.prefs.as_mut() {
                    st.selected = st.selected.saturating_sub(max_rows);
                    st.scroll = ensure_scroll(st.selected, st.scroll, max_rows);
                }
            }
            KEY_Page_Down => {
                if let Some(st) = self.prefs.as_mut() {
                    if !settings.is_empty() {
                        st.selected = (st.selected + max_rows).min(settings.len() - 1);
                        st.scroll = ensure_scroll(st.selected, st.scroll, max_rows);
                    }
                }
            }
            KEY_Left => {
                if let Some(&id) = settings.get(selected) {
                    self.prefs_step(id, -1);
                }
            }
            KEY_Right => {
                if let Some(&id) = settings.get(selected) {
                    self.prefs_step(id, 1);
                }
            }
            KEY_Return | KEY_KP_Enter | KEY_space => {
                if let Some(&id) = settings.get(selected) {
                    self.prefs_activate(id);
                }
            }
            _ => {
                if ev.ctrl && key_is_letter(ev, 'r') {
                    if let Some(&id) = settings.get(selected) {
                        let cat = cat;
                        let sel = selected;
                        self.reset_setting(id);
                        self.open_prefs();
                        if let Some(st) = self.prefs.as_mut() {
                            st.category = cat;
                            st.selected = sel;
                        }
                    }
                }
            }
        }
        self.needs_render = true;
    }

    fn handle_rename_key(&mut self, ev: &KeyEvent) {
        if self.tab_rename.is_none() { return; }
        match ev.keysym {
            KEY_Escape => {
                self.tab_rename = None;
            }
            KEY_Return | KEY_KP_Enter => {
                if let Some(st) = self.tab_rename.take() {
                    if let Some(tab) = self.tabs.get_mut(st.tab) {
                        let trimmed = st.buffer.trim();
                        tab.custom_title = if trimmed.is_empty() { None } else { Some(trimmed.to_string()) };
                    }
                    self.needs_render = true;
                }
            }
            KEY_Left => {
                if let Some(st) = self.tab_rename.as_mut() { st.cursor = st.cursor.saturating_sub(1); }
            }
            KEY_Right => {
                if let Some(st) = self.tab_rename.as_mut() { st.cursor = clamp_cursor(&st.buffer, st.cursor + 1); }
            }
            KEY_Home => {
                if let Some(st) = self.tab_rename.as_mut() { st.cursor = 0; }
            }
            KEY_End => {
                if let Some(st) = self.tab_rename.as_mut() { st.cursor = st.buffer.chars().count(); }
            }
            KEY_BackSpace => {
                if let Some(st) = self.tab_rename.as_mut() { delete_chars_before(&mut st.buffer, &mut st.cursor, 1); }
            }
            KEY_Delete => {
                if let Some(st) = self.tab_rename.as_mut() { delete_chars_after(&mut st.buffer, &mut st.cursor, 1); }
            }
            _ => {
                if ev.ctrl && key_is_letter(ev, 'u') {
                    if let Some(st) = self.tab_rename.as_mut() { delete_chars_before(&mut st.buffer, &mut st.cursor, usize::MAX); }
                } else if ev.ctrl && key_is_letter(ev, 'v') {
                    let text = String::from_utf8_lossy(&self.clipboard_data).into_owned();
                    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                    if !clean.is_empty() {
                        if let Some(st) = self.tab_rename.as_mut() { insert_text_at(&mut st.buffer, &mut st.cursor, &clean); }
                    }
                } else if !ev.ctrl && !ev.alt {
                    let clean: String = ev.utf8.chars().filter(|c| !c.is_control()).collect();
                    if !clean.is_empty() {
                        if let Some(st) = self.tab_rename.as_mut() { insert_text_at(&mut st.buffer, &mut st.cursor, &clean); }
                    }
                }
            }
        }
        self.needs_render = true;
    }

    fn clear_notifications(&mut self) {
        let n = self.notifications.len();
        self.notifications.clear();
        if let Some(st) = self.notifications_state.as_mut() {
            st.selected = 0;
            st.scroll = 0;
        }
        if n > 0 {
            self.set_status(format!("cleared {} notification(s)", n), 2000);
        } else {
            self.set_status("no notifications".into(), 1800);
        }
        self.needs_render = true;
    }

    fn handle_notifications_key(&mut self, ev: &KeyEvent) {
        let Some(st) = self.notifications_state.as_ref() else { return };
        let n = self.notifications.len();
        match ev.keysym {
            KEY_Escape => self.notifications_state = None,
            KEY_Up | KEY_k => {
                if let Some(st) = self.notifications_state.as_mut() {
                    st.selected = wrap_selection(st.selected, n, -1);
                }
            }
            KEY_Down | KEY_j => {
                if let Some(st) = self.notifications_state.as_mut() {
                    st.selected = wrap_selection(st.selected, n, 1);
                }
            }
            KEY_Page_Up => {
                if let Some(st) = self.notifications_state.as_mut() {
                    st.selected = clamp_selection(st.selected, n, -10);
                }
            }
            KEY_Page_Down => {
                if let Some(st) = self.notifications_state.as_mut() {
                    st.selected = clamp_selection(st.selected, n, 10);
                }
            }
            KEY_Home => {
                if let Some(st) = self.notifications_state.as_mut() {
                    st.selected = 0;
                }
            }
            KEY_End => {
                if let Some(st) = self.notifications_state.as_mut() {
                    st.selected = n.saturating_sub(1);
                }
            }
            KEY_d if !ev.ctrl && !ev.alt => {
                self.toggle_dnd();
            }
            KEY_Return | KEY_KP_Enter => {
                let item = self.notifications.get(st.selected).map(|n| n.pane);
                self.notifications_state = None;
                if let Some(pane) = item {
                    if let Some(tab_idx) = self.tabs.iter().position(|t| node_contains(&t.root, pane)) {
                        self.active_tab = tab_idx;
                        if let Some(tab) = self.tabs.get_mut(tab_idx) { tab.focus = pane; }
                        self.relayout();
                    }
                }
            }
            KEY_Delete | KEY_BackSpace => {
                if st.selected < n {
                    self.notifications.remove(st.selected);
                    if let Some(st) = self.notifications_state.as_mut() {
                        if !self.notifications.is_empty() && st.selected >= self.notifications.len() {
                            st.selected = self.notifications.len() - 1;
                        }
                    }
                }
            }
            KEY_c if !ev.ctrl && !ev.alt => {
                self.clear_notifications();
            }
            _ => {}
        }
        self.needs_render = true;
    }

    fn handle_error_key(&mut self, ev: &KeyEvent) {
        if self.error_panel.is_none() && self.fatal_error.is_none() { return; }
        if ev.ctrl && key_is_letter(ev, 'c') {
            self.copy_error_text();
            return;
        }
        if ev.keysym == KEY_Escape || ev.keysym == KEY_Return || ev.keysym == KEY_KP_Enter {
            self.dismiss_error();
        }
        self.needs_render = true;
    }

    fn copy_error_text(&mut self) {
        let text = if let Some(err) = &self.fatal_error {
            err.clone()
        } else if let Some(ep) = &self.error_panel {
            format!("{}\n{}", ep.title, ep.message)
        } else {
            return;
        };
        let bytes = text.into_bytes();
        self.set_clipboard(bytes.clone());
        self.set_primary(bytes);
        self.set_status("copied error".into(), 1500);
    }

    fn dismiss_error(&mut self) {
        if self.fatal_error.is_some() {
            self.fatal_error = None;
            self.running = false;
        }
        self.error_panel = None;
        self.needs_render = true;
    }

    fn handle_action_dialog(&mut self, action: DialogAction) {
        match action {
            DialogAction::ConfirmYes => {
                if let Some(pc) = self.pending_confirm.take() {
                    self.execute_pending_confirm(pc);
                }
                self.needs_render = true;
            }
            DialogAction::ConfirmNo => {
                self.pending_confirm = None;
                self.relayout();
                self.needs_render = true;
            }
            DialogAction::SearchToggleCase => {
                self.search_case = !self.search_case;
                if !self.search_query.is_empty() { self.search_query_changed(); }
                self.needs_render = true;
            }
            DialogAction::SearchToggleRegex => {
                self.search_regex = !self.search_regex;
                if !self.search_query.is_empty() { self.search_query_changed(); }
                self.needs_render = true;
            }
            DialogAction::SearchToggleWord => {
                self.search_word = !self.search_word;
                if !self.search_query.is_empty() { self.search_query_changed(); }
                self.needs_render = true;
            }
            DialogAction::SearchToggleScope => {
                self.cfg.search_all = !self.cfg.search_all;
                let v = if self.cfg.search_all { "all" } else { "pane" };
                self.persist_setting("search_scope", v);
                if !self.search_query.is_empty() { self.search_query_changed(); }
                self.needs_render = true;
            }
            DialogAction::SearchPrev => { self.search_step(false); }
            DialogAction::SearchNext => { self.search_step(true); }
            DialogAction::SearchClose => { self.exit_search(); }
            DialogAction::SearchResult(idx) => {
                self.search_apply_result(idx);
                self.needs_render = true;
            }
            DialogAction::CopyCopy => {
                self.copy_mode_yank_selection();
                self.exit_copy_mode();
                self.needs_render = true;
            }
            DialogAction::CopyBlock => {
                self.copy_block = !self.copy_block;
                if self.copy_block { self.copy_linewise = false; }
                self.copy_mode_refresh_selection();
                self.needs_render = true;
            }
            DialogAction::CopyLinewise => {
                self.copy_linewise = !self.copy_linewise;
                if self.copy_linewise { self.copy_block = false; }
                self.copy_mode_refresh_selection();
                self.needs_render = true;
            }
            DialogAction::CopyEdit => { self.open_copy_editor(); }
            DialogAction::CopyQuit => { self.exit_copy_mode(); }
            DialogAction::CopyEditAccept => {
                if let Some(e) = self.copy_edit.take() {
                    let bytes = e.buffer.into_bytes();
                    self.set_clipboard(bytes.clone());
                    self.set_primary(bytes);
                    self.exit_copy_mode();
                    self.set_status("copied edited selection".into(), 1500);
                }
                self.needs_render = true;
            }
            DialogAction::CopyEditCancel => {
                self.copy_edit = None;
                self.needs_render = true;
            }
            DialogAction::PrefsClose => {
                self.prefs = None;
                self.prefs_drag = None;
                self.needs_render = true;
            }
            DialogAction::PrefsCategory(i) => {
                if let Some(st) = self.prefs.as_mut() {
                    st.category = i.min(prefs_categories().len().saturating_sub(1));
                    st.selected = 0;
                    st.scroll = 0;
                    st.focus_ring = true;
                    st.edit = None;
                    st.edit_error = None;
                    st.capture = None;
                }
                self.needs_render = true;
            }
            DialogAction::PrefsRow(idx) => {
                let id = self.prefs.as_ref().and_then(|st| prefs_settings(st.category).get(idx).copied());
                if let Some(id) = id {
                    if let Some(st) = self.prefs.as_mut() {
                        st.selected = idx;
                        st.focus_ring = true;
                        st.edit_error = None;
                        st.capture = None;
                    }
                    self.prefs_activate(id);
                }
                self.needs_render = true;
            }
            DialogAction::PrefsLeft | DialogAction::PrefsRight => {
                let dir = if matches!(action, DialogAction::PrefsLeft) { -1 } else { 1 };
                let id = self.prefs.as_ref().and_then(|st| prefs_settings(st.category).get(st.selected).copied());
                if let Some(id) = id {
                    self.prefs_step(id, dir);
                }
                self.needs_render = true;
            }
            DialogAction::PrefsReset => {
                let id = self.prefs.as_ref().and_then(|st| prefs_settings(st.category).get(st.selected).copied());
                if let Some(id) = id {
                    let (cat, sel) = self.prefs.as_ref().map(|st| (st.category, st.selected)).unwrap_or((0, 0));
                    self.reset_setting(id);
                    self.open_prefs();
                    if let Some(st) = self.prefs.as_mut() {
                        st.category = cat;
                        st.selected = sel;
                    }
                }
                self.needs_render = true;
            }
            DialogAction::PrefsEditAccept => {
                let edit = self.prefs.as_ref().and_then(|st| st.edit.as_ref()).map(|e| (e.id, e.buffer.clone()));
                if let Some((id, buf)) = edit {
                    match self.apply_setting(id, &buf) {
                        Ok(()) => {
                            if let Some(st) = self.prefs.as_mut() {
                                st.edit = None;
                                st.edit_error = None;
                            }
                        }
                        Err(e) => {
                            if let Some(st) = self.prefs.as_mut() {
                                st.edit_error = Some(e);
                            }
                        }
                    }
                }
                self.needs_render = true;
            }
            DialogAction::PrefsEditCancel => {
                if let Some(st) = self.prefs.as_mut() {
                    st.edit = None;
                    st.edit_error = None;
                }
                self.needs_render = true;
            }
            DialogAction::PrefsSlider(id, frac) => {
                self.prefs_slider_apply(id, frac);
            }
            DialogAction::PrefsColorPreset(c) => {
                if let Some(st) = self.prefs.as_mut() {
                    if let Some(edit) = st.edit.as_mut() {
                        edit.buffer = format!("#{:06x}", c);
                        edit.cursor = edit.buffer.chars().count();
                        st.edit_error = None;
                    }
                }
                self.needs_render = true;
            }
            DialogAction::NotifRow(idx) => {
                if let Some(st) = self.notifications_state.as_mut() {
                    st.selected = idx;
                    st.scroll = 0;
                }
                let pane = self.notifications.get(idx).map(|n| n.pane);
                self.notifications_state = None;
                if let Some(pane) = pane {
                    if let Some(tab_idx) = self.tabs.iter().position(|t| node_contains(&t.root, pane)) {
                        self.active_tab = tab_idx;
                        if let Some(tab) = self.tabs.get_mut(tab_idx) { tab.focus = pane; }
                        self.relayout();
                    }
                }
                self.needs_render = true;
            }
            DialogAction::RenameAccept => {
                if let Some(st) = self.tab_rename.take() {
                    if let Some(tab) = self.tabs.get_mut(st.tab) {
                        let trimmed = st.buffer.trim();
                        tab.custom_title = if trimmed.is_empty() { None } else { Some(trimmed.to_string()) };
                    }
                    self.needs_render = true;
                }
            }
        }
    }

    fn handle_palette_key(&mut self, ev: &KeyEvent) {
        if self.palette.is_none() { return; }
        if self.palette.as_ref().and_then(|p| p.edit.as_ref()).is_some() {
            match ev.keysym {
                KEY_Escape => {
                    if let Some(st) = self.palette.as_mut() {
                        st.edit = None;
                        st.edit_error = None;
                    }
                }
                KEY_Return | KEY_KP_Enter => {
                    let (id, buf) = {
                        let Some(st) = self.palette.as_ref() else { return };
                        let Some(e) = st.edit.as_ref() else { return };
                        (e.id, e.buffer.clone())
                    };
                    match self.apply_setting(id, &buf) {
                        Ok(()) => self.palette = None,
                        Err(e) => {
                            if let Some(st) = self.palette.as_mut() {
                                st.edit_error = Some(e);
                            }
                        }
                    }
                }
                KEY_Left => {
                    if let Some(e) = self.palette.as_mut().and_then(|st| st.edit.as_mut()) {
                        e.cursor = e.cursor.saturating_sub(1);
                    }
                }
                KEY_Right => {
                    if let Some(e) = self.palette.as_mut().and_then(|st| st.edit.as_mut()) {
                        e.cursor = clamp_cursor(&e.buffer, e.cursor + 1);
                    }
                }
                KEY_Home => {
                    if let Some(e) = self.palette.as_mut().and_then(|st| st.edit.as_mut()) {
                        e.cursor = 0;
                    }
                }
                KEY_End => {
                    if let Some(e) = self.palette.as_mut().and_then(|st| st.edit.as_mut()) {
                        e.cursor = e.buffer.chars().count();
                    }
                }
                KEY_BackSpace => {
                    if let Some(st) = self.palette.as_mut() {
                        if let Some(e) = st.edit.as_mut() {
                            delete_chars_before(&mut e.buffer, &mut e.cursor, 1);
                        }
                        st.edit_error = None;
                    }
                }
                KEY_Delete => {
                    if let Some(st) = self.palette.as_mut() {
                        if let Some(e) = st.edit.as_mut() {
                            delete_chars_after(&mut e.buffer, &mut e.cursor, 1);
                        }
                        st.edit_error = None;
                    }
                }
                _ => {
                    if ev.ctrl && key_is_letter(ev, 'u') {
                        if let Some(st) = self.palette.as_mut() {
                            if let Some(e) = st.edit.as_mut() {
                                delete_chars_before(&mut e.buffer, &mut e.cursor, usize::MAX);
                            }
                            st.edit_error = None;
                        }
                    } else if ev.ctrl && key_is_letter(ev, 'v') {
                        let text = String::from_utf8_lossy(&self.clipboard_data).into_owned();
                        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                        if !clean.is_empty() {
                            if let Some(st) = self.palette.as_mut() {
                                if let Some(e) = st.edit.as_mut() {
                                    insert_text_at(&mut e.buffer, &mut e.cursor, &clean);
                                }
                                st.edit_error = None;
                            }
                        }
                    } else if !ev.ctrl && !ev.alt {
                        let clean: String = ev.utf8.chars().filter(|c| !c.is_control()).collect();
                        if !clean.is_empty() {
                            if let Some(st) = self.palette.as_mut() {
                                if let Some(e) = st.edit.as_mut() {
                                    insert_text_at(&mut e.buffer, &mut e.cursor, &clean);
                                }
                                st.edit_error = None;
                            }
                        }
                    }
                }
            }
            self.needs_render = true;
            return;
        }
        match ev.keysym {
            KEY_Escape => {
                let sub = self.palette.as_ref().map(|p| p.mode != PaletteMode::Commands).unwrap_or(false);
                if sub {
                    if let Some(st) = self.palette.as_mut() {
                        st.mode = PaletteMode::Commands;
                        st.query.clear();
                        st.cursor = 0;
                        st.selected = 0;
                        st.edit_error = None;
                    }
                } else {
                    self.palette = None;
                }
                self.needs_render = true;
            }
            KEY_Left => {
                if let Some(st) = self.palette.as_mut() {
                    st.cursor = st.cursor.saturating_sub(1);
                }
                self.needs_render = true;
            }
            KEY_Right => {
                if let Some(st) = self.palette.as_mut() {
                    st.cursor = clamp_cursor(&st.query, st.cursor + 1);
                }
                self.needs_render = true;
            }
            KEY_Home => {
                if let Some(st) = self.palette.as_mut() {
                    st.cursor = 0;
                }
                self.needs_render = true;
            }
            KEY_End => {
                if let Some(st) = self.palette.as_mut() {
                    st.cursor = st.query.chars().count();
                }
                self.needs_render = true;
            }
            KEY_BackSpace => {
                if let Some(st) = self.palette.as_mut() {
                    delete_chars_before(&mut st.query, &mut st.cursor, 1);
                    st.selected = 0;
                }
                self.needs_render = true;
            }
            KEY_Delete => {
                if let Some(st) = self.palette.as_mut() {
                    delete_chars_after(&mut st.query, &mut st.cursor, 1);
                    st.selected = 0;
                }
                self.needs_render = true;
            }
            KEY_Return | KEY_KP_Enter => {
                let action = {
                    let Some(st) = self.palette.as_ref() else { return };
                    self.palette_entries().get(st.selected).map(|i| i.action)
                };
                self.palette_activate(action);
                self.needs_render = true;
            }
            KEY_Up => {
                let n = self.palette_entries().len();
                if let Some(st) = self.palette.as_mut() {
                    if n > 0 {
                        st.selected = if st.selected == 0 { n - 1 } else { st.selected - 1 };
                    }
                }
                self.needs_render = true;
            }
            KEY_Down => {
                let n = self.palette_entries().len();
                if let Some(st) = self.palette.as_mut() {
                    if n > 0 {
                        st.selected = (st.selected + 1) % n;
                    }
                }
                self.needs_render = true;
            }
            KEY_Page_Up => {
                let n = self.palette_entries().len();
                if let Some(st) = self.palette.as_mut() {
                    st.selected = wrap_selection(st.selected, n, -10);
                }
                self.needs_render = true;
            }
            KEY_Page_Down => {
                let n = self.palette_entries().len();
                if let Some(st) = self.palette.as_mut() {
                    st.selected = wrap_selection(st.selected, n, 10);
                }
                self.needs_render = true;
            }
            _ => {
                if ev.ctrl && key_is_letter(ev, 'r') {
                    let action = {
                        let Some(st) = self.palette.as_ref() else { return };
                        self.palette_entries().get(st.selected).map(|e| e.action)
                    };
                    if let Some(PaletteAction::Setting(id)) = action {
                        self.reset_setting(id);
                        self.needs_render = true;
                        return;
                    }
                }
                if ev.ctrl && key_is_letter(ev, 'v') {
                    let text = String::from_utf8_lossy(&self.clipboard_data).into_owned();
                    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                    if !clean.is_empty() {
                        if let Some(st) = self.palette.as_mut() {
                            insert_text_at(&mut st.query, &mut st.cursor, &clean);
                            st.selected = 0;
                        }
                        self.needs_render = true;
                    }
                    return;
                }
                if !ev.ctrl && !ev.alt {
                    let clean: String = ev.utf8.chars().filter(|c| !c.is_control()).collect();
                    if !clean.is_empty() {
                        if let Some(st) = self.palette.as_mut() {
                            insert_text_at(&mut st.query, &mut st.cursor, &clean);
                            st.selected = 0;
                        }
                        self.needs_render = true;
                    }
                }
            }
        }
    }

    fn handle_key_pressed(&mut self, evdev: u32) {
        self.had_user_input = true;
        // Any new key press stops key-repeat from a previously held key so a
        // modifier press can't leave the old key repeating with stale mods.
        self.held = None;
        let dead_before = self.kb.dead_pending().is_some();
        let ev = self.kb.key_event(evdev, true);
        if self.error_panel.is_some() || self.fatal_error.is_some() {
            self.handle_error_key(&ev);
            let _ = self.kb.key_event(evdev, false);
            return;
        }
        if self.prefs.is_some() {
            self.handle_prefs_key(&ev);
            let _ = self.kb.key_event(evdev, false);
            self.needs_render = true;
            return;
        }
        if self.notifications_state.is_some() {
            self.handle_notifications_key(&ev);
            let _ = self.kb.key_event(evdev, false);
            self.needs_render = true;
            return;
        }
        if self.tab_rename.is_some() {
            self.handle_rename_key(&ev);
            let _ = self.kb.key_event(evdev, false);
            return;
        }
        if self.nav_menu.is_some() {
            self.handle_nav_menu_key(&ev);
            let _ = self.kb.key_event(evdev, false);
            self.needs_render = true;
            return;
        }
        if let Some(pc) = self.pending_confirm.take() {
            let letter = layout_char(&ev).map(|c| c.to_ascii_lowercase());
            let accept = ev.keysym == KEY_Return || ev.keysym == KEY_KP_Enter || letter == Some('y');
            let cancel = ev.keysym == KEY_Escape || letter == Some('n');
            if accept {
                self.execute_pending_confirm(pc);
                self.needs_render = true;
            } else if cancel {
                self.relayout();
                self.needs_render = true;
            } else {
                self.pending_confirm = Some(pc);
            }
            let _ = self.kb.key_event(evdev, false);
            return;
        }
        if self.cheatsheet {
            let (visible, max_scroll) = self.cheatsheet_scroll_bounds();
            let mut close = false;
            match ev.keysym {
                KEY_Up | KEY_k => {
                    self.cheatsheet_scroll = self.cheatsheet_scroll.saturating_sub(1);
                }
                KEY_Down | KEY_j => {
                    self.cheatsheet_scroll = (self.cheatsheet_scroll + 1).min(max_scroll);
                }
                KEY_Page_Up => {
                    self.cheatsheet_scroll = self.cheatsheet_scroll.saturating_sub(visible);
                }
                KEY_Page_Down => {
                    self.cheatsheet_scroll = (self.cheatsheet_scroll + visible).min(max_scroll);
                }
                KEY_Escape | KEY_q => close = true,
                _ => close = true,
            }
            if close {
                self.cheatsheet = false;
                self.cheatsheet_scroll = 0;
            }
            let _ = self.kb.key_event(evdev, false);
            self.needs_render = true;
            return;
        }
        if self.palette.is_some() {
            self.handle_palette_key(&ev);
            let _ = self.kb.key_event(evdev, false);
            self.needs_render = true;
            return;
        }
        if self.tab_menu.is_some() {
            self.handle_tab_menu_key(&ev);
            let _ = self.kb.key_event(evdev, false);
            self.needs_render = true;
            return;
        }
        if self.action_menu.is_some() {
            self.handle_action_key(&ev);
            let _ = self.kb.key_event(evdev, false);
            self.needs_render = true;
            return;
        }
        if self.url_mode {
            self.handle_url_key(&ev);
            let _ = self.kb.key_event(evdev, false);
            self.needs_render = true;
            return;
        }
        if self.search_mode {
            self.handle_search_key(&ev);
            let _ = self.kb.key_event(evdev, false);
            self.needs_render = true;
            return;
        }
        if self.copy_mode {
            self.handle_copy_key(&ev);
            let _ = self.kb.key_event(evdev, false);
            self.needs_render = true;
            return;
        }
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
                newline_mode: p.term.newline_mode,
                backspace_bs: p.term.backspace_bs,
                kitty_flags: p.term.kitty_flags,
                app_keypad: p.term.app_keypad,
                modify_other_keys: p.term.modify_other_keys,
            },
            None => return,
        };
        let bytes = input::encode_key(&ev, modes);
        if bytes.is_empty() {
            if dead_before != self.kb.dead_pending().is_some() {
                self.relayout();
            }
            self.needs_render = true;
            return;
        }
        self.write_input_bytes(&bytes);
        if dead_before != self.kb.dead_pending().is_some() {
            self.relayout();
        }
        self.kbd_sel_level = 0;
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
        if ks == KEY_F3 && !ev.ctrl && !ev.alt {
            self.repeat_search(!ev.shift);
            return true;
        }
        if ev.shift && !ev.ctrl && !ev.alt {
            match ks {
                KEY_Page_Up | KEY_Page_Down => {
                    let id = self.focus_id();
                    let rows = self.focus_pane().map(|p| p.term.rows() as i32).unwrap_or(1).max(1);
                    let step = (rows - 1).max(1);
                    let delta = if ks == KEY_Page_Up { step } else { -step };
                    self.zoom_pane_scroll(id, delta);
                    return true;
                }
                _ => {}
            }
        }
        if ev.ctrl && (ks == KEY_Tab || ks == KEY_ISO_Left_Tab) {
            let back = ev.shift || ks == KEY_ISO_Left_Tab;
            self.cycle_tab(if back { -1 } else { 1 });
            return true;
        }
        if ev.alt && !ev.ctrl && !ev.shift {
            let idx = digit_tab_index(ks).or_else(|| digit_tab_index(ev.base_keysym));
            if let Some(idx) = idx {
                if idx < self.tabs.len() {
                    self.select_tab(idx);
                    return true;
                }
            }
        }
        if ev.alt && ev.shift && !ev.ctrl {
            match ks {
                KEY_Left => { self.resize_split(Axis::LeftRight, -0.05); return true; }
                KEY_Right => { self.resize_split(Axis::LeftRight, 0.05); return true; }
                KEY_Up => { self.resize_split(Axis::TopBottom, -0.05); return true; }
                KEY_Down => { self.resize_split(Axis::TopBottom, 0.05); return true; }
                _ => {}
            }
        }
        if ev.ctrl && ev.shift {
            match ks {
                KEY_Left | KEY_Right | KEY_Up | KEY_Down => {
                    self.focus_direction(ks);
                    return true;
                }
                _ => {}
            }
        }
        if let Some(b) = self.bindings.iter().find(|b| binding_matches(b, ev)).copied() {
            self.run_command(b.cmd);
            return true;
        }
        if ev.ctrl && ev.shift {
            match ks {
                KEY_KP_Add => { self.run_command(Cmd::ZoomIn); return true; }
                KEY_KP_Subtract => { self.run_command(Cmd::ZoomOut); return true; }
                KEY_KP_0 => { self.run_command(Cmd::ZoomReset); return true; }
                _ => {}
            }
        }
        false
    }

    fn record_recent_command(&mut self, cmd: Cmd) {
        if !CMD_TABLE.iter().any(|c| c.cmd == cmd) {
            return;
        }
        self.recent_commands.retain(|c| *c != cmd);
        self.recent_commands.insert(0, cmd);
        self.recent_commands.truncate(8);
    }

    fn run_command(&mut self, cmd: Cmd) {
        self.record_recent_command(cmd);
        match cmd {
            Cmd::NewTab => self.new_tab(),
            Cmd::ClosePane => { let id = self.focus_id(); self.request_close_pane(id); }
            Cmd::SplitLr => self.split_focused(Axis::LeftRight),
            Cmd::SplitTb => self.split_focused(Axis::TopBottom),
            Cmd::SplitAuto => self.split_auto(),
            Cmd::NextPane => self.cycle_focus(1),
            Cmd::PrevPane => self.cycle_focus(-1),
            Cmd::PaneZoom => {
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    tab.zoomed = !tab.zoomed;
                    self.relayout();
                    self.needs_render = true;
                }
            }
            Cmd::NextTab => self.cycle_tab(1),
            Cmd::PrevTab => self.cycle_tab(-1),
            Cmd::ToggleTheme => {
                self.follow_system = false;
                self.renderer.toggle_theme();
                self.cfg.theme = if self.renderer.theme.dark { ThemePref::Dark } else { ThemePref::Light };
                let v = self.setting_value(SettingId::Theme);
                self.persist_setting("theme", &v);
                self.needs_render = true;
            }
            Cmd::DarkTheme => {
                self.follow_system = false;
                self.renderer.set_dark(true);
                self.cfg.theme = ThemePref::Dark;
                self.persist_setting("theme", "dark");
                self.needs_render = true;
            }
            Cmd::LightTheme => {
                self.follow_system = false;
                self.renderer.set_dark(false);
                self.cfg.theme = ThemePref::Light;
                self.persist_setting("theme", "light");
                self.needs_render = true;
            }
            Cmd::AutoTheme => {
                self.cfg.theme = ThemePref::Auto;
                self.enable_auto_theme();
                self.persist_setting("theme", "auto");
            }
            Cmd::SchemeDefault => { self.cfg.scheme = Scheme::Default; self.renderer.set_scheme(Scheme::Default); self.persist_setting("scheme", "default"); self.needs_render = true; }
            Cmd::SchemeFlexoki => { self.cfg.scheme = Scheme::Flexoki; self.renderer.set_scheme(Scheme::Flexoki); self.persist_setting("scheme", "flexoki"); self.needs_render = true; }
            Cmd::SchemeVscode => { self.cfg.scheme = Scheme::Vscode; self.renderer.set_scheme(Scheme::Vscode); self.persist_setting("scheme", "vscode"); self.needs_render = true; }
            Cmd::SchemeKanso => { self.cfg.scheme = Scheme::Kanso; self.renderer.set_scheme(Scheme::Kanso); self.persist_setting("scheme", "kanso"); self.needs_render = true; }
            Cmd::SchemeGruvbox => { self.cfg.scheme = Scheme::Gruvbox; self.renderer.set_scheme(Scheme::Gruvbox); self.persist_setting("scheme", "gruvbox"); self.needs_render = true; }
            Cmd::SchemeSolarized => { self.cfg.scheme = Scheme::Solarized; self.renderer.set_scheme(Scheme::Solarized); self.persist_setting("scheme", "solarized"); self.needs_render = true; }
            Cmd::SchemeDracula => { self.cfg.scheme = Scheme::Dracula; self.renderer.set_scheme(Scheme::Dracula); self.persist_setting("scheme", "dracula"); self.needs_render = true; }
            Cmd::SchemeNord => { self.cfg.scheme = Scheme::Nord; self.renderer.set_scheme(Scheme::Nord); self.persist_setting("scheme", "nord"); self.needs_render = true; }
            Cmd::SchemeCatppuccinMocha => { self.cfg.scheme = Scheme::CatppuccinMocha; self.renderer.set_scheme(Scheme::CatppuccinMocha); self.persist_setting("scheme", "catppuccin-mocha"); self.needs_render = true; }
            Cmd::SchemeTokyoNight => { self.cfg.scheme = Scheme::TokyoNight; self.renderer.set_scheme(Scheme::TokyoNight); self.persist_setting("scheme", "tokyo-night"); self.needs_render = true; }
            Cmd::SchemeMelange => { self.cfg.scheme = Scheme::Melange; self.renderer.set_scheme(Scheme::Melange); self.persist_setting("scheme", "melange"); self.needs_render = true; }
            Cmd::SchemeEverforest => { self.cfg.scheme = Scheme::Everforest; self.renderer.set_scheme(Scheme::Everforest); self.persist_setting("scheme", "everforest"); self.needs_render = true; }
            Cmd::SchemeRosePine => { self.cfg.scheme = Scheme::RosePine; self.renderer.set_scheme(Scheme::RosePine); self.persist_setting("scheme", "rosepine"); self.needs_render = true; }
            Cmd::SchemeRailscasts => { self.cfg.scheme = Scheme::Railscasts; self.renderer.set_scheme(Scheme::Railscasts); self.persist_setting("scheme", "railscasts"); self.needs_render = true; }
            Cmd::SchemeMonokai => { self.cfg.scheme = Scheme::Monokai; self.renderer.set_scheme(Scheme::Monokai); self.persist_setting("scheme", "monokai"); self.needs_render = true; }
            Cmd::SchemeHorizon => { self.cfg.scheme = Scheme::Horizon; self.renderer.set_scheme(Scheme::Horizon); self.persist_setting("scheme", "horizon"); self.needs_render = true; }
            Cmd::SchemeAyu => { self.cfg.scheme = Scheme::Ayu; self.renderer.set_scheme(Scheme::Ayu); self.persist_setting("scheme", "ayu"); self.needs_render = true; }
            Cmd::SchemeTomorrow => { self.cfg.scheme = Scheme::Tomorrow; self.renderer.set_scheme(Scheme::Tomorrow); self.persist_setting("scheme", "tomorrow"); self.needs_render = true; }
            Cmd::SchemeNightfox => { self.cfg.scheme = Scheme::Nightfox; self.renderer.set_scheme(Scheme::Nightfox); self.persist_setting("scheme", "nightfox"); self.needs_render = true; }
            Cmd::SchemeCobalt2 => { self.cfg.scheme = Scheme::Cobalt2; self.renderer.set_scheme(Scheme::Cobalt2); self.persist_setting("scheme", "cobalt2"); self.needs_render = true; }
            Cmd::SchemeSynthwave => { self.cfg.scheme = Scheme::Synthwave; self.renderer.set_scheme(Scheme::Synthwave); self.persist_setting("scheme", "synthwave"); self.needs_render = true; }
            Cmd::SchemeShadesOfPurple => { self.cfg.scheme = Scheme::ShadesOfPurple; self.renderer.set_scheme(Scheme::ShadesOfPurple); self.persist_setting("scheme", "shades-of-purple"); self.needs_render = true; }
            Cmd::SchemeOceanic => { self.cfg.scheme = Scheme::Oceanic; self.renderer.set_scheme(Scheme::Oceanic); self.persist_setting("scheme", "oceanic"); self.needs_render = true; }
            Cmd::SchemePalenight => { self.cfg.scheme = Scheme::Palenight; self.renderer.set_scheme(Scheme::Palenight); self.persist_setting("scheme", "palenight"); self.needs_render = true; }
            Cmd::SchemeNightOwl => { self.cfg.scheme = Scheme::NightOwl; self.renderer.set_scheme(Scheme::NightOwl); self.persist_setting("scheme", "nightowl"); self.needs_render = true; }
            Cmd::SchemeMoonlight => { self.cfg.scheme = Scheme::Moonlight; self.renderer.set_scheme(Scheme::Moonlight); self.persist_setting("scheme", "moonlight"); self.needs_render = true; }
            Cmd::SchemeAndromeda => { self.cfg.scheme = Scheme::Andromeda; self.renderer.set_scheme(Scheme::Andromeda); self.persist_setting("scheme", "andromeda"); self.needs_render = true; }
            Cmd::SchemePoimandres => { self.cfg.scheme = Scheme::Poimandres; self.renderer.set_scheme(Scheme::Poimandres); self.persist_setting("scheme", "poimandres"); self.needs_render = true; }
            Cmd::SchemeVesper => { self.cfg.scheme = Scheme::Vesper; self.renderer.set_scheme(Scheme::Vesper); self.persist_setting("scheme", "vesper"); self.needs_render = true; }
            Cmd::SchemeCyberdream => { self.cfg.scheme = Scheme::Cyberdream; self.renderer.set_scheme(Scheme::Cyberdream); self.persist_setting("scheme", "cyberdream"); self.needs_render = true; }
            Cmd::SchemeBluloco => { self.cfg.scheme = Scheme::Bluloco; self.renderer.set_scheme(Scheme::Bluloco); self.persist_setting("scheme", "bluloco"); self.needs_render = true; }
            Cmd::SchemeWinter => { self.cfg.scheme = Scheme::Winter; self.renderer.set_scheme(Scheme::Winter); self.persist_setting("scheme", "winter-is-coming"); self.needs_render = true; }
            Cmd::SchemeSpaceduck => { self.cfg.scheme = Scheme::Spaceduck; self.renderer.set_scheme(Scheme::Spaceduck); self.persist_setting("scheme", "spaceduck"); self.needs_render = true; }
            Cmd::SchemeLaserwave => { self.cfg.scheme = Scheme::Laserwave; self.renderer.set_scheme(Scheme::Laserwave); self.persist_setting("scheme", "laserwave"); self.needs_render = true; }
            Cmd::SchemeGithub => { self.cfg.scheme = Scheme::Github; self.renderer.set_scheme(Scheme::Github); self.persist_setting("scheme", "github"); self.needs_render = true; }
            Cmd::SchemeMaterial => { self.cfg.scheme = Scheme::Material; self.renderer.set_scheme(Scheme::Material); self.persist_setting("scheme", "material"); self.needs_render = true; }
            Cmd::SchemeVitesse => { self.cfg.scheme = Scheme::Vitesse; self.renderer.set_scheme(Scheme::Vitesse); self.persist_setting("scheme", "vitesse"); self.needs_render = true; }
            Cmd::SchemeSelenized => { self.cfg.scheme = Scheme::Selenized; self.renderer.set_scheme(Scheme::Selenized); self.persist_setting("scheme", "selenized"); self.needs_render = true; }
            Cmd::SchemeModus => { self.cfg.scheme = Scheme::Modus; self.renderer.set_scheme(Scheme::Modus); self.persist_setting("scheme", "modus"); self.needs_render = true; }
            Cmd::SchemeEquinox => { self.cfg.scheme = Scheme::Equinox; self.renderer.set_scheme(Scheme::Equinox); self.persist_setting("scheme", "equinox"); self.needs_render = true; }
            Cmd::UrlHints => self.enter_url_mode(),
            Cmd::SmartSelect => self.extend_selection_keyboard(),
            Cmd::ActionMenu => self.open_action_menu_at_cursor(),
            Cmd::Search => self.enter_search(),
            Cmd::CopyMode => self.enter_copy_mode(),
            Cmd::Copy => self.copy_selection(),
            Cmd::Paste => self.paste_clipboard(),
            Cmd::ZoomIn => self.zoom_font(1.0, false),
            Cmd::ZoomOut => self.zoom_font(-1.0, false),
            Cmd::ZoomReset => self.zoom_font(0.0, true),
            Cmd::Palette => self.open_palette(),
            Cmd::Preferences => self.open_prefs(),
            Cmd::Notifications => self.open_notifications(),
            Cmd::ClearNotifications => self.clear_notifications(),
            Cmd::A11yTree => {
                let text = self.accessibility_tree().to_text();
                self.set_clipboard(text.into_bytes());
                self.set_status("accessibility tree copied".into(), 2500);
            }
            Cmd::Fullscreen => {
                self.is_fullscreen = !self.is_fullscreen;
                self.cfg.fullscreen = self.is_fullscreen;
                if self.is_fullscreen {
                    self.toplevel.set_fullscreen(None);
                } else {
                    self.toplevel.unset_fullscreen();
                }
                self.needs_render = true;
            }
            Cmd::Maximize => {
                self.is_maximized = !self.is_maximized;
                if self.is_maximized {
                    self.toplevel.set_maximized();
                } else {
                    self.toplevel.unset_maximized();
                }
                self.needs_render = true;
            }
            Cmd::Minimize => {
                self.toplevel.set_minimized();
            }
            Cmd::ConfigErrors => {
                let diags = self.cfg.diagnostics.clone();
                if diags.is_empty() {
                    self.set_status("config: no diagnostics".into(), 2500);
                } else {
                    for d in &diags {
                        eprintln!("vesper: config: {}", d);
                    }
                    self.show_error_panel("Config diagnostics", &diags.join("\n"));
                }
            }
            Cmd::ReloadConfig => self.reload_config(),
            Cmd::MergeTab => {
                let len = self.tabs.len();
                if len > 1 {
                    let src = (self.active_tab + 1) % len;
                    self.merge_tab_into_current(src);
                }
            }
            Cmd::PaneMoveTab => {
                if self.tabs.len() < 2 {
                    self.set_status("no other tab".into(), 2000);
                } else {
                    self.open_palette();
                    if let Some(st) = self.palette.as_mut() {
                        st.mode = PaletteMode::MoveToTab;
                    }
                }
            }
            Cmd::PaneToNextTab => self.move_pane_to_tab(1),
            Cmd::PaneToPrevTab => self.move_pane_to_tab(-1),
            Cmd::DetachPane => self.detach_pane(),
            Cmd::DetachTab => self.detach_tab(self.active_tab),
            Cmd::SelectAll => self.select_all(),
            Cmd::ClearScrollback => self.clear_scrollback(),
            Cmd::ResetTerminal => self.reset_terminal(),
            Cmd::PromptPrev => self.jump_prompt(false),
            Cmd::PromptNext => self.jump_prompt(true),
            Cmd::PromptPrevFailed => self.jump_prompt_failed(false),
            Cmd::PromptNextFailed => self.jump_prompt_failed(true),
            Cmd::PromptFirst => self.jump_prompt_edge(false),
            Cmd::PromptLast => self.jump_prompt_edge(true),
            Cmd::PromptCopyCommand => self.prompt_copy_command(),
            Cmd::DetachSession => {
                if self.panes.values().any(|p| p.pty.remote.is_some()) {
                    self.running = false;
                } else {
                    self.set_status("no attached daemon session".into(), 2000);
                }
            }
            Cmd::NewSessionWindow => self.new_session_window(),
            Cmd::ListSessions => self.show_sessions(),
            Cmd::EqualizeSplits => {
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    crate::tree::equalize_node(&mut tab.root);
                }
                self.relayout();
                self.needs_render = true;
                self.set_status("split panes equalized".into(), 1800);
            }
            Cmd::MarkPrev => self.jump_mark(false),
            Cmd::MarkNext => self.jump_mark(true),
            Cmd::MoveTabLeft => self.move_tab_delta(-1),
            Cmd::MoveTabRight => self.move_tab_delta(1),
            Cmd::CopyLine => self.copy_current_line(),
            Cmd::CopyUserVars => {
                let id = self.focus_id();
                let (text, n) = self
                    .panes
                    .get(&id)
                    .map(|p| (p.term.user_vars_text(), p.term.user_vars.len()))
                    .unwrap_or_default();
                if n == 0 {
                    self.set_status("no terminal user variables".into(), 2000);
                } else {
                    self.set_clipboard(text.into_bytes());
                    self.set_status(format!("copied {} user var(s)", n), 2000);
                }
            }
            Cmd::PromptCopyCwd => self.prompt_copy_cwd(),
            Cmd::CloseOtherPanes => self.request_close_other_panes(),
            Cmd::CloseOtherTabs => self.request_close_other_tabs(self.active_tab),
            Cmd::ResizePaneLeft => {
                self.resize_split(Axis::LeftRight, -0.05);
                self.needs_render = true;
            }
            Cmd::ResizePaneRight => {
                self.resize_split(Axis::LeftRight, 0.05);
                self.needs_render = true;
            }
            Cmd::ResizePaneUp => {
                self.resize_split(Axis::TopBottom, -0.05);
                self.needs_render = true;
            }
            Cmd::ResizePaneDown => {
                self.resize_split(Axis::TopBottom, 0.05);
                self.needs_render = true;
            }
            Cmd::SwapPanePrev => self.swap_pane_adjacent(-1),
            Cmd::SwapPaneNext => self.swap_pane_adjacent(1),
            Cmd::LastTab => self.switch_last_tab(),
            Cmd::RenameTab => self.open_tab_rename(self.active_tab),
            Cmd::CloseTab => {
                let idx = self.active_tab;
                if idx < self.tabs.len() {
                    self.request_close_tab(idx);
                }
            }
            Cmd::PickTab => self.open_tab_picker(),
            Cmd::CycleScheme => {
                let next = next_scheme(self.cfg.scheme);
                self.cfg.scheme = next;
                self.renderer.set_scheme(next);
                let name = scheme_name(next);
                self.persist_setting("scheme", name);
                self.set_status(format!("scheme: {}", name), 1800);
                self.needs_render = true;
            }
            Cmd::ToggleTabBar => {
                let next = toggled_tab_bar(self.should_show_tab_bar());
                self.cfg.tab_bar = next;
                let name = match next {
                    crate::config::TabBarPref::Auto => "auto",
                    crate::config::TabBarPref::Always => "always",
                    crate::config::TabBarPref::Never => "never",
                };
                self.persist_setting("tab_bar", name);
                self.relayout();
                self.set_status(format!("tab bar: {}", name), 1800);
                self.needs_render = true;
            }
            Cmd::ToggleDnd => self.toggle_dnd(),
            Cmd::DismissToasts => {
                let n = self.toasts.len();
                self.toasts.clear();
                if n > 0 {
                    self.set_status(format!("dismissed {} toast(s)", n), 1800);
                } else {
                    self.set_status("no active toasts".into(), 1800);
                }
                self.needs_render = true;
            }
            Cmd::ToggleBroadcastInput => {
                self.broadcast_input = !self.broadcast_input;
                let n = self.panes.len();
                let state = if self.broadcast_input { "on" } else { "off" };
                self.set_status(format!("broadcast input {} ({} panes)", state, n), 2000);
                self.needs_render = true;
            }
            Cmd::AttachSession => self.open_session_palette(),
            Cmd::PromptCopyOutput => self.prompt_copy_output(),
            Cmd::PromptPrevOutput => self.jump_prompt_output(false),
            Cmd::PromptNextOutput => self.jump_prompt_output(true),
            Cmd::SearchRegexToggle => {
                self.search_regex = !self.search_regex;
                self.set_status(format!("search regex: {}", if self.search_regex { "on" } else { "off" }), 2000);
                if self.search_mode && !self.search_query.is_empty() {
                    self.search_query_changed();
                }
                self.needs_render = true;
            }
            Cmd::SearchCaseToggle => {
                self.search_case = !self.search_case;
                self.set_status(format!("search case sensitive: {}", if self.search_case { "on" } else { "off" }), 2000);
                if self.search_mode && !self.search_query.is_empty() {
                    self.search_query_changed();
                }
                self.needs_render = true;
            }
            Cmd::SearchWordToggle => {
                self.search_word = !self.search_word;
                self.set_status(format!("search whole word: {}", if self.search_word { "on" } else { "off" }), 2000);
                if self.search_mode && !self.search_query.is_empty() {
                    self.search_query_changed();
                }
                self.needs_render = true;
            }
            Cmd::SearchScopeToggle => {
                self.cfg.search_all = !self.cfg.search_all;
                let scope = if self.cfg.search_all { "all" } else { "pane" };
                self.persist_setting("search_scope", scope);
                self.set_status(format!("search scope: {}", scope), 2000);
                if self.search_mode && !self.search_query.is_empty() {
                    self.search_query_changed();
                }
                self.needs_render = true;
            }
            Cmd::SearchClear => {
                self.search_query.clear();
                self.search_cursor = 0;
                self.search_pos = None;
                self.search_matches = 0;
                self.search_index = 0;
                self.search_results.clear();
                self.search_buf.clear();
                self.search_error = None;
                if self.search_mode {
                    self.search_query_changed();
                }
                self.set_status("search cleared".into(), 1600);
                self.needs_render = true;
            }
            Cmd::Cheatsheet => {
                self.reset_modal();
                self.cheatsheet = true;
                self.cheatsheet_scroll = 0;
                self.needs_render = true;
            }
            Cmd::ExportScrollback => self.export_scrollback(),
            Cmd::Quit => {
                if self.cfg.confirm_close {
                    self.pending_confirm = Some(PendingConfirm::CloseWindow);
                    self.relayout();
                    self.needs_render = true;
                } else {
                    self.running = false;
                }
            }
        }
    }

    fn request_quit(&mut self) {
        if self.cfg.confirm_close {
            if self.pending_confirm.is_none() {
                self.pending_confirm = Some(PendingConfirm::CloseWindow);
                self.relayout();
                self.needs_render = true;
            }
        } else {
            self.running = false;
        }
    }

    fn saved_layout(&self) -> Option<SavedLayout> {
        if self.tabs.is_empty() {
            return None;
        }
        let mut tabs = Vec::with_capacity(self.tabs.len());
        for tab in &self.tabs {
            let mut leaves = Vec::new();
            leaves_of(&tab.root, &mut leaves);
            let mut panes = Vec::with_capacity(leaves.len());
            for id in leaves {
                let p = self.panes.get(&id)?;
                let cwd = p
                    .osc_cwd
                    .clone()
                    .or_else(|| proc_cwd(p.pty.pid))
                    .or_else(|| p.cwd.clone());
                panes.push((id, cwd));
            }
            tabs.push(SavedTab {
                focus: tab.focus,
                zoomed: tab.zoomed,
                cwd: tab.cwd.clone(),
                root: tab.root.clone(),
                panes,
                custom_title: tab.custom_title.clone(),
            });
        }
        Some(SavedLayout { active: self.active_tab.min(self.tabs.len() - 1), tabs })
    }

    fn save_layout(&self) {
        let Some(path) = layout_file_path() else { return };
        let Some(layout) = self.saved_layout() else { return };
        if let Some(dir) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(dir) {
                eprintln!("vesper: save layout: {}: {}", path.display(), e);
                return;
            }
        }
        if let Err(e) = std::fs::write(&path, serialize_layout(&layout)) {
            eprintln!("vesper: save layout: {}: {}", path.display(), e);
        }
    }

    fn export_scrollback(&mut self) {
        let id = self.focus_id();
        let Some(text) = self.panes.get(&id).map(|p| p.term.scrollback_text()) else { return };
        let Some(dir) = state_dir() else {
            self.set_status("export failed: no state directory".into(), 3000);
            return;
        };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.set_status(format!("export failed: {}", e), 3000);
            return;
        }
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let path = dir.join(format!("scrollback-{}.txt", ms));
        match std::fs::write(&path, text) {
            Ok(()) => self.set_status(format!("exported scrollback: {}", path.display()), 5000),
            Err(e) => self.set_status(format!("export failed: {}: {}", path.display(), e), 4000),
        }
    }

    fn reload_config(&mut self) {
        let mut newcfg = Config::load_with(self.cfg.config_override.as_deref(), self.cfg.cwd.as_deref(), self.cfg.command.as_deref());
        let errors = newcfg.blocking_errors();
        if !errors.is_empty() {
            let preview = errors.join("; ");
            eprintln!("vesper: config reload rejected: {}", errors.join("\n  "));
            self.set_status(format!("config error: keeping previous config ({})", preview), 5000);
            self.show_error_panel("Config reload rejected", &errors.join("\n"));
            return;
        }
        newcfg.config_override = self.cfg.config_override.clone();
        newcfg.restore = self.cfg.restore;
        let diags = newcfg.diagnostics.clone();
        let dark = self.renderer.theme.dark;
        match Renderer::new_with_config(&newcfg, dark) {
            Some(mut r) => {
                if let Some(s) = self.force_scale {
                    r.set_px(newcfg.font_px, s);
                } else {
                    r.set_px(newcfg.font_px, self.scale);
                }
                self.renderer = r;
            }
            None => {
                eprintln!("vesper: reload-config: no usable font found; keeping current renderer");
            }
        }
        self.bindings = build_bindings(&newcfg.key_bindings);
        if let Some(rate) = newcfg.key_repeat_rate {
            self.kb.rate = rate;
        }
        if let Some(delay) = newcfg.key_repeat_delay {
            self.kb.delay = delay;
        }
        self.cfg = newcfg;
        self.update_chrome();
        self.rebuild_buffer();
        self.relayout();
        let msg = if diags.is_empty() {
            "config reloaded".to_string()
        } else {
            format!("config reloaded with {} diagnostic(s)", diags.len())
        };
        self.set_status(msg, 3000);
        self.needs_render = true;
    }

    fn write_input_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.broadcast_input {
            for p in self.panes.values_mut() {
                p.queue_write(bytes);
                p.scroll_offset = 0;
                p.selection = None;
            }
        } else if let Some(p) = self.focus_pane_mut() {
            p.queue_write(bytes);
            p.scroll_offset = 0;
            p.selection = None;
        }
    }

    fn handle_key_released(&mut self, evdev: u32) {
        if self.held.as_ref().map(|h| h.evdev == evdev).unwrap_or(false) {
            self.held = None;
        }
        let ev = self.kb.key_event(evdev, false);
        let modes = match self.focus_pane() {
            Some(p) => KeyModes {
                app_cursor: p.term.app_cursor,
                newline_mode: p.term.newline_mode,
                backspace_bs: p.term.backspace_bs,
                kitty_flags: p.term.kitty_flags,
                app_keypad: p.term.app_keypad,
                modify_other_keys: p.term.modify_other_keys,
            },
            None => return,
        };
        if modes.kitty_flags & 2 != 0 {
            let bytes = input::encode_key(&ev, modes);
            if !bytes.is_empty() {
                self.write_input_bytes(&bytes);
                self.needs_render = true;
            }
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
        let inner = self.inner_rect(rect);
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

    fn extend_selection_keyboard(&mut self) {
        let id = self.focus_id();
        let (line, col) = {
            let Some(p) = self.panes.get(&id) else { return };
            let sb = p.term.scrollback.len();
            let (cx, cy) = p.term.cursor();
            (sb + cy, cx)
        };
        self.kbd_sel_level = if self.kbd_sel_level >= 4 { 0 } else { self.kbd_sel_level + 1 };
        let level = self.kbd_sel_level;
        let bounds = if level == 0 {
            None
        } else if let Some(p) = self.panes.get(&id) {
            match level {
                1 => smart::token_at(&p.term, line, col).map(|t| ((t.start_line, t.start_col), (t.end_line, t.end_col))),
                2 => smart::word_range(&p.term, line, col),
                3 => smart::logical_line_bounds(&p.term, line),
                _ => smart::paragraph_bounds(&p.term, line),
            }
        } else {
            None
        };
        if let Some(p) = self.panes.get_mut(&id) {
            p.select_block = false;
            p.selecting = false;
            p.selection = bounds.map(|(a, b)| Selection::ordered(a, b));
        }
        self.needs_render = true;
        if bounds.is_some() {
            self.selection_committed();
        }
    }

    fn open_action_menu_at_cursor(&mut self) {
        let id = self.focus_id();
        let Some(p) = self.panes.get(&id) else { return };
        let (cx, cy) = p.term.cursor();
        let row = (cy + p.scroll_offset).min(p.term.rows().saturating_sub(1));
        let Some(rect) = self.pane_rects.get(&id).copied() else { return };
        let inner = self.inner_rect(rect);
        let cw = self.renderer.cell_w() as f64;
        let chh = self.renderer.cell_h() as f64;
        let px = inner.x as f64 + (cx as f64 + 0.5) * cw;
        let py = inner.y as f64 + (row as f64 + 0.5) * chh;
        self.open_action_menu(id, px, py);
    }

    fn open_action_menu(&mut self, id: u64, px: f64, py: f64) {
        self.exit_url_mode();
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            if tab.focus != id {
                tab.focus = id;
                self.needs_render = true;
            }
        }
        let cell = self.pixel_to_cell(id, px, py);
        let (token, kind) = {
            let Some(p) = self.panes.get(&id) else { return };
            if let Some((line, col)) = cell {
                if let Some(uri) = p.term.link_at(line, col) {
                    let token = uri.to_string();
                    let kind = smart::classify(&token);
                    let mut items = vec![MenuAction::Open, MenuAction::Copy];
                    items.push(MenuAction::Paste);
                    items.push(MenuAction::SelectAll);
                    self.action_menu = Some(ActionMenu { pane: id, x: px, y: py, token, kind, items, selected: 0 });
                    let shown: String = uri.chars().take(80).collect();
                    self.set_status(format!("link target: {}", shown), 5000);
                    self.needs_render = true;
                    return;
                }
            }
            let sel_token = match cell {
                Some((line, col)) => p
                    .selection
                    .filter(|s| s.contains(line, col))
                    .map(|s| p.selected_text(s).trim().to_string())
                    .filter(|s| !s.is_empty()),
                None => None,
            };
            let smart_token = match cell {
                Some((line, col)) => match smart::token_at(&p.term, line, col) {
                    Some(t) if !t.text.trim().is_empty() => Some(t.text),
                    _ => None,
                },
                None => None,
            };
            match sel_token.or(smart_token) {
                Some(token) => { let kind = smart::classify(&token); (token, kind) },
                None => (String::new(), TokenKind::Word),
            }
        };
        let mut items = Vec::new();
        if token.trim().is_empty() {
            items.push(MenuAction::Paste);
            items.push(MenuAction::SelectAll);
            items.push(MenuAction::ClearScrollback);
            items.push(MenuAction::ResetTerminal);
        } else {
            match kind {
                TokenKind::Url | TokenKind::Email => {
                    items.push(MenuAction::Open);
                    items.push(MenuAction::Copy);
                }
                TokenKind::Path | TokenKind::FilePos => {
                    items.push(MenuAction::Open);
                    if editor_available() {
                        items.push(MenuAction::Edit);
                    }
                    items.push(MenuAction::Copy);
                }
                _ => {
                    items.push(MenuAction::Copy);
                    items.push(MenuAction::Insert);
                    items.push(MenuAction::Run);
                }
            }
            items.push(MenuAction::Paste);
            items.push(MenuAction::SelectAll);
        }
        items.push(MenuAction::SplitLr);
        items.push(MenuAction::SplitTb);
        items.push(MenuAction::ToggleZoom);
        items.push(MenuAction::MoveNextTab);
        items.push(MenuAction::DetachPane);
        items.push(MenuAction::ClosePane);
        self.action_menu = Some(ActionMenu { pane: id, x: px, y: py, token, kind, items, selected: 0 });
        self.needs_render = true;
    }

    fn close_action_menu(&mut self) {
        if self.action_menu.take().is_some() {
            self.needs_render = true;
        }
    }

    #[allow(clippy::type_complexity)]
    fn menu_layout(&self, bw: i32, bh: i32) -> Option<(Rect, Vec<(Rect, MenuAction, String)>)> {
        let m = self.action_menu.as_ref()?;
        let labels: Vec<String> = m
            .items
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let mut text = format!("{}. {}", i + 1, m.label(*a));
                if matches!(a, MenuAction::Open) && !m.token.trim().is_empty() {
                    let shown: String = m.token.chars().take(48).collect();
                    text.push_str(&format!("  {}", shown));
                    if m.token.chars().count() > 48 {
                        text.push('…');
                    }
                }
                text
            })
            .collect();
        let (menu, rects) = self.layout_popup(bw, bh, m.x as f32, m.y as f32, &labels, self.px(90));
        let rows = rects.into_iter().zip(m.items.iter().copied().zip(labels)).map(|(r, (a, label))| (r, a, label)).collect();
        Some((menu, rows))
    }

    fn menu_hit(&self, px: f64, py: f64) -> Option<(MenuAction, String, TokenKind, u64)> {
        let m = self.action_menu.as_ref()?;
        let (bw, bh) = self.buf_size();
        let (_menu, rows) = self.menu_layout(bw, bh)?;
        for (r, a, _label) in rows {
            if r.contains(px, py) {
                return Some((a, m.token.clone(), m.kind, m.pane));
            }
        }
        None
    }

    fn draw_action_menu(&mut self, pixels: &mut [u32], bw: usize, bh: usize) {
        let Some((menu, rows)) = self.menu_layout(bw as i32, bh as i32) else { return };
        let full = Rect::new(0, 0, bw as i32, bh as i32);
        let selected = self.action_menu.as_ref().map(|m| m.selected).unwrap_or(0);
        let sel_bg = palette_selected_bg(&self.renderer.theme);
        let accent = self.renderer.theme.accent;
        self.draw_popup_frame(pixels, bw, bh, full, menu);
        for (i, (r, _a, label)) in rows.into_iter().enumerate() {
            if i == selected {
                render::fill_rect_opaque(pixels, bw, bh, full, r, sel_bg);
                render::draw_border(pixels, bw, bh, full, r, accent, self.px(1).max(1));
            } else if r.contains(self.pointer_pos.0, self.pointer_pos.1) {
                render::fill_rect_opaque(pixels, bw, bh, full, r, sel_bg);
            }
            self.draw_popup_text(pixels, bw, bh, r, &label);
        }
    }

    fn run_menu_action(&mut self, action: MenuAction, token: &str, kind: TokenKind, pane: u64) {
        match action {
            MenuAction::Copy => {
                let bytes = token.as_bytes().to_vec();
                self.set_clipboard(bytes.clone());
                self.set_primary(bytes);
            }
            MenuAction::Open => {
                let mut target = smart::open_target(token, kind);
                let cwd = self.pane_cwd(pane);
                if matches!(kind, TokenKind::Path | TokenKind::FilePos) {
                    let expanded = expand_tilde(&target);
                    let p = std::path::Path::new(&expanded);
                    target = if p.is_absolute() {
                        expanded
                    } else if let Some(dir) = &cwd {
                        std::path::Path::new(dir).join(p).to_string_lossy().into_owned()
                    } else {
                        expanded
                    };
                }
                self.open_url(&target, cwd.as_deref());
            }
            MenuAction::Edit => self.open_in_editor(token, pane),
            MenuAction::Insert => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    p.queue_write(token.as_bytes());
                }
            }
            MenuAction::Run => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    p.queue_write(token.as_bytes());
                    p.queue_write(b"\r");
                }
            }
            MenuAction::Paste => self.paste_clipboard(),
            MenuAction::SelectAll => self.select_all(),
            MenuAction::ClearScrollback => self.clear_scrollback(),
            MenuAction::ResetTerminal => self.reset_terminal(),
            MenuAction::SplitLr => {
                if let Some(tab) = self.tabs.get_mut(self.active_tab) { tab.focus = pane; }
                self.split_focused(Axis::LeftRight);
            }
            MenuAction::SplitTb => {
                if let Some(tab) = self.tabs.get_mut(self.active_tab) { tab.focus = pane; }
                self.split_focused(Axis::TopBottom);
            }
            MenuAction::ToggleZoom => {
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    tab.focus = pane;
                    tab.zoomed = !tab.zoomed;
                    self.relayout();
                }
            }
            MenuAction::ClosePane => self.request_close_pane(pane),
            MenuAction::MoveNextTab => {
                if let Some(tab) = self.tabs.get_mut(self.active_tab) { tab.focus = pane; }
                self.move_pane_to_tab(1);
            }
            MenuAction::DetachPane => {
                if let Some(tab) = self.tabs.get_mut(self.active_tab) { tab.focus = pane; }
                self.detach_pane();
            }
        }
        self.needs_render = true;
    }

    fn open_in_editor(&mut self, token: &str, pane: u64) {
        let editor = std::env::var("VISUAL").ok().filter(|s| !s.is_empty())
            .or_else(|| std::env::var("EDITOR").ok().filter(|s| !s.is_empty()));
        let Some(editor) = editor else {
            self.set_status("no editor configured (set $VISUAL or $EDITOR)".into(), 3500);
            return;
        };
        let mut args = split_command_args(&editor);
        if args.is_empty() {
            self.set_status("$VISUAL/$EDITOR is empty".into(), 3500);
            return;
        }
        let (path, line) = match smart::parse_file_pos(token) {
            Some((p, l, _)) => (p, Some(l)),
            None => (token.to_string(), None),
        };
        let expanded = expand_tilde(&path);
        let cwd = self.pane_cwd(pane);
        let resolved = {
            let p = std::path::Path::new(&expanded);
            if p.is_absolute() {
                expanded.clone()
            } else if let Some(dir) = &cwd {
                std::path::Path::new(dir).join(p).to_string_lossy().into_owned()
            } else {
                expanded.clone()
            }
        };
        let prog = args.remove(0);
        let base = std::path::Path::new(&prog)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&prog)
            .to_string();
        let terminal_editor = matches!(
            base.as_str(),
            "vim" | "vi" | "nvim" | "nano" | "pico" | "micro" | "helix" | "hx" | "ed" | "neovim"
        ) || (base == "emacs" && args.iter().any(|a| a == "-nw" || a == "--no-window-system"));
        if terminal_editor {
            // Launch inside a new pane, preserving the pane's OSC 7 working directory.
            let mut parts = vec![shell_quote(&prog)];
            for a in &args {
                parts.push(shell_quote(a));
            }
            let target = if let Some(l) = line {
                if base == "helix" || base == "hx" {
                    format!("{}:{}", resolved, l)
                } else if base == "ed" {
                    resolved.clone()
                } else {
                    parts.push(shell_quote(&format!("+{}", l)));
                    resolved.clone()
                }
            } else {
                resolved.clone()
            };
            parts.push(shell_quote(&target));
            let command = parts.join(" ");
            let fid = self.focus_id();
            let Some(new_id) = self.spawn_pane_with(cwd.as_deref(), Some(&command)) else {
                self.set_status("failed to spawn editor pane".into(), 3500);
                return;
            };
            let axis = if self.auto_split_horizontal { Axis::LeftRight } else { Axis::TopBottom };
            self.auto_split_horizontal = !self.auto_split_horizontal;
            self.split_existing_with(fid, new_id, axis);
            return;
        }
        // GUI editor: inherit stdio for diagnostics rather than forcing /dev/null.
        let mut cmd = Command::new(&prog);
        cmd.args(&args);
        if let Some((p, l, col)) = smart::parse_file_pos(token) {
            let expanded = expand_tilde(&p);
            let abs = {
                let pth = std::path::Path::new(&expanded);
                if pth.is_absolute() {
                    pth.to_path_buf()
                } else if let Some(dir) = &cwd {
                    std::path::Path::new(dir).join(pth)
                } else {
                    pth.to_path_buf()
                }
            };
            let abs_s = abs.to_string_lossy().into_owned();
            let ln = base == "emacs" || base == "emacsclient" || base == "gedit" || base == "kate" || base == "gnome-text-editor" || base == "xed";
            if matches!(base.as_str(), "code" | "code-insiders" | "vscodium" | "codium" | "cursor" | "subl" | "zed" | "zeditor") {
                cmd.arg("--goto");
                match col.filter(|c| *c > 0) {
                    Some(c) => cmd.arg(format!("{}:{}:{}", abs_s, l, c)),
                    None => cmd.arg(format!("{}:{}", abs_s, l)),
                };
            } else if ln {
                cmd.arg(format!("+{}", l));
                cmd.arg(&abs_s);
            } else {
                // Unknown GUI editor: use the widely supported +line form without
                // assuming a +line:col syntax that most editors reject.
                cmd.arg(format!("+{}", l));
                cmd.arg(&abs_s);
            }
        } else {
            cmd.arg(&resolved);
        }
        cmd.stdin(Stdio::inherit()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
        if let Some(dir) = &cwd {
            if std::path::Path::new(dir).is_dir() {
                cmd.current_dir(dir);
            }
        }
        if let Err(e) = cmd.spawn() {
            let msg = format!("cannot launch editor {}: {}", prog, e);
            self.set_status(msg, 3500);
        }
    }

    fn copy_selection(&mut self) {
        let copied = match self.focus_pane() {
            Some(p) => match p.selection {
                Some(sel) => {
                    let text = p.selected_text(sel);
                    if text.is_empty() { Err("selection is empty") } else { Ok(text) }
                }
                None => Err("no selection"),
            },
            None => Err("no focused pane"),
        };
        match copied {
            Ok(text) => {
                let n = text.chars().count();
                self.set_clipboard(text.into_bytes());
                self.set_status(format!("copied {} char{}", n, if n == 1 { "" } else { "s" }), 1800);
            }
            Err(msg) => self.set_status(msg.into(), 1800),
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

    fn deliver_paste(&mut self, text: String) {
        if text.is_empty() {
            self.set_status("clipboard is empty".into(), 1800);
            return;
        }
        if self.focus_pane().is_none() {
            self.set_status("no focused pane".into(), 1800);
            return;
        }
        if let Some(p) = self.focus_pane_mut() {
            p.write_paste(&text);
        }
        self.needs_render = true;
    }

    fn paste_clipboard(&mut self) {
        // If we own the selection, serve it from memory: a Wayland round-trip would
        // deadlock because our own event loop would need to answer the send request.
        if self.source.is_some() {
            let text = String::from_utf8_lossy(&self.clipboard_data).replace('\0', "");
            self.deliver_paste(text);
            return;
        }
        let Some(offer) = self.clipboard_offer.clone() else {
            self.set_status("clipboard is empty".into(), 2000);
            return;
        };
        let Some(mime) = Self::pick_mime(&self.offer_mimes) else {
            self.set_status("clipboard has no text".into(), 2000);
            return;
        };
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            let msg = format!("clipboard paste: {}", io::Error::last_os_error());
            self.set_status(msg, 3000);
            return;
        }
        let rfile = unsafe { File::from_raw_fd(fds[0]) };
        let wfile = unsafe { File::from_raw_fd(fds[1]) };
        offer.receive(mime, wfile.as_fd());
        drop(wfile);
        let _ = self.conn.flush();
        let buf = match read_offer_timeout(&rfile, 500) {
            Ok(b) => b,
            Err(e) => {
                let msg = format!("clipboard paste: {}", e);
                self.set_status(msg, 3000);
                return;
            }
        };
        let text = String::from_utf8_lossy(&buf).replace('\0', "");
        self.deliver_paste(text);
    }

    fn after_pane_feed(&mut self, id: u64) {
        let now = now_ms(self.start);
        let mut title_changed = false;
        let mut cwd_change: Option<String> = None;
        let mut bell = false;
        let mut evicted = 0usize;
        if let Some(p) = self.panes.get_mut(&id) {
            p.drain_replies();
            // Track title changes including transitions to an empty title so
            // clearing a title falls back to cwd basename.
            let t = p.term.title.clone();
            if t != p.title {
                p.title = t;
                title_changed = true;
            }
            if let Some(c) = p.term.cwd.take() {
                p.cwd = Some(c.clone());
                p.osc_cwd = Some(c.clone());
                cwd_change = Some(c);
            }
            if p.term.bell {
                p.term.bell = false;
                bell = true;
            }
            evicted = p.evicted_since;
            p.evicted_since = 0;
            if p.term.sync_output {
                if p.sync_since.is_none() {
                    p.sync_since = Some(now);
                }
            } else {
                p.sync_since = None;
            }
        }
        let (clip_ops, clip_queries, notifs) = if let Some(p) = self.panes.get_mut(&id) {
            (
                std::mem::take(&mut p.term.clipboard_writes),
                std::mem::take(&mut p.term.clipboard_queries),
                std::mem::take(&mut p.term.notifications),
            )
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };
        for (target, bytes) in clip_ops {
            if !self.cfg.osc52_write {
                continue;
            }
            if target == 'p' {
                self.set_primary(bytes);
            } else {
                self.set_clipboard(bytes);
            }
        }
        for target in clip_queries {
            let data = if target == 'p' { &self.primary_data } else { &self.clipboard_data };
            let b64 = crate::term::base64_encode(data);
            let reply = format!("\x1b]52;{};{}\x07", target, b64);
            if let Some(p) = self.panes.get_mut(&id) {
                p.queue_write(reply.as_bytes());
            }
        }
        for (title, body) in notifs {
            if !self.dnd {
                let _ = Command::new("notify-send")
                    .arg("-a").arg("vesper").arg("--").arg(&title).arg(&body)
                    .stdout(Stdio::null()).stderr(Stdio::null())
                    .spawn();
            }
            self.notifications.push(NotificationItem {
                title: title.clone(),
                body: body.clone(),
                pane: id,
            });
            if self.notifications.len() > 100 {
                self.notifications.remove(0);
            }
            if !self.dnd {
                self.push_toast(&title, &body);
            }
        }
        if let Some(c) = cwd_change {
            if let Some(ti) = self.tabs.iter().position(|t| node_contains(&t.root, id)) {
                self.tabs[ti].cwd = Some(c);
            }
            title_changed = true;
        }
        if bell && self.cfg.bell {
            let is_focused = self.focused && id == self.focus_id();
            if is_focused {
                self.bell_flash_at = now + 130;
            } else if let Some(p) = self.panes.get_mut(&id) {
                p.urgency = true;
                title_changed = true;
            }
            self.needs_render = true;
        }
        if evicted > 0 {
            if let Some(pos) = self.search_pos {
                if pos.0 < evicted {
                    self.search_pos = None;
                } else {
                    self.search_pos = Some((pos.0 - evicted, pos.1));
                }
            }
            if self.copy_pos.0 < evicted {
                self.copy_pos = (0, 0);
            } else {
                self.copy_pos.0 -= evicted;
            }
            if self.copy_anchor.0 < evicted {
                self.copy_anchor = (0, 0);
            } else {
                self.copy_anchor.0 -= evicted;
            }
            if self.action_menu.is_some() {
                self.action_menu = None;
            }
            if self.url_mode {
                self.exit_url_mode();
            }
            self.needs_render = true;
        }
        if title_changed || self.panes.contains_key(&id) {
            self.needs_render = true;
        }
    }

    fn collect_exit_statuses(&mut self) {
        let ids: Vec<(u64, i32, bool, bool)> = self
            .panes
            .iter()
            .map(|(id, p)| (*id, p.pty.pid, p.pty.dead, p.exit_status.is_none()))
            .collect();
        for (id, pid, dead, missing) in ids {
            if dead && missing {
                if let Some(code) = pty::take_exit_status(pid) {
                    if let Some(p) = self.panes.get_mut(&id) {
                        p.exit_status = Some(pty::exit_code_from_status(code));
                    }
                }
            }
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
                Err(e) => {
                    if let Some(p) = self.panes.get_mut(&id) {
                        p.pty.dead = true;
                        p.pty_error = Some(format!("pty read: {}", e));
                    }
                    dead = true;
                    break;
                }
            }
        }
        self.after_pane_feed(id);
        if let Some(msg) = self.panes.get_mut(&id).and_then(|p| p.pty_error.take()) {
            self.show_error_panel("PTY error", &msg);
        }
        if dead {
            pty::reap_children();
            self.collect_exit_statuses();
            // Defer pane removal until after the final frame is drawn/committed so
            // short-lived children (-e) don't lose their trailing output.
            if !self.pending_close.contains(&id) {
                self.pending_close.push(id);
            }
        }
    }

    fn cursor_blinks(&self) -> bool {
        self.cfg.cursor_blink
            && self.focus_pane().map(|p| p.term.cursor_blink()).unwrap_or(true)
    }

    fn tick(&mut self) {
        let now = now_ms(self.start);
        let mut proc_changed = false;
        for p in self.panes.values_mut() {
            if now >= p.proc_at {
                p.proc_at = now + 1000;
                let name = fg_proc_name(p.pty.master, p.pty.pid);
                if name != p.proc_name {
                    p.proc_name = name;
                    proc_changed = true;
                }
            }
        }
        if proc_changed {
            self.needs_render = true;
        }
        let blinks = self.cursor_blinks();
        if self.focused && blinks && now >= self.blink_at {
            self.cursor_on = !self.cursor_on;
            self.blink_at = now + 530;
            self.blink_pending = true;
        } else if !blinks && !self.cursor_on {
            self.cursor_on = true;
            self.blink_pending = true;
        }
        // DEC 2026 sync timeout per pane: never freeze a pane forever.
        let mut ended_sync = false;
        for p in self.panes.values_mut() {
            if p.term.sync_output {
                match p.sync_since {
                    None => p.sync_since = Some(now),
                    Some(t) if now.saturating_sub(t) >= 1500 => {
                        p.term.sync_output = false;
                        p.sync_since = None;
                        p.dirty = true;
                        ended_sync = true;
                    }
                    _ => {}
                }
            } else {
                p.sync_since = None;
            }
        }
        if ended_sync {
            self.needs_render = true;
        }
        if let Some((_, until)) = &self.status_msg {
            if now >= *until {
                self.status_msg = None;
                self.needs_render = true;
            }
        }
        if self.hover_hint.is_some()
            && !self.tooltip_shown
            && self.hover_since != 0
            && now >= self.hover_since + 3000
        {
            self.tooltip_shown = true;
            self.needs_render = true;
        }
        if self.bell_flash_at != 0 && now >= self.bell_flash_at {
            self.bell_flash_at = 0;
            self.needs_render = true;
        }
        if let Some(mut h) = self.held.take() {
            if h.next <= now {
                let modes = match self.focus_pane() {
                    Some(p) => KeyModes {
                        app_cursor: p.term.app_cursor,
                        newline_mode: p.term.newline_mode,
                        backspace_bs: p.term.backspace_bs,
                        kitty_flags: p.term.kitty_flags,
                        app_keypad: p.term.app_keypad,
                        modify_other_keys: p.term.modify_other_keys,
                    },
                    None => KeyModes {
                        app_cursor: false,
                        newline_mode: false,
                        backspace_bs: false,
                        kitty_flags: 0,
                        app_keypad: false,
                        modify_other_keys: 0,
                    },
                };
                let bytes = input::encode_key(&h.ev, modes);
                let interval = (1000 / self.kb.rate.max(1) as u64).max(10);
                let mut sent = 0;
                while h.next <= now && sent < 8 {
                    self.write_input_bytes(&bytes);
                    h.next += interval;
                    sent += 1;
                }
                if h.next <= now {
                    h.next = now + interval;
                }
                if sent > 0 {
                    self.needs_render = true;
                    self.cursor_on = true;
                    self.blink_at = now + 530;
                }
            }
            self.held = Some(h);
        }
        if self.pointer_down && self.sel_scroll_dir != 0 && now >= self.sel_scroll_at {
            let id = self.pointer_pane;
            let dir = self.sel_scroll_dir;
            let px = self.pointer_pos.0;
            if self.panes.get(&id).map(|p| p.selecting).unwrap_or(false) {
                if self.selection_autoscroll(id, px, dir) {
                    self.sel_scroll_at = now + 50;
                } else {
                    self.sel_scroll_dir = 0;
                    self.sel_scroll_at = 0;
                }
            } else {
                self.sel_scroll_dir = 0;
                self.sel_scroll_at = 0;
            }
        }
        if self.buffer_trim_at != 0 && now >= self.buffer_trim_at {
            self.buffer_trim_at = 0;
            let mut i = 0;
            while i < self.buffers.len() {
                if !self.buffers[i].busy && self.buffers.len() > 1 {
                    let b = self.buffers.remove(i);
                    b.buffer.destroy();
                } else {
                    i += 1;
                }
            }
        }
        // Idle-only memory trimming.
        if self.idle_trim_at != 0
            && now >= self.idle_trim_at
            && !self.needs_render
            && !self.panes.values().any(|p| p.dirty)
        {
            self.idle_trim_at = 0;
            unsafe {
                libc::malloc_trim(0);
            }
            self.renderer.drop_font_pages();
            if !self.focused {
                self.renderer.trim_caches();
            }
        }
    }

    fn next_deadline(&self) -> Option<u64> {
        let now = now_ms(self.start);
        let mut d: Option<u64> = None;
        if self.focused && self.cursor_blinks() {
            d = Some(self.blink_at);
        }
        for p in self.panes.values() {
            if p.term.sync_output {
                if let Some(t) = p.sync_since {
                    let due = t + 1500;
                    d = Some(d.map(|x| x.min(due)).unwrap_or(due));
                }
            }
            d = Some(d.map(|x| x.min(p.proc_at)).unwrap_or(p.proc_at));
            if let Some(due) = p.term.next_animation_deadline() {
                d = Some(d.map(|x| x.min(due)).unwrap_or(due));
            }
        }
        if let Some((_, until)) = &self.status_msg {
            d = Some(d.map(|x| x.min(*until)).unwrap_or(*until));
        }
        if self.toasts.iter().any(|t| t.until > now) {
            for t in &self.toasts {
                d = Some(d.map(|x| x.min(t.until)).unwrap_or(t.until));
            }
        }
        if self.bell_flash_at != 0 {
            d = Some(d.map(|x| x.min(self.bell_flash_at)).unwrap_or(self.bell_flash_at));
        }
        if self.hover_hint.is_some() && !self.tooltip_shown && self.hover_since != 0 {
            let due = self.hover_since + 3000;
            d = Some(d.map(|x| x.min(due)).unwrap_or(due));
        }
        if self.idle_trim_at != 0 {
            d = Some(d.map(|x| x.min(self.idle_trim_at)).unwrap_or(self.idle_trim_at));
        }
        if let Some(h) = &self.held {
            d = Some(d.map(|x| x.min(h.next)).unwrap_or(h.next));
        }
        if self.pointer_down && self.sel_scroll_dir != 0 {
            d = Some(d.map(|x| x.min(self.sel_scroll_at)).unwrap_or(self.sel_scroll_at));
        }
        if self.buffer_trim_at != 0 {
            d = Some(d.map(|x| x.min(self.buffer_trim_at)).unwrap_or(self.buffer_trim_at));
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
    fn mouse_encode(&self, id: u64, code: u32, col: usize, row: usize, release: bool) -> Option<Vec<u8>> {
        let p = self.panes.get(&id)?;
        let (x, y) = if p.term.mouse_pixels {
            let rect = *self.pane_rects.get(&id)?;
            let inner = self.inner_rect(rect);
            (
                ((self.pointer_pos.0 - inner.x as f64).max(0.0) as usize) + 1,
                ((self.pointer_pos.1 - inner.y as f64).max(0.0) as usize) + 1,
            )
        } else {
            (col, row)
        };
        if p.term.mouse_sgr || p.term.mouse_pixels {
            Some(input::encode_mouse_sgr(code, x, y, release))
        } else if p.term.mouse_urxvt {
            Some(input::encode_mouse_urxvt(code, x, y, release))
        } else if p.term.mouse_utf8 {
            input::encode_mouse_utf8(code, x, y, release)
        } else {
            input::encode_mouse_legacy(code, x, y, release)
        }
    }

    fn mouse_report(&mut self, id: u64, code: u32, release: bool) {
        let Some((col, row)) = self.mouse_cell(id, self.pointer_pos.0, self.pointer_pos.1) else { return };
        let Some(seq) = self.mouse_encode(id, code, col, row, release) else { return };
        if let Some(p) = self.panes.get_mut(&id) {
            p.queue_write(&seq);
        }
    }

    fn release_mouse_grab(&mut self) {
        let Some(pc) = self.mouse_pressed_code.take() else {
            self.mouse_pressed_pane = 0;
            return;
        };
        let id = if self.mouse_pressed_pane != 0 { self.mouse_pressed_pane } else { self.pointer_pane };
        self.mouse_pressed_pane = 0;
        if id != 0 && self.panes.contains_key(&id) {
            let mods = self.mouse_modifiers();
            self.mouse_report(id, pc + mods, true);
        }
        self.last_mouse_cell = None;
        self.needs_render = true;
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
        let Some(seq) = self.mouse_encode(id, code, col, row, false) else { return };
        if let Some(p) = self.panes.get_mut(&id) {
            p.queue_write(&seq);
        }
    }

    fn modal_blocks_wheel(&self) -> bool {
        self.pending_confirm.is_some()
            || self.error_panel.is_some()
            || self.fatal_error.is_some()
            || self.tab_rename.is_some()
            || self.copy_edit.is_some()
            || self.url_mode
            || self.prefs.is_some()
            || self.palette.is_some()
            || self.notifications_state.is_some()
            || self.cheatsheet
            || self.nav_menu.is_some()
            || self.action_menu.is_some()
            || self.tab_menu.is_some()
    }

    fn handle_wheel(&mut self, value: f64) {
        if value == 0.0 {
            return;
        }
        // Accumulate fractional trackpad axis deltas; 10.0 units == one notch.
        const UNIT: f64 = 10.0;
        self.scroll_accum += value;
        let mut dir = 0i32;
        while self.scroll_accum.abs() >= UNIT {
            let s = if self.scroll_accum > 0.0 { 1 } else { -1 };
            self.scroll_accum -= s as f64 * UNIT;
            dir += s;
        }
        if dir == 0 {
            return;
        }
        let wheel = dir as isize;
        if self.palette.is_some() {
            if self.palette.as_ref().and_then(|p| p.edit.as_ref()).is_none() {
                let n = self.palette_entries().len();
                if let Some(st) = self.palette.as_mut() {
                    st.selected = wrap_selection(st.selected, n, wheel);
                }
            }
            self.needs_render = true;
            return;
        }
        if self.prefs.is_some() {
            if self.prefs.as_ref().map(|p| p.edit.is_some() || p.capture.is_some()).unwrap_or(false) {
                return;
            }
            let (_, bh) = self.buf_size();
            let max_rows = self.prefs_max_rows(bh);
            let settings_len = self.prefs.as_ref().map(|p| prefs_settings(p.category).len()).unwrap_or(0);
            if let Some(st) = self.prefs.as_mut() {
                st.selected = clamp_selection(st.selected, settings_len, wheel * 3);
                st.scroll = ensure_scroll(st.selected, st.scroll, max_rows);
                st.focus_ring = true;
            }
            self.needs_render = true;
            return;
        }
        if self.notifications_state.is_some() {
            let n = self.notifications.len();
            if let Some(st) = self.notifications_state.as_mut() {
                st.selected = clamp_selection(st.selected, n, wheel * 3);
            }
            self.needs_render = true;
            return;
        }
        if self.cheatsheet {
            let (_, max_scroll) = self.cheatsheet_scroll_bounds();
            self.cheatsheet_scroll = clamp_selection(self.cheatsheet_scroll, max_scroll + 1, wheel * 3);
            self.needs_render = true;
            return;
        }
        if let Some(m) = self.nav_menu.as_mut() {
            let n = m.items.len();
            m.selected = wrap_selection(m.selected, n, wheel);
            self.needs_render = true;
            return;
        }
        if let Some(m) = self.action_menu.as_mut() {
            let n = m.items.len();
            m.selected = wrap_selection(m.selected, n, wheel);
            self.needs_render = true;
            return;
        }
        if let Some(m) = self.tab_menu.as_mut() {
            let n = m.items.len();
            m.selected = wrap_selection(m.selected, n, wheel);
            self.needs_render = true;
            return;
        }
        if self.modal_blocks_wheel() {
            return;
        }
        let (px, py) = self.pointer_pos;
        let id = self.pane_at(px, py).unwrap_or_else(|| self.focus_id());
        let Some(p) = self.panes.get(&id) else { return };
        let tracking = p.term.mouse_tracking();
        let alt = p.term.alt_active;
        let alternate_scroll = p.term.alternate_scroll;
        let app_cursor = p.term.app_cursor;
        let newline_mode = p.term.newline_mode;
        let backspace_bs = p.term.backspace_bs;
        let kitty_flags = p.term.kitty_flags;
        let shift = self.kb.mod_active("Shift");
        if tracking && !shift {
            let code = (if dir > 0 { 65 } else { 64 }) | self.mouse_modifiers();
            for _ in 0..dir.abs() {
                self.mouse_report(id, code, false);
            }
            self.last_mouse_cell = None;
            return;
        }
        if alt {
            if !alternate_scroll {
                return;
            }
            let keysym = if dir > 0 { KEY_Down } else { KEY_Up };
            let ev = KeyEvent { keysym, base_keysym: keysym, utf8: String::new(), ctrl: false, alt: false, shift: false, release: false };
            let bytes = input::encode_key(&ev, KeyModes { app_cursor, newline_mode, backspace_bs, kitty_flags, app_keypad: false, modify_other_keys: 0 });
            if let Some(p) = self.panes.get_mut(&id) {
                for _ in 0..dir.abs() {
                    p.queue_write(&bytes);
                }
            }
            return;
        }
        self.zoom_pane_scroll(id, -dir * 3);
    }

    fn handle_hwheel(&mut self, value: f64) {
        if value == 0.0 {
            return;
        }
        const UNIT: f64 = 10.0;
        self.hwheel_accum += value;
        let mut dir = 0i32;
        while self.hwheel_accum.abs() >= UNIT {
            let s = if self.hwheel_accum > 0.0 { 1 } else { -1 };
            self.hwheel_accum -= s as f64 * UNIT;
            dir += s;
        }
        if dir == 0 {
            return;
        }
        if self.modal_blocks_wheel() {
            return;
        }
        let (px, py) = self.pointer_pos;
        let id = self.pane_at(px, py).unwrap_or_else(|| self.focus_id());
        let tracking = self.panes.get(&id).map(|p| p.term.mouse_tracking()).unwrap_or(false);
        let shift = self.kb.mod_active("Shift");
        if tracking && !shift {
            let code = (if dir > 0 { 67 } else { 66 }) | self.mouse_modifiers();
            for _ in 0..dir.abs() {
                self.mouse_report(id, code, false);
            }
            self.last_mouse_cell = None;
            return;
        }
        // Local horizontal wheel actions when the app does not grab the mouse
        // (or Shift forces local handling): plain switches tabs, Shift scrolls
        // scrollback like the vertical wheel.
        match hwheel_local_action(shift) {
            HWheelLocal::Tabs => {
                let delta = if dir > 0 { 1 } else { -1 };
                for _ in 0..dir.abs() {
                    self.cycle_tab(delta);
                }
            }
            HWheelLocal::Scroll => {
                self.zoom_pane_scroll(id, -dir * 3);
            }
        }
    }

    fn apply_swipe_gesture(&mut self, dx: f64, dy: f64) {
        let Some(action) = swipe_action(dx, dy) else { return };
        match action {
            SwipeAction::PrevTab => self.cycle_tab(-1),
            SwipeAction::NextTab => self.cycle_tab(1),
            SwipeAction::Scroll(lines) => {
                let id = self.pane_at(self.pointer_pos.0, self.pointer_pos.1).unwrap_or_else(|| self.focus_id());
                self.zoom_pane_scroll(id, lines);
            }
        }
    }

    fn apply_pinch_gesture(&mut self, scale: f64) {
        let delta = pinch_font_delta(scale);
        if delta != 0.0 {
            self.zoom_font(delta, false);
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
        let text = p.selected_text(sel);
        if !text.is_empty() {
            self.set_primary(text.into_bytes());
        }
    }

    fn selection_committed(&mut self) {
        self.update_primary_from_selection();
        if !self.cfg.copy_on_select {
            return;
        }
        let Some(p) = self.focus_pane() else { return };
        let Some(sel) = p.selection else { return };
        if sel.start == sel.end {
            return;
        }
        let text = p.selected_text(sel);
        if !text.is_empty() {
            self.set_clipboard(text.into_bytes());
        }
    }

    fn finish_drop(&mut self) {
        let Some(offer) = self.dnd_offer.take() else { return };
        let mimes = std::mem::take(&mut self.dnd_mimes);
        let mime = if mimes.iter().any(|m| m == "text/uri-list") {
            Some("text/uri-list".to_string())
        } else {
            Self::pick_mime(&mimes)
        };
        let Some(mime) = mime else {
            offer.destroy();
            return;
        };
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            offer.destroy();
            return;
        }
        let rfile = unsafe { File::from_raw_fd(fds[0]) };
        let wfile = unsafe { File::from_raw_fd(fds[1]) };
        offer.receive(mime.clone(), wfile.as_fd());
        drop(wfile);
        let _ = self.conn.flush();
        let data = read_offer_timeout(&rfile, 500).unwrap_or_default();
        let text = String::from_utf8_lossy(&data).into_owned();
        offer.finish();
        offer.destroy();
        let payload = if mime == "text/uri-list" {
            let paths: Vec<String> = text
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .filter_map(uri_to_path)
                .collect();
            if paths.is_empty() {
                return;
            }
            paths.iter().map(|p| shell_quote(p)).collect::<Vec<_>>().join(" ")
        } else {
            text.replace('\0', "")
        };
        if payload.is_empty() {
            return;
        }
        let target = self.pane_at(self.dnd_pos.0, self.dnd_pos.1).unwrap_or_else(|| self.focus_id());
        if let Some(p) = self.panes.get_mut(&target) {
            p.write_paste(&payload);
            self.needs_render = true;
        }
    }

    fn paste_primary(&mut self) {
        if self.primary_source.is_some() {
            let text = String::from_utf8_lossy(&self.primary_data).replace('\0', "");
            self.deliver_paste(text);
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
        let buf = match read_offer_timeout(&rfile, 500) {
            Ok(b) => b,
            Err(e) => {
                let msg = format!("primary paste: {}", e);
                self.set_status(msg, 3000);
                return;
            }
        };
        let text = String::from_utf8_lossy(&buf).replace('\0', "");
        self.deliver_paste(text);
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
        let ctrl_shift = (self.kb.mod_active("Control") || self.kb.mod_active("Ctrl")) && self.kb.mod_active("Shift");
        let split_axis = self.split_drag.as_ref().map(|d| d.axis).or_else(|| {
            if ctrl_shift {
                self.divider_at(px, py).map(|(_, a)| a)
            } else {
                None
            }
        });
        let shape = if self.pane_drag.is_some() {
            Shape::Grabbing
        } else if let Some(ax) = split_axis {
            match ax {
                Axis::LeftRight => Shape::EwResize,
                Axis::TopBottom => Shape::NsResize,
            }
        } else if px < 0.0 || py < 0.0 {
            Shape::Default
        } else if self.prefs.is_some()
            || self.notifications_state.is_some()
            || self.tab_rename.is_some()
            || self.error_panel.is_some()
            || self.fatal_error.is_some()
            || self.pending_confirm.is_some()
            || self.nav_menu.is_some()
            || self.tooltip_text_at(px, py).is_some()
        {
            Shape::Pointer
        } else if self.tab_bar_h > 0 && (py as i32) < self.tab_bar_h {
            let (hits, plus, overflow) = self.tab_layout_full();
            let mut sh = Shape::Default;
            if let Some(btns) = self.window_buttons() {
                for b in btns {
                    if b.contains(px, py) {
                        sh = Shape::Pointer;
                    }
                }
            }
            if let Some(mb) = self.menu_button() {
                if mb.contains(px, py) {
                    sh = Shape::Pointer;
                }
            }
            if let Some(ov) = overflow {
                if ov.contains(px, py) {
                    sh = Shape::Pointer;
                }
            }
            for h in hits {
                if h.close.contains(px, py) || h.tab.contains(px, py) {
                    sh = Shape::Pointer;
                }
            }
            if plus.contains(px, py) {
                sh = Shape::Pointer;
            }
            sh
        } else if let Some(e) = self.edge_hit(px, py) {
            edge_shape(e)
        } else if let Some(id) = self.pane_at(px, py) {
            let tracking = self.panes.get(&id).map(|p| p.term.mouse_tracking()).unwrap_or(false);
            if ctrl_shift {
                Shape::Grab
            } else if tracking && !self.kb.mod_active("Shift") {
                Shape::Default
            } else {
                use crate::term::PointerShape;
                let target = self
                    .panes
                    .get(&id)
                    .map(|p| p.term.pointer_shape)
                    .unwrap_or(PointerShape::Default);
                match target {
                    PointerShape::Default | PointerShape::Text => Shape::Text,
                    PointerShape::Pointer => Shape::Pointer,
                    PointerShape::Crosshair => Shape::Crosshair,
                    PointerShape::Wait => Shape::Wait,
                    PointerShape::Progress => Shape::Progress,
                    PointerShape::Help => Shape::Help,
                    PointerShape::Move => Shape::Move,
                    PointerShape::NotAllowed => Shape::NotAllowed,
                    PointerShape::Grab => Shape::Grab,
                    PointerShape::Grabbing => Shape::Grabbing,
                    PointerShape::VerticalText => Shape::VerticalText,
                    PointerShape::Cell => Shape::Cell,
                    PointerShape::ContextMenu => Shape::ContextMenu,
                    PointerShape::ZoomIn => Shape::ZoomIn,
                    PointerShape::ZoomOut => Shape::ZoomOut,
                    PointerShape::EwResize => Shape::EwResize,
                    PointerShape::NsResize => Shape::NsResize,
                    PointerShape::NwseResize => Shape::NwseResize,
                    PointerShape::NeswResize => Shape::NeswResize,
                    PointerShape::AllScroll => Shape::AllScroll,
                }
            }
        } else {
            Shape::Default
        };
        if self.current_cursor_shape != Some(shape) {
            if let (Some(dev), Some(serial)) = (&self.cursor_dev, self.pointer_focus_serial) {
                dev.set_shape(serial, shape);
                self.current_cursor_shape = Some(shape);
            }
        }
    }

    fn pointer_button(&mut self, button: u32, pressed: bool, serial: u32) {
        self.serial = serial;
        self.sync_clipboard_owner();
        self.sync_primary_owner();
        let (px, py) = self.pointer_pos;
        if !pressed && self.prefs.is_some() {
            self.prefs_drag = None;
            self.pointer_down = false;
            return;
        }
        if pressed {
            if self.error_panel.is_some() || self.fatal_error.is_some() {
                if button == 272 {
                    if let Some((_, copy, close, _fatal, _, _)) = self.error_dialog_layout(self.buf_size().0, self.buf_size().1) {
                        if close.contains(px, py) {
                            self.dismiss_error();
                        } else if copy.contains(px, py) {
                            self.copy_error_text();
                        }
                    }
                }
                return;
            }
            if self.prefs.is_some() {
                if !pressed {
                    self.prefs_drag = None;
                    self.pointer_down = false;
                } else if button == 272 {
                    if let Some(action) = self.prefs_hit(px, py) {
                        if let DialogAction::PrefsSlider(id, frac) = action {
                            self.prefs_drag = Some(id);
                            self.pointer_down = true;
                            self.prefs_slider_apply(id, frac);
                        } else if let DialogAction::PrefsRow(idx) = action {
                            if let Some(st) = self.prefs.as_mut() {
                                st.focus_ring = false;
                            }
                            self.handle_action_dialog(DialogAction::PrefsRow(idx));
                        } else {
                            self.handle_action_dialog(action);
                        }
                    }
                }
                return;
            }
            if self.notifications_state.is_some() {
                if button == 272 {
                    if let Some((_, _header, close_btn, rows)) = self.notifications_layout(self.buf_size().0, self.buf_size().1) {
                        if close_btn.contains(px, py) {
                            self.notifications_state = None;
                        } else if let Some((_r, idx)) = rows.into_iter().find(|(r, _)| r.contains(px, py)) {
                            self.handle_action_dialog(DialogAction::NotifRow(idx));
                        } else {
                            self.notifications_state = None;
                        }
                        self.needs_render = true;
                    }
                }
                return;
            }
            if self.tab_rename.is_some() {
                if button == 272 {
                    if let Some((_panel, _input, ok, cancel)) = self.rename_dialog_layout(self.buf_size().0, self.buf_size().1) {
                        if ok.contains(px, py) {
                            self.handle_action_dialog(DialogAction::RenameAccept);
                        } else if cancel.contains(px, py) {
                            self.tab_rename = None;
                            self.needs_render = true;
                        }
                    }
                }
                return;
            }
            if self.nav_menu.is_some() {
                if button == 272 {
                    if let Some(item) = self.nav_menu_hit(px, py) {
                        self.run_nav_item(item);
                    } else {
                        self.nav_menu = None;
                        self.needs_render = true;
                    }
                } else {
                    self.nav_menu = None;
                    self.needs_render = true;
                }
                return;
            }
            if self.pending_confirm.is_some() {
                if button == 272 {
                    if let Some((_p, yes, no, _msg)) = self.confirm_dialog_layout(self.buf_size().0, self.buf_size().1) {
                        if yes.contains(px, py) {
                            self.handle_action_dialog(DialogAction::ConfirmYes);
                        } else if no.contains(px, py) {
                            self.handle_action_dialog(DialogAction::ConfirmNo);
                        } else {
                            self.pending_confirm = None;
                            self.relayout();
                            self.needs_render = true;
                        }
                    }
                }
                return;
            }
            if self.cheatsheet {
                self.cheatsheet = false;
                self.cheatsheet_scroll = 0;
                self.needs_render = true;
                return;
            }
            if self.palette.is_some() {
                if button == 272 {
                    let editing = self.palette.as_ref().and_then(|p| p.edit.as_ref()).is_some();
                    if editing {
                        let mut handled = false;
                        if let Some((panel, _input, ok, cancel)) = self.palette_edit_buttons(self.buf_size().0, self.buf_size().1) {
                            if ok.contains(px, py) {
                                let (id, buf) = {
                                    let Some(st) = self.palette.as_ref() else { return };
                                    let Some(e) = st.edit.as_ref() else { return };
                                    (e.id, e.buffer.clone())
                                };
                                match self.apply_setting(id, &buf) {
                                    Ok(()) => self.palette = None,
                                    Err(e) => {
                                        if let Some(st) = self.palette.as_mut() {
                                            st.edit_error = Some(e);
                                        }
                                    }
                                }
                                handled = true;
                            } else if cancel.contains(px, py) {
                                if let Some(st) = self.palette.as_mut() {
                                    st.edit = None;
                                    st.edit_error = None;
                                }
                                handled = true;
                            } else if !panel.contains(px, py) {
                                if let Some(st) = self.palette.as_mut() {
                                    st.edit = None;
                                    st.edit_error = None;
                                }
                                handled = true;
                            }
                        }
                        let _ = handled;
                    } else if let Some((row, _r)) = self.palette_row_hit(px, py) {
                        if let Some(st) = self.palette.as_mut() {
                            st.selected = row;
                        }
                        let action = {
                            let Some(st) = self.palette.as_ref() else { return };
                            self.palette_entries().get(st.selected).map(|e| e.action)
                        };
                        self.palette_activate(action);
                    } else {
                        self.palette = None;
                        self.needs_render = true;
                    }
                }
                return;
            }
            if self.search_mode {
                if button == 272 {
                    let mut hit = false;
                    if let Some((panel, _q, buttons, results)) = self.search_panel_layout(self.buf_size().0, self.buf_size().1) {
                        for (r, action, _label, _) in buttons {
                            if r.contains(px, py) {
                                self.handle_action_dialog(action);
                                hit = true;
                                break;
                            }
                        }
                        if !hit {
                            for (r, idx) in results {
                                if r.contains(px, py) {
                                    self.handle_action_dialog(DialogAction::SearchResult(idx));
                                    hit = true;
                                    break;
                                }
                            }
                        }
                        if !hit && !panel.contains(px, py) {
                            self.exit_search();
                        }
                    } else {
                        self.exit_search();
                    }
                }
                return;
            }
            if self.copy_mode {
                if button == 272 {
                    if self.copy_edit.is_some() {
                        if let Some((_p, copy, cancel)) = self.copy_edit_buttons(self.buf_size().0, self.buf_size().1) {
                            if copy.contains(px, py) {
                                self.handle_action_dialog(DialogAction::CopyEditAccept);
                            } else if cancel.contains(px, py) {
                                self.handle_action_dialog(DialogAction::CopyEditCancel);
                            }
                        }
                    } else if let Some((panel, buttons)) = self.copy_toolbar_layout(self.buf_size().0, self.buf_size().1) {
                        let mut hit = false;
                        for (r, action, _label, _) in buttons {
                            if r.contains(px, py) {
                                self.handle_action_dialog(action);
                                hit = true;
                                break;
                            }
                        }
                        if !hit && !panel.contains(px, py) {
                            self.exit_copy_mode();
                        }
                    } else {
                        self.exit_copy_mode();
                    }
                }
                return;
            }
            if self.url_mode {
                self.exit_url_mode();
            }
            if button == 272 {
                if let Some(id) = self.toasts_hit(px, py) {
                    self.toasts.retain(|t| t.id != id);
                    self.needs_render = true;
                    return;
                }
            }
        }
        if pressed {
            if self.tab_menu.is_some() {
                if button == 272 {
                    if let Some((tab, action)) = self.tab_menu_hit(px, py) {
                        self.run_tab_menu_action(tab, action);
                    } else {
                        self.close_tab_menu();
                    }
                } else {
                    self.close_tab_menu();
                }
                return;
            }
            if self.action_menu.is_some() {
                if button == 272 {
                    if let Some((act, token, kind, pane)) = self.menu_hit(px, py) {
                        self.action_menu = None;
                        self.run_menu_action(act, &token, kind, pane);
                    } else {
                        self.close_action_menu();
                    }
                    return;
                } else if button == 273 {
                    self.action_menu = None;
                } else {
                    self.close_action_menu();
                    return;
                }
            }
            if button == 273 {
                if (py as i32) < self.tab_bar_h {
                    if let Some(mb) = self.menu_button() {
                        if mb.contains(px, py) {
                            self.open_main_menu(mb.x as f64, (mb.y + mb.h) as f64);
                            return;
                        }
                    }
                    let (hits, _plus, overflow) = self.tab_layout_full();
                    if let Some(ov) = overflow {
                        if ov.contains(px, py) {
                            self.open_tab_overflow_menu(ov.x as f64, (ov.y + ov.h) as f64);
                            return;
                        }
                    }
                    if let Some(h) = hits.iter().find(|h| h.tab.contains(px, py)) {
                        self.open_tab_menu(h.idx, px, py);
                    } else {
                        self.close_tab_menu();
                    }
                    return;
                }
                let shift = self.kb.mod_active("Shift");
                let tracking = self
                    .pane_at(px, py)
                    .and_then(|id| self.panes.get(&id))
                    .map(|p| p.term.mouse_tracking())
                    .unwrap_or(false);
                if right_click_intercepts(tracking, shift) {
                    if let Some(id) = self.pane_at(px, py) {
                        if (py as i32) >= self.tab_bar_h {
                            self.open_action_menu(id, px, py);
                        }
                    } else {
                        self.close_action_menu();
                    }
                    return;
                }
            }
        }
        if pressed && button == 272 {
            let ctrl_shift = (self.kb.mod_active("Control") || self.kb.mod_active("Ctrl")) && self.kb.mod_active("Shift");
            if ctrl_shift {
                if let Some((path, axis)) = self.divider_at(px, py) {
                    self.split_drag = Some(SplitDrag { path, axis });
                    return;
                }
                if let Some(id) = self.pane_at(px, py) {
                    if (py as i32) >= self.tab_bar_h {
                        self.pane_drag = Some(PaneDrag { src: id, target: None, zone: None });
                        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                            tab.focus = id;
                        }
                        self.needs_render = true;
                        return;
                    }
                }
            }
            if self.tab_bar_h == 0 || (py as i32) >= self.tab_bar_h {
                if let Some(e) = self.edge_hit(px, py) {
                    if let (Some(seat), Some(edge)) = (self.seat.clone(), edge_to_xdg(e)) {
                        self.toplevel.resize(&seat, serial, edge);
                        return;
                    }
                }
            }
        }
        if pressed {
            if self.tab_bar_h > 0 && (py as i32) < self.tab_bar_h {
                // CSD window controls (minimize / maximize / close).
                if let Some(btns) = self.window_buttons() {
                    if btns[0].contains(px, py) {
                        if button == 272 {
                            self.run_command(Cmd::Minimize);
                        }
                        return;
                    }
                    if btns[1].contains(px, py) {
                        if button == 272 {
                            self.run_command(Cmd::Maximize);
                        }
                        return;
                    }
                    if btns[2].contains(px, py) {
                        if button == 272 {
                            self.request_quit();
                        }
                        return;
                    }
                }
                if let Some(mb) = self.menu_button() {
                    if mb.contains(px, py) {
                        if button == 272 || button == 273 {
                            self.open_main_menu(mb.x as f64, (mb.y + mb.h) as f64);
                        }
                        return;
                    }
                }
                let (hits, plus, overflow) = self.tab_layout_full();
                if let Some(ov) = overflow {
                    if ov.contains(px, py) {
                        if button == 272 || button == 273 {
                            self.open_tab_overflow_menu(ov.x as f64, (ov.y + ov.h) as f64);
                        }
                        return;
                    }
                }
                for h in hits {
                    if h.close.contains(px, py) || (button == 274 && h.tab.contains(px, py)) {
                        self.request_close_tab(h.idx);
                        return;
                    }
                    if h.tab.contains(px, py) {
                        if button == 272 {
                            let alt = self.kb.mod_active("Alt") || self.kb.mod_active("Mod1");
                            if alt {
                                if let Some(seat) = self.seat.clone() {
                                    self.toplevel._move(&seat, serial);
                                }
                                return;
                            }
                            if self.active_tab != h.idx {
                                self.select_tab(h.idx);
                                self.cursor_on = true;
                                self.blink_at = now_ms(self.start) + 530;
                            } else {
                                let fid = self.focus_id();
                                self.clear_urgency(fid);
                            }
                            self.tab_drag = Some(TabDrag { src: h.idx, start_x: px, active: false });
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
                // Empty tab strip area: double-click maximizes, drag moves (CSD).
                if button == 272 {
                    let now = Instant::now();
                    let dbl = self.last_title_click.map(|t| now.duration_since(t) < Duration::from_millis(400)).unwrap_or(false);
                    if dbl {
                        self.last_title_click = None;
                        self.run_command(Cmd::Maximize);
                        return;
                    }
                    self.last_title_click = Some(now);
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
            self.clear_urgency(id);
            if let Some(p) = self.panes.get_mut(&id) {
                p.term.sync_output = false;
                p.sync_since = None;
            }
            if button == 272 && pressed && self.scrollbar_hit(id, px, py) {
                self.scrollbar_drag = Some(id);
                self.scrollbar_set_from_y(id, py);
                return;
            }
            let shift = self.kb.mod_active("Shift");
            let alt = self.kb.mod_active("Alt") || self.kb.mod_active("Mod1");
            let ctrl = self.kb.mod_active("Control") || self.kb.mod_active("Ctrl");
            let tracking = self.panes.get(&id).map(|p| p.term.mouse_tracking()).unwrap_or(false);
            if ctrl && !shift && !tracking && button == 272 {
                if let Some((line, col)) = self.pixel_to_cell(id, px, py) {
                    let link_uri = self.panes.get(&id).and_then(|p| p.term.link_at(line, col)).map(|s| s.to_string());
                    if let Some(uri) = link_uri {
                        let cwd = self.pane_cwd(id);
                        self.open_url(&uri, cwd.as_deref());
                        return;
                    }
                    let tok = self.panes.get(&id).and_then(|p| smart::token_at(&p.term, line, col));
                    if let Some(t) = tok {
                        if matches!(t.kind, TokenKind::Url | TokenKind::Path | TokenKind::FilePos | TokenKind::Email) {
                            let mut target = smart::open_target(&t.text, t.kind);
                            let cwd = self.pane_cwd(id);
                            if matches!(t.kind, TokenKind::Path | TokenKind::FilePos) {
                                let expanded = expand_tilde(&target);
                                let p = std::path::Path::new(&expanded);
                                target = if p.is_absolute() {
                                    expanded
                                } else if let Some(dir) = &cwd {
                                    std::path::Path::new(dir).join(p).to_string_lossy().into_owned()
                                } else {
                                    expanded
                                };
                            }
                            self.open_url(&target, cwd.as_deref());
                            return;
                        }
                    }
                }
            }
            if tracking && !shift {
                if let Some(code) = Self::mouse_code_for_button(button) {
                    let mods = self.mouse_modifiers();
                    self.mouse_pressed_code = Some(code);
                    self.mouse_pressed_pane = id;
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
            self.sel_scroll_dir = 0;
            self.sel_scroll_at = 0;
            self.kbd_sel_level = 0;
            let Some((line, col)) = self.pixel_to_cell(id, px, py) else { return };
            self.pointer_pane = id;
            let now = Instant::now();
            let count = match self.last_click {
                Some((t, b, l, c))
                    if b == button && l == line && c == col && now.duration_since(t) < Duration::from_millis(400) =>
                {
                    (self.click_count + 1).min(4)
                }
                _ => 1,
            };
            self.last_click = Some((now, button, line, col));
            self.click_count = count;
            if let Some(p) = self.panes.get_mut(&id) {
                match count {
                    2 => {
                        let range = smart::token_at(&p.term, line, col)
                            .map(|t| ((t.start_line, t.start_col), (t.end_line, t.end_col)))
                            .or_else(|| if alt { smart::word_range(&p.term, line, col) } else { None });
                        if let Some((a, b)) = range {
                            p.selection = Some(Selection::ordered(a, b));
                        }
                        p.selecting = false;
                        p.select_block = false;
                    }
                    3 => {
                        if let Some((a, b)) = smart::logical_line_bounds(&p.term, line) {
                            p.selection = Some(Selection::ordered(a, b));
                        }
                        p.selecting = false;
                        p.select_block = false;
                    }
                    4 => {
                        if let Some((a, b)) = smart::paragraph_bounds(&p.term, line) {
                            p.selection = Some(Selection::ordered(a, b));
                        }
                        p.selecting = false;
                        p.select_block = false;
                    }
                    _ => {
                        let pos = (line, col);
                        p.select_block = alt;
                        p.selection = Some(if alt {
                            Selection::block(pos, pos)
                        } else {
                            Selection::ordered(pos, pos)
                        });
                        p.sel_anchor = pos;
                        p.selecting = true;
                    }
                }
            }
            if count >= 2 {
                self.selection_committed();
            }
            self.needs_render = true;
        } else {
            if button == 272 {
                if self.scrollbar_drag.take().is_some() {
                    self.pointer_down = false;
                    self.needs_render = true;
                    return;
                }
                if let Some(td) = self.tab_drag.take() {
                    if td.active && py > self.tab_bar_h as f64 + self.px(24) as f64 && self.tabs.len() > 1 {
                        self.detach_tab(td.src);
                    }
                    self.needs_render = true;
                    return;
                }
                if self.pane_drag.is_some() {
                    self.finish_pane_drag();
                    self.needs_render = true;
                    return;
                }
                if self.split_drag.take().is_some() {
                    return;
                }
            }
            if self.mouse_pressed_code.is_some() {
                self.release_mouse_grab();
                self.pointer_down = false;
                self.sel_scroll_dir = 0;
                self.sel_scroll_at = 0;
                return;
            }
            if button != 272 {
                return;
            }
            self.pointer_down = false;
            self.sel_scroll_dir = 0;
            self.sel_scroll_at = 0;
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
                self.selection_committed();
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

fn parse_key_token(tok: &str) -> Option<u32> {
    match tok {
        "return" | "enter" => Some(KEY_Return),
        "tab" => Some(KEY_Tab),
        "escape" | "esc" => Some(KEY_Escape),
        "space" => Some(KEY_space),
        "page_up" => Some(KEY_Page_Up),
        "page_down" => Some(KEY_Page_Down),
        "home" => Some(KEY_Home),
        "end" => Some(KEY_End),
        "left" => Some(KEY_Left),
        "right" => Some(KEY_Right),
        "up" => Some(KEY_Up),
        "down" => Some(KEY_Down),
        "backspace" => Some(KEY_BackSpace),
        "insert" | "ins" => Some(KEY_Insert),
        "delete" | "del" => Some(KEY_Delete),
        "print" => Some(KEY_Print),
        "pause" => Some(KEY_Pause),
        "menu" => Some(KEY_Menu),
        "f1" => Some(KEY_F1), "f2" => Some(KEY_F2), "f3" => Some(KEY_F3),
        "f4" => Some(KEY_F4), "f5" => Some(KEY_F5), "f6" => Some(KEY_F6),
        "f7" => Some(KEY_F7), "f8" => Some(KEY_F8), "f9" => Some(KEY_F9),
        "f10" => Some(KEY_F10), "f11" => Some(KEY_F11), "f12" => Some(KEY_F12),
        "kp_0" | "kp_insert" => Some(KEY_KP_0),
        "kp_1" | "kp_end" => Some(KEY_KP_1),
        "kp_2" | "kp_down" => Some(KEY_KP_2),
        "kp_3" | "kp_page_down" => Some(KEY_KP_3),
        "kp_4" | "kp_left" => Some(KEY_KP_4),
        "kp_5" => Some(KEY_KP_5),
        "kp_6" | "kp_right" => Some(KEY_KP_6),
        "kp_7" | "kp_home" => Some(KEY_KP_7),
        "kp_8" | "kp_up" => Some(KEY_KP_8),
        "kp_9" | "kp_page_up" => Some(KEY_KP_9),
        "kp_enter" => Some(KEY_KP_Enter),
        "kp_add" | "kp_plus" => Some(KEY_KP_Add),
        "kp_subtract" | "kp_minus" => Some(KEY_KP_Subtract),
        "kp_multiply" => Some(KEY_KP_Multiply),
        "kp_divide" => Some(KEY_KP_Divide),
        "kp_decimal" | "kp_delete" => Some(KEY_KP_Decimal),
        "minus" | "-" => Some('-' as u32),
        "plus" | "equal" | "=" => Some('=' as u32),
        "comma" | "," => Some(',' as u32),
        "period" | "." => Some('.' as u32),
        "slash" | "/" => Some('/' as u32),
        "backslash" | "\\" => Some('\\' as u32),
        "semicolon" | ";" => Some(';' as u32),
        _ => {
            let mut it = tok.chars();
            let c = it.next()?;
            if it.next().is_some() { return None; }
            Some(c.to_ascii_lowercase() as u32)
        }
    }
}

fn parse_binding(spec: &str, cmd: Cmd) -> Option<Binding> {
    let mut b = Binding { cmd, ctrl: false, alt: false, shift: false, key: 0 };
    let mut got = false;
    for part in spec.split('+') {
        let p = part.trim().to_ascii_lowercase();
        if p.is_empty() { continue; }
        match p.as_str() {
            "ctrl" | "control" => b.ctrl = true,
            "shift" => b.shift = true,
            "alt" | "mod1" => b.alt = true,
            _ => {
                b.key = parse_key_token(&p)?;
                got = true;
            }
        }
    }
    if got {
        b.key = norm_key(b.key, b.shift);
        Some(b)
    } else {
        None
    }
}

fn filter_commands(query: &str) -> Vec<CmdInfo> {
    let q = query.to_lowercase();
    CMD_TABLE
        .iter()
        .copied()
        .filter(|c| q.is_empty() || c.label.to_lowercase().contains(&q) || c.id.contains(&q))
        .collect()
}

fn digit_tab_index(k: u32) -> Option<usize> {
    match k {
        KEY_1 => Some(0), KEY_2 => Some(1), KEY_3 => Some(2), KEY_4 => Some(3),
        KEY_5 => Some(4), KEY_6 => Some(5), KEY_7 => Some(6), KEY_8 => Some(7),
        KEY_9 => Some(8), KEY_KP_1 => Some(0), KEY_KP_2 => Some(1), KEY_KP_3 => Some(2),
        KEY_KP_4 => Some(3), KEY_KP_5 => Some(4), KEY_KP_6 => Some(5), KEY_KP_7 => Some(6),
        KEY_KP_8 => Some(7), KEY_KP_9 => Some(8), _ => None,
    }
}

pub(crate) fn validate_keybinding_entry(id: &str, val: &str) -> Result<(), String> {
    let norm = id.to_ascii_lowercase().replace('_', "-");
    let Some(c) = CMD_TABLE.iter().find(|c| c.id == norm) else {
        return Err(format!("unknown keybinding command `{}`", id));
    };
    if val.is_empty() || val.eq_ignore_ascii_case("none") {
        return Ok(());
    }
    if parse_binding(val, c.cmd).is_none() {
        return Err(format!("invalid keybinding {} = {}", id, val));
    }
    Ok(())
}

pub(crate) fn keybinding_conflict_diagnostics(overrides: &[(String, String)]) -> Vec<String> {
    let mut eff: Vec<(String, String, Binding)> = CMD_TABLE
        .iter()
        .filter(|c| !c.key.is_empty())
        .filter_map(|c| parse_binding(c.key, c.cmd).map(|b| (c.id.to_string(), c.key.to_string(), b)))
        .collect();
    for (id, val) in overrides {
        let norm = id.to_ascii_lowercase().replace('_', "-");
        if let Some(c) = CMD_TABLE.iter().find(|c| c.id == norm) {
            eff.retain(|(_, _, b)| b.cmd != c.cmd);
            if !val.is_empty() && !val.eq_ignore_ascii_case("none") {
                if let Some(b) = parse_binding(val, c.cmd) {
                    eff.push((norm, val.clone(), b));
                }
            }
        }
    }
    let mut out = Vec::new();
    for i in 0..eff.len() {
        for j in (i + 1)..eff.len() {
            let (ida, speca, a) = &eff[i];
            let (idb, specb, b) = &eff[j];
            if a.cmd != b.cmd
                && a.ctrl == b.ctrl
                && a.alt == b.alt
                && a.shift == b.shift
                && a.key == b.key
            {
                out.push(format!(
                    "config: keybinding conflict: `{}` = {} conflicts with `{}` = {}",
                    ida, speca, idb, specb
                ));
            }
        }
    }
    out
}

fn build_bindings(overrides: &[(String, String)]) -> Vec<Binding> {
    let mut out: Vec<Binding> = CMD_TABLE
        .iter()
        .filter(|c| !c.key.is_empty())
        .filter_map(|c| parse_binding(c.key, c.cmd))
        .collect();
    for (id, val) in overrides {
        let norm = id.to_ascii_lowercase().replace('_', "-");
        if let Some(c) = CMD_TABLE.iter().find(|c| c.id == norm) {
            out.retain(|b| b.cmd != c.cmd);
            if !val.is_empty() && !val.eq_ignore_ascii_case("none") {
                match parse_binding(val, c.cmd) {
                    Some(b) => out.push(b),
                    None => eprintln!("vesper: invalid keybinding {} = {}", id, val),
                }
            }
        } else {
            eprintln!("vesper: unknown keybinding command `{}`", id);
        }
    }
    out
}

fn norm_key(ks: u32, shift: bool) -> u32 {
    let mut k = if (0x41..=0x5a).contains(&ks) { ks + 32 } else { ks };
    if shift {
        k = match k {
            0x21 => 0x31, 0x40 => 0x32, 0x23 => 0x33, 0x24 => 0x34, 0x25 => 0x35,
            0x5e => 0x36, 0x26 => 0x37, 0x2a => 0x38, 0x28 => 0x39, 0x29 => 0x30,
            0x5f => 0x2d, 0x2b => 0x3d, 0x7b => 0x5b, 0x7d => 0x5d, 0x3a => 0x3b,
            0x22 => 0x27, 0x3c => 0x2c, 0x3e => 0x2e, 0x3f => 0x2f, 0x7c => 0x5c,
            0x7e => 0x60,
            _ => k,
        };
    }
    k
}

fn key_is_letter(ev: &KeyEvent, ch: char) -> bool {
    let lower = ch.to_ascii_lowercase() as u32;
    let upper = ch.to_ascii_uppercase() as u32;
    let k = ev.keysym;
    let b = ev.base_keysym;
    k == lower || k == upper || b == lower || b == upper
}

/// Physical US-layout character for modal/menu/navigation keys (layout-independent).
fn layout_char(ev: &KeyEvent) -> Option<char> {
    let ks = if ev.base_keysym != 0 { ev.base_keysym } else { ev.keysym };
    if !(0x20..=0x7e).contains(&ks) {
        return None;
    }
    let mut c = ks as u8 as char;
    if ev.shift {
        c = match c {
            'a'..='z' => c.to_ascii_uppercase(),
            '1' => '!', '2' => '@', '3' => '#', '4' => '$', '5' => '%',
            '6' => '^', '7' => '&', '8' => '*', '9' => '(', '0' => ')',
            '-' => '_', '=' => '+', '[' => '{', ']' => '}', '\\' => '|',
            ';' => ':', '\'' => '"', ',' => '<', '.' => '>', '/' => '?', '`' => '~',
            _ => c,
        };
    }
    Some(c)
}

fn menu_choice(ev: &KeyEvent) -> Option<usize> {
    layout_char(ev)
        .and_then(|c| c.to_digit(10))
        .and_then(|d| if d >= 1 { Some(d as usize - 1) } else { None })
}

fn binding_matches(b: &Binding, ev: &KeyEvent) -> bool {
    if ev.ctrl != b.ctrl || ev.alt != b.alt || ev.shift != b.shift {
        return false;
    }
    norm_key(ev.keysym, ev.shift) == b.key
        || (ev.base_keysym != 0 && norm_key(ev.base_keysym, ev.shift) == b.key)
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

#[allow(clippy::too_many_arguments)]
pub fn run_with(
    cli_config: Option<&str>,
    cli_cwd: Option<&str>,
    cli_command: Option<&str>,
    geometry: Option<(i32, i32)>,
    fullscreen: bool,
    title: Option<&str>,
    app_id: Option<&str>,
    restore: bool,
    session: Option<&str>,
) -> io::Result<()> {
    let activation_token = std::env::var("XDG_ACTIVATION_TOKEN").ok().filter(|s| !s.is_empty());
    std::env::remove_var("XDG_ACTIVATION_TOKEN");
    let mut cfg = Config::load_with(cli_config, cli_cwd, cli_command);
    let errors = cfg.blocking_errors();
    if !errors.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("configuration errors:\n  {}", errors.join("\n  ")),
        ));
    }
    if let Some((w, h)) = geometry {
        cfg.init_w = w.clamp(200, 16384);
        cfg.init_h = h.clamp(100, 16384);
    }
    if fullscreen {
        cfg.fullscreen = true;
    }
    if let Some(t) = title {
        cfg.title = Some(t.to_string());
    }
    if let Some(a) = app_id {
        cfg.app_id = Some(a.to_string());
    }
    if restore {
        cfg.restore = true;
    }
    if let Some(s) = session {
        cfg.session = Some(s.to_string());
    }
    run_window(cfg, None, activation_token)
}

fn run_window(cfg: Config, initial: Option<DetachedWindow>, activation_token: Option<String>) -> io::Result<()> {
    let bindings = build_bindings(&cfg.key_bindings);
    let mut portal = None;
    let mut follow_system = false;
    let mut system_scheme = ColorScheme::Dark;
    let start_dark = match cfg.theme {
        ThemePref::Dark => true,
        ThemePref::Light => false,
        ThemePref::Auto => match syscolor::Portal::connect() {
            Ok((p, scheme)) => {
                portal = Some(p);
                follow_system = true;
                if let Some(s) = scheme {
                    system_scheme = s;
                }
                !matches!(scheme, Some(ColorScheme::Light))
            }
            Err(_) => true,
        },
    };
    let mut renderer = Renderer::new_with_config(&cfg, start_dark)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no usable monospace font found"))?;
    let init_scale = cfg.force_scale.unwrap_or(1.0);
    if (init_scale - 1.0).abs() > 0.001 {
        renderer.set_px(cfg.font_px, init_scale);
    }

    let conn = Connection::connect_to_env().map_err(|e| io::Error::other(format!("wayland connect: {}", e)))?;
    let (globals, mut event_queue) = registry_queue_init::<App>(&conn)
        .map_err(|e| io::Error::other(format!("wayland registry: {}", e)))?;
    let qh: QueueHandle<App> = event_queue.handle();

    let compositor: wl_compositor::WlCompositor = globals
        .bind(&qh, 1..=6, ())
        .map_err(|e| io::Error::other(format!("wl_compositor: {}", e)))?;
    let shm: wl_shm::WlShm = globals
        .bind(&qh, 1..=2, ())
        .map_err(|e| io::Error::other(format!("wl_shm: {}", e)))?;
    let wm_base: xdg_wm_base::XdgWmBase = globals
        .bind(&qh, 1..=6, ())
        .map_err(|e| io::Error::other(format!("xdg_wm_base: {}", e)))?;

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
    let activation: Option<xdg_activation_v1::XdgActivationV1> = globals.bind(&qh, 1..=1, ()).ok();
    let viewporter: Option<wp_viewporter::WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
    let frac_mgr: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    let cursor_mgr: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1> = globals.bind(&qh, 1..=2, ()).ok();
    let pointer_gestures: Option<zwp_pointer_gestures_v1::ZwpPointerGesturesV1> = globals.bind(&qh, 1..=3, ()).ok();
    let ime_mgr: Option<zwp_text_input_manager_v3::ZwpTextInputManagerV3> = globals.bind(&qh, 1..=1, ()).ok();
    let text_input = match (&ime_mgr, &seat) {
        (Some(m), Some(s)) => Some(m.get_text_input(s, &qh, ())),
        _ => None,
    };
    let psdm: Option<zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    let bg_mgr: Option<ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1> =
        globals.bind(&qh, 1..=1, ()).ok();
    let primary_device = match (&psdm, &seat) {
        (Some(m), Some(s)) => Some(m.get_device(s, &qh, ())),
        _ => None,
    };
    let mut outputs: Vec<wl_output::WlOutput> = Vec::new();
    let mut output_names: HashMap<u32, ObjectId> = HashMap::new();
    for g in globals_list.iter().filter(|g| g.interface == "wl_output") {
        let o = globals.registry().bind::<wl_output::WlOutput, _, _>(g.name, g.version.min(4), &qh, ());
        output_names.insert(g.name, o.id());
        outputs.push(o);
    }
    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_title(cfg.title.clone().unwrap_or_else(|| "vesper".into()));
    toplevel.set_app_id(cfg.app_id.clone().unwrap_or_else(|| "vesper".into()));
    toplevel.set_min_size(200, 100);
    if cfg.fullscreen {
        toplevel.set_fullscreen(None);
    }
    let decoration = deco_mgr.as_ref().map(|m| {
        let d = m.get_toplevel_decoration(&toplevel, &qh, ());
        d.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        d
    });
    let viewport = viewporter.as_ref().map(|v| v.get_viewport(&surface, &qh, ()));
    let bg_effect = bg_mgr.as_ref().map(|m| m.get_background_effect(&surface, &qh, ()));
    let frac_scale_obj = frac_mgr.as_ref().map(|m| m.get_fractional_scale(&surface, &qh, ()));
    let use_viewport_scale = frac_scale_obj.is_some() && viewport.is_some();
    let viewport = if use_viewport_scale { viewport } else { None };
    if let Some(vp) = &viewport {
        vp.set_destination(cfg.init_w, cfg.init_h);
    }
    surface.commit();

    // Fractional scale requires wp_viewport; without it fall back to an integer
    // scale so the buffer scale never contradicts the surface size.
    let init_scale = if use_viewport_scale {
        init_scale
    } else {
        let rounded = init_scale.round().clamp(1.0, 4.0);
        if (rounded - init_scale).abs() > 0.001 {
            eprintln!(
                "vesper: scale {} requires wp_viewporter (unavailable); using integer scale {}",
                init_scale, rounded
            );
        }
        rounded
    };
    renderer.set_px(cfg.font_px, init_scale);

    let (cw, ch) = (renderer.cell_w(), renderer.cell_h());
    let base_tab_h = (ch as i32 + (8.0 * init_scale).round() as i32).max((20.0 * init_scale).round() as i32);
    let init_pad = (cfg.padding as f32 * init_scale).round() as i32;
    let mut panes;
    let tabs;
    let next_pane_id;
    let active_tab;
    if let Some(d) = initial {
        panes = d.panes;
        tabs = d.tabs;
        next_pane_id = d.next_pane_id;
        active_tab = 0;
    } else {
        let cols = (((cfg.init_w as f32 * init_scale).round() as i32 - 2 * init_pad).max(1) as usize / cw.max(1)).max(1);
        let rows = ((((cfg.init_h as f32 * init_scale).round() as i32 - base_tab_h - 2 * init_pad).max(1) as usize) / ch.max(1)).max(1);
        let initial_cwd = cfg.cwd.clone().or_else(|| std::env::var("HOME").ok().filter(|s| !s.is_empty()));
        let mut restored = None;
        if cfg.restore && cfg.session.is_none() {
            if let Some(path) = layout_file_path() {
                match std::fs::read_to_string(&path) {
                    Ok(text) => match parse_layout(&text) {
                        Some(layout) => restored = Some(layout),
                        None => eprintln!("vesper: ignoring invalid layout {}", path.display()),
                    },
                    Err(e) if e.kind() != io::ErrorKind::NotFound => {
                        eprintln!("vesper: read layout {}: {}", path.display(), e);
                    }
                    Err(_) => {}
                }
            }
        }
        if let Some(saved) = restored {
            let active = saved.active;
            if let Some((p, t, next)) = spawn_restored_layout(
                &cfg,
                &saved,
                cols,
                rows,
                cw as u16,
                ch as u16,
                initial_cwd.as_deref(),
                renderer.theme.fg,
                renderer.theme.bg,
            ) {
                panes = p;
                tabs = t;
                next_pane_id = next;
                active_tab = active;
            } else {
                let mut first = Pane::new(cols, rows, cw as u16, ch as u16, &cfg, initial_cwd.as_deref(), cfg.command.as_deref(), cfg.session.as_deref())?;
                first.term.set_theme_colors(renderer.theme.fg, renderer.theme.bg);
                panes = HashMap::new();
                panes.insert(1u64, first);
                tabs = vec![Tab { root: Node::Leaf(1), focus: 1, cwd: initial_cwd, zoomed: false, custom_title: None }];
                next_pane_id = 2u64;
                active_tab = 0;
            }
        } else {
            let mut first = Pane::new(cols, rows, cw as u16, ch as u16, &cfg, initial_cwd.as_deref(), cfg.command.as_deref(), cfg.session.as_deref())?;
            first.term.set_theme_colors(renderer.theme.fg, renderer.theme.bg);
            panes = HashMap::new();
            panes.insert(1u64, first);
            tabs = vec![Tab { root: Node::Leaf(1), focus: 1, cwd: initial_cwd, zoomed: false, custom_title: None }];
            next_pane_id = 2u64;
            active_tab = 0;
        }
    }

    pty::install_sigchld();
    let timerfd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC) };
    if timerfd < 0 {
        return Err(io::Error::last_os_error());
    }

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
        buffers: Vec::new(),
        next_buffer_id: 1,
        last_committed: None,
        row_hashes: Vec::new(),
        needs_render: true,
        blink_pending: false,
        pane_sigs: HashMap::new(),
        sigs_scratch: HashMap::new(),
        changed_buf: HashMap::new(),
        rects_buf: Vec::new(),
        synced_buf: Vec::new(),
        frame_clean: false,
        running: true,
        seat,
        keyboard: None,
        pointer: None,
        kb: Keyboard::new(),
        focused: false,
        pointer_pos: (0.0, 0.0),
        pointer_down: false,
        pointer_pane: 0,
        mouse_pressed_pane: 0,
        serial: 0,
        last_click: None,
        click_count: 0,
        last_title_click: None,
        scrollbar_drag: None,
        dnd_offer: None,
        dnd_mimes: Vec::new(),
        dnd_pos: (-1.0, -1.0),
        offer_mimes_map: HashMap::new(),
        output_transforms: HashMap::new(),
        current_output_transform: wl_output::Transform::Normal,
        reported_focus: None,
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
        _bg_mgr: bg_mgr,
        _bg_effect: bg_effect,
        force_scale: cfg.force_scale,
        use_viewport_scale,
        viewport,
        outputs,
        output_names,
        output_scale: 1,
        output_scales: HashMap::new(),
        entered_outputs: Vec::new(),
        cursor_mgr,
        cursor_dev: None,
        pointer_focus_serial: None,
        current_cursor_shape: None,
        mouse_pressed_code: None,
        last_mouse_cell: None,
        timerfd,
        start,
        blink_at: 530,
        cursor_on: true,
        held: None,
        sel_scroll_dir: 0,
        sel_scroll_at: 0,
        url_mode: false,
        url_targets: Vec::new(),
        hover_link: None,
        action_menu: None,
        tab_menu: None,
        kbd_sel_level: 0,
        split_drag: None,
        pane_drag: None,
        auto_split_horizontal: true,
        tab_drag: None,
        bindings,
        palette: None,
        cheatsheet: false,
        cheatsheet_scroll: 0,
        search_mode: false,
        search_query: String::new(),
        search_cursor: 0,
        search_case: false,
        search_word: false,
        search_regex: false,
        search_pos: None,
        search_matches: 0,
        search_index: 0,
        search_last: String::new(),
        search_results: Vec::new(),
        search_buf: Vec::new(),
        search_last_pos: (0, 0),
        search_history: Vec::new(),
        search_history_idx: None,
        search_error: None,
        copy_mode: false,
        copy_pos: (0, 0),
        copy_anchor: (0, 0),
        copy_block: false,
        copy_linewise: false,
        copy_edit: None,
        pending_confirm: None,
        prefs: None,
        prefs_drag: None,
        notifications: Vec::new(),
        notifications_state: None,
        toasts: Vec::new(),
        next_toast_id: 1,
        nav_menu: None,
        tab_rename: None,
        error_panel: None,
        hover_hint: None,
        hover_since: 0,
        tooltip_shown: false,
        tooltip_at: (0.0, 0.0),
        recent_commands: Vec::new(),
        broadcast_input: false,
        dnd: false,
        status_msg: None,
        bell_flash_at: 0,
        pending_close: Vec::new(),
        fatal_error: None,
        a11y_last_focus: String::new(),
        had_user_input: false,
        is_fullscreen: cfg.fullscreen,
        is_maximized: false,
        renderer,
        panes,
        tabs,
        active_tab,
        last_tab: None,
        next_pane_id,
        pane_rects: HashMap::new(),
        tab_bar_h: base_tab_h,
        base_tab_h,
        last_title: String::new(),
        cfg,
        portal,
        follow_system,
        system_scheme,
        activation,
        activation_token: None,
        pending_activation: activation_token,
        activation_requested: false,
        launch_token_obj: None,
        launch_token_value: None,
        buffer_trim_at: 0,
        idle_trim_at: 0,
        scroll_accum: 0.0,
        hwheel_accum: 0.0,
        text_input,
        ime_preedit: String::new(),
        ime_rect: None,
        pointer_gestures,
        gesture_swipe: None,
        gesture_pinch: None,
        gesture_swipe_dx: 0.0,
        gesture_swipe_dy: 0.0,
        gesture_pinch_scale: 1.0,
    };
    if let Some(name) = app.panes.values().find_map(|p| p.pty.remote.as_ref().map(|r| r.name.clone())) {
        let attached = format!("attached session {} (close window or detach-session to detach)", name);
        let msg = match startup_diagnostic_status(app.cfg.diagnostics.len()) {
            Some(diag) => format!("{} · {}", attached, diag),
            None => attached,
        };
        app.set_status(msg, 6000);
    } else if let Some(diag) = startup_diagnostic_status(app.cfg.diagnostics.len()) {
        app.set_status(diag, 6000);
    }

    loop {
        if pty::exit_requested() {
            app.running = false;
        }
        if let Some(d) = app.next_deadline() {
            if now_ms(app.start) >= d {
                app.tick();
            }
        }
        event_queue
            .dispatch_pending(&mut app)
            .map_err(|e| io::Error::other(format!("wayland dispatch: {:?}", e)))?;

        app.pump_portal();
        app.sync_focus_report();
        app.update_ime_cursor_rect();
        app.sync_clipboard_owner();
        app.sync_primary_owner();
        let mut pty_errs: Vec<String> = Vec::new();
        for p in app.panes.values_mut() {
            p.flush_out();
            if let Some(msg) = p.pty_error.take() {
                pty_errs.push(msg);
            }
        }
        if let Some(msg) = pty_errs.pop() {
            app.show_error_panel("PTY error", &msg);
        }
        let dead_ids: Vec<u64> = app
            .panes
            .iter()
            .filter(|(_, p)| p.pty.dead)
            .map(|(id, _)| *id)
            .collect();
        for id in dead_ids {
            app.read_pane(id);
        }
        let anim_now = now_ms(app.start);
        for p in app.panes.values_mut() {
            if p.term.tick_animations(anim_now) {
                p.dirty = true;
            }
        }
        if app.cfg.screen_reader && (app.needs_render || app.blink_pending || app.panes.values().any(|p| p.dirty)) {
            app.sync_accessibility();
        }
        if app.needs_render || app.blink_pending || app.panes.values().any(|p| p.dirty) {
            app.draw();
            for p in app.panes.values_mut() {
                p.dirty = false;
            }
        }
        pty::reap_children();
        app.collect_exit_statuses();
        // Close panes only after their final frame has been drawn and queued.
        let closing: Vec<u64> = std::mem::take(&mut app.pending_close);
        for id in closing {
            app.close_pane(id);
        }
        event_queue
            .flush()
            .map_err(|e| io::Error::other(format!("wayland flush: {:?}", e)))?;
        if !app.running {
            break;
        }

        let guard = match event_queue.prepare_read() {
            Some(g) => g,
            None => continue,
        };
        let wl_fd = guard.connection_fd().as_raw_fd();
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(3 + app.panes.len());
        fds.push(libc::pollfd { fd: wl_fd, events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: app.timerfd, events: libc::POLLIN, revents: 0 });
        let portal_idx = app.portal.as_ref().map(|p| {
            let idx = fds.len();
            fds.push(libc::pollfd { fd: p.fd(), events: libc::POLLIN, revents: 0 });
            idx
        });
        let pane_base = fds.len();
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
            Some(d) => d.saturating_sub(now).clamp(1, 60000) as i32,
            None => -1,
        };
        if timeout >= 0 {
            arm_timer(app.timerfd, timeout as u64);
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
            let mut ticked = false;
            if fds[1].revents & libc::POLLIN != 0 {
                let mut b = [0u8; 8];
                unsafe {
                    libc::read(app.timerfd, b.as_mut_ptr() as *mut _, 8);
                }
                app.tick();
                ticked = true;
            }
            if !ticked {
                if let Some(d) = app.next_deadline() {
                    if now_ms(app.start) >= d {
                        app.tick();
                    }
                }
            }
            if let Some(idx) = portal_idx {
                if fds[idx].revents != 0 {
                    app.pump_portal();
                }
            }
            for (i, id) in ids.iter().enumerate() {
                let re = fds.get(pane_base + i).map(|f| f.revents).unwrap_or(0);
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

        // Reap children: keep draining the PTY until EOF/EIO so short-lived
        // commands don't lose buffered output.
        let _ = pty::reap_children();
    }
    if app.cfg.restore && app.fatal_error.is_none() {
        app.save_layout();
    }
    for p in app.panes.values_mut() {
        p.pty.terminate();
    }
    pty::reap_children();
    disarm_timer(app.timerfd);
    unsafe {
        libc::close(app.timerfd);
    }
    if let Some(err) = app.fatal_error.take() {
        return Err(io::Error::other(err));
    }
    Ok(())
}

// ---- Dispatch implementations ----

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(state: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _data: &GlobalListContents, _conn: &Connection, qh: &QueueHandle<Self>) {
        match event {
            wl_registry::Event::Global { name, interface, version } => {
                if interface == "wl_output" {
                    let o = registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, ());
                    state.output_names.insert(name, o.id());
                    state.outputs.push(o);
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(id) = state.output_names.remove(&name) {
                    if let Some(pos) = state.outputs.iter().position(|o| o.id() == id) {
                        let o = state.outputs.remove(pos);
                        o.release();
                    }
                    state.output_scales.remove(&id);
                    state.entered_outputs.retain(|x| *x != id);
                    state.output_scale = state.output_scales.values().copied().max().unwrap_or(1);
                    state.update_scale_from_outputs();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for App {
    fn event(state: &mut Self, _surface: &wl_surface::WlSurface, event: wl_surface::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            wl_surface::Event::Enter { output } => {
                let id = output.id();
                state.entered_outputs.retain(|x| *x != id);
                state.entered_outputs.push(id);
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
    fn event(state: &mut Self, output: &wl_output::WlOutput, event: wl_output::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            wl_output::Event::Scale { factor } => {
                let factor = factor.max(1);
                state.output_scales.insert(output.id(), factor);
                state.output_scale = state.output_scales.values().copied().max().unwrap_or(factor);
                state.update_scale_from_outputs();
            }
            wl_output::Event::Geometry { transform: WEnum::Value(t), .. } => {
                state.output_transforms.insert(output.id(), t);
                state.update_output_transform();
            }
            _ => {}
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
            zwp_primary_selection_source_v1::Event::Cancelled
                if state.primary_source.as_ref().map(|s| s.id() == src.id()).unwrap_or(false) => {
                    if let Some(s) = state.primary_source.take() {
                        s.destroy();
                    }
                }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for App {
    fn event(state: &mut Self, buffer: &wl_buffer::WlBuffer, event: wl_buffer::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = event {
            if let Some(i) = state.buffers.iter().position(|b| b.buffer.id() == buffer.id()) {
                if state.buffers[i].retired {
                    let b = state.buffers.remove(i);
                    b.buffer.destroy();
                } else {
                    state.buffers[i].busy = false;
                }
            }
        }
    }
}

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore xdg_activation_v1::XdgActivationV1);

impl Dispatch<xdg_activation_token_v1::XdgActivationTokenV1, ()> for App {
    fn event(state: &mut Self, tok: &xdg_activation_token_v1::XdgActivationTokenV1, event: xdg_activation_token_v1::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            if state.launch_token_obj.as_ref().map(|t| t.id() == tok.id()).unwrap_or(false) {
                state.launch_token_value = Some(token);
                state.launch_token_obj = None;
                tok.destroy();
                return;
            }
            if let Some(act) = &state.activation {
                act.activate(token, &state.surface);
            }
            if let Some(t) = state.activation_token.take() {
                t.destroy();
            }
            state.needs_render = true;
        }
    }
}
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_region::WlRegion);
delegate_noop!(App: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(App: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(App: ignore wp_viewporter::WpViewporter);
delegate_noop!(App: ignore wp_viewport::WpViewport);
delegate_noop!(App: ignore zwp_text_input_manager_v3::ZwpTextInputManagerV3);
delegate_noop!(App: ignore zwp_pointer_gestures_v1::ZwpPointerGesturesV1);

impl Dispatch<zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1, ()> for App {
    fn event(state: &mut Self, _swipe: &zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1, event: zwp_pointer_gesture_swipe_v1::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            zwp_pointer_gesture_swipe_v1::Event::Begin { .. } => {
                state.gesture_swipe_dx = 0.0;
                state.gesture_swipe_dy = 0.0;
            }
            zwp_pointer_gesture_swipe_v1::Event::Update { dx, dy, .. } => {
                state.gesture_swipe_dx += dx;
                state.gesture_swipe_dy += dy;
            }
            zwp_pointer_gesture_swipe_v1::Event::End { cancelled, .. } => {
                if cancelled == 0 {
                    state.apply_swipe_gesture(state.gesture_swipe_dx, state.gesture_swipe_dy);
                }
                state.gesture_swipe_dx = 0.0;
                state.gesture_swipe_dy = 0.0;
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1, ()> for App {
    fn event(state: &mut Self, _pinch: &zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1, event: zwp_pointer_gesture_pinch_v1::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            zwp_pointer_gesture_pinch_v1::Event::Begin { .. } => {
                state.gesture_pinch_scale = 1.0;
            }
            zwp_pointer_gesture_pinch_v1::Event::Update { scale, .. } => {
                state.gesture_pinch_scale = scale;
            }
            zwp_pointer_gesture_pinch_v1::Event::End { cancelled, .. } => {
                if cancelled == 0 {
                    let scale = state.gesture_pinch_scale;
                    state.apply_pinch_gesture(scale);
                }
                state.gesture_pinch_scale = 1.0;
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_text_input_v3::ZwpTextInputV3, ()> for App {
    fn event(state: &mut Self, ti: &zwp_text_input_v3::ZwpTextInputV3, event: zwp_text_input_v3::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            zwp_text_input_v3::Event::Enter { .. } => {
                if let Some((x, y, w, h)) = state.ime_rect {
                    ti.set_cursor_rectangle(x, y, w, h);
                }
                ti.enable();
                ti.commit();
            }
            zwp_text_input_v3::Event::Leave { .. } => {
                ti.disable();
                ti.commit();
                let had = !state.ime_preedit.is_empty();
                state.ime_preedit.clear();
                if had {
                    state.relayout();
                }
                state.needs_render = true;
            }
            zwp_text_input_v3::Event::PreeditString { text, .. } => {
                let had = !state.ime_preedit.is_empty();
                state.ime_preedit = text.unwrap_or_default();
                let has = !state.ime_preedit.is_empty();
                if had != has {
                    state.relayout();
                }
                state.needs_render = true;
            }
            zwp_text_input_v3::Event::CommitString { text } => {
                if let Some(t) = text {
                    state.handle_ime_commit(&t);
                }
                let had = !state.ime_preedit.is_empty();
                state.ime_preedit.clear();
                if had {
                    state.relayout();
                }
                state.needs_render = true;
            }
            zwp_text_input_v3::Event::DeleteSurroundingText { before_length, after_length } => {
                if !state.delete_ime_surrounding(before_length, after_length) {
                    if let Some(p) = state.focus_pane_mut() {
                        for _ in 0..before_length.min(32) {
                            p.queue_write(&[0x7f]);
                        }
                        for _ in 0..after_length.min(32) {
                            p.queue_write(b"\x1b[3~");
                        }
                    }
                }
                state.needs_render = true;
            }
            _ => {}
        }
    }
}
delegate_noop!(App: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(App: ignore ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1);
delegate_noop!(App: ignore ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1);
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
            xdg_toplevel::Event::Configure { width, height, states, .. } => {
                state.pending_size = if width > 0 && height > 0 {
                    Some((width.clamp(200, 16384), height.clamp(100, 16384)))
                } else {
                    None
                };
                let has_state = |v: u32| -> bool {
                    if states.len() % 4 == 0 && !states.is_empty() {
                        states.chunks_exact(4).any(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]) == v)
                    } else {
                        states.iter().any(|&b| b as u32 == v)
                    }
                };
                state.is_maximized = has_state(1);
                state.is_fullscreen = has_state(2);
            }
            xdg_toplevel::Event::Close => {
                state.request_quit();
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, ()> for App {
    fn event(state: &mut Self, _deco: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, event: zxdg_toplevel_decoration_v1::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode: WEnum::Value(m) } = event {
            state.decor_configured = true;
            state.decor_server_side = m == zxdg_toplevel_decoration_v1::Mode::ServerSide;
            state.relayout();
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for App {
    fn event(state: &mut Self, seat: &wl_seat::WlSeat, event: wl_seat::Event, _data: &(), _conn: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event {
            let has_kb = caps.contains(wl_seat::Capability::Keyboard);
            let has_ptr = caps.contains(wl_seat::Capability::Pointer);
            if has_kb && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            } else if !has_kb && state.keyboard.is_some() {
                if let Some(kb) = state.keyboard.take() {
                    kb.release();
                }
                state.focused = false;
                state.held = None;
                state.cursor_on = true;
                state.needs_render = true;
            }
            if has_ptr && state.pointer.is_none() {
                let ptr = seat.get_pointer(qh, ());
                if let Some(mgr) = state.cursor_mgr.clone() {
                    state.cursor_dev = Some(mgr.get_pointer(&ptr, qh, ()));
                }
                if let Some(mgr) = state.pointer_gestures.clone() {
                    state.gesture_swipe = Some(mgr.get_swipe_gesture(&ptr, qh, ()));
                    state.gesture_pinch = Some(mgr.get_pinch_gesture(&ptr, qh, ()));
                }
                state.pointer = Some(ptr);
            } else if !has_ptr && state.pointer.is_some() {
                state.release_mouse_grab();
                if let Some(ptr) = state.pointer.take() {
                    ptr.release();
                }
                state.cursor_dev = None;
                state.gesture_swipe = None;
                state.gesture_pinch = None;
                state.pointer_focus_serial = None;
                state.pointer_down = false;
                state.mouse_pressed_code = None;
                state.mouse_pressed_pane = 0;
                state.last_mouse_cell = None;
                state.scrollbar_drag = None;
                state.tab_drag = None;
                state.pane_drag = None;
                state.split_drag = None;
                if let Some(p) = state.panes.get_mut(&state.pointer_pane) {
                    p.selecting = false;
                }
                state.update_cursor_shape();
                state.needs_render = true;
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for App {
    fn event(state: &mut Self, _kb: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            wl_keyboard::Event::Keymap { format: WEnum::Value(f), fd, .. } => {
                let code = match f {
                    wl_keyboard::KeymapFormat::XkbV1 => 1,
                    _ => 0,
                };
                state.kb.set_keymap(fd, code);
            }
            wl_keyboard::Event::Enter { serial, .. } => {
                state.serial = serial;
                state.focused = true;
                let fid = state.focus_id();
                state.clear_urgency(fid);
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
                state.kb.rate = state.cfg.key_repeat_rate.unwrap_or(rate);
                state.kb.delay = state.cfg.key_repeat_delay.unwrap_or(delay);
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
                state.pointer_focus_serial = Some(serial);
                state.current_cursor_shape = None;
                let s = state.scale as f64;
                state.pointer_pos = (surface_x * s, surface_y * s);
                state.last_mouse_cell = None;
                state.sync_clipboard_owner();
                state.sync_primary_owner();
                state.focus_follow_at(state.pointer_pos.0, state.pointer_pos.1);
                state.update_cursor_shape();
                state.refresh_hover_hint();
                state.needs_render = true;
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_focus_serial = None;
                state.current_cursor_shape = None;
                if state.hover_link.is_some() {
                    state.hover_link = None;
                    state.needs_render = true;
                }
                if state.hover_hint.is_some() {
                    state.hover_hint = None;
                    state.hover_since = 0;
                    state.tooltip_shown = false;
                    state.needs_render = true;
                }
                state.prefs_drag = None;
                state.release_mouse_grab();
                state.pointer_pos = (-1.0, -1.0);
                state.pointer_down = false;
                state.sel_scroll_dir = 0;
                state.sel_scroll_at = 0;
                state.mouse_pressed_code = None;
                state.mouse_pressed_pane = 0;
                state.last_mouse_cell = None;
                if let Some(p) = state.panes.get_mut(&state.pointer_pane) {
                    p.selecting = false;
                }
            }
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                let s = state.scale as f64;
                let (px, py) = (surface_x * s, surface_y * s);
                state.pointer_pos = (px, py);
                if let Some(id) = state.prefs_drag {
                    if state.pointer_down {
                        if let Some(l) = state.prefs_layout(state.buf_size().0, state.buf_size().1) {
                            if let Some(st) = state.prefs.as_ref() {
                                let settings = prefs_settings(st.category);
                                if let Some((row, _idx)) = l.rows.iter().copied().find(|(_, idx)| settings.get(*idx) == Some(&id)) {
                                    let (control, _left, _right) = state.prefs_row_control_rects(row);
                                    let frac = state.prefs_slider_frac(id, control, px);
                                    state.prefs_slider_apply(id, frac);
                                    return;
                                }
                            }
                        }
                    } else {
                        state.prefs_drag = None;
                    }
                }
                if state.prefs.is_some() || state.pending_confirm.is_some() || state.error_panel.is_some() || state.fatal_error.is_some() || state.nav_menu.is_some() || state.tab_rename.is_some() || state.notifications_state.is_some() || state.palette.is_some() || state.search_mode || state.copy_mode {
                    state.refresh_hover_hint();
                    if state.prefs.is_some() || state.tab_rename.is_some() || state.notifications_state.is_some() || state.palette.is_some() || state.search_mode || state.copy_mode || state.nav_menu.is_some() {
                        state.needs_render = true;
                    }
                    state.update_cursor_shape();
                    return;
                }
                if !state.pointer_down {
                    let link = state
                        .pane_at(px, py)
                        .and_then(|id| state.pixel_to_cell(id, px, py).map(|cell| (id, cell)))
                        .and_then(|(id, cell)| {
                            state.panes.get(&id).and_then(|p| p.term.link_at(cell.0, cell.1)).map(|s| s.to_string())
                        });
                    if link != state.hover_link {
                        state.hover_link = link;
                        state.needs_render = true;
                    }
                } else if state.hover_link.is_some() {
                    state.hover_link = None;
                    state.needs_render = true;
                }
                if let Some(id) = state.scrollbar_drag {
                    state.scrollbar_set_from_y(id, py);
                    return;
                }
                if let Some((src, active, start_x)) = state.tab_drag.as_ref().map(|t| (t.src, t.active, t.start_x)) {
                    let now_active = active || (px - start_x).abs() > state.renderer.cell_w() as f64;
                    if let Some(t) = state.tab_drag.as_mut() {
                        t.src = src;
                        t.active = now_active;
                    }
                    if now_active {
                        state.reorder_tab_drag(px);
                    }
                    return;
                }
                if state.pane_drag.is_some() {
                    state.update_pane_drag(px, py);
                    state.update_cursor_shape();
                    return;
                }
                if state.split_drag.is_some() {
                    state.drag_split_to(px, py);
                    state.update_cursor_shape();
                    return;
                }
                if !state.pointer_down {
                    state.focus_follow_at(px, py);
                }
                if state.pointer_down {
                    let id = state.pointer_pane;
                    let plain_drag = !state.kb.mod_active("Control")
                        && !state.kb.mod_active("Ctrl")
                        && !state.kb.mod_active("Shift")
                        && !state.kb.mod_active("Alt")
                        && !state.kb.mod_active("Mod1");
                    if plain_drag {
                        let selection_extended = state
                            .panes
                            .get(&id)
                            .and_then(|p| p.selection)
                            .map(|s| s.start != s.end)
                            .unwrap_or(false);
                        if !selection_extended {
                            if let Some(target) = state.pane_at(px, py).filter(|t| *t != id) {
                                if state.swap_panes(id, target) {
                                    for pane in [id, target] {
                                        if let Some(p) = state.panes.get_mut(&pane) {
                                            p.selection = None;
                                            p.selecting = false;
                                        }
                                    }
                                    state.pointer_down = false;
                                    state.sel_scroll_dir = 0;
                                    state.sel_scroll_at = 0;
                                    state.update_cursor_shape();
                                    return;
                                }
                            }
                        }
                    }
                    if state.panes.get(&id).map(|p| p.selecting).unwrap_or(false) {
                        if let Some(pos) = state.pixel_to_cell(id, px, py) {
                            if let Some(p) = state.panes.get_mut(&id) {
                                let anchor = p.sel_anchor;
                                p.selection = Some(if p.select_block {
                                    Selection::block(anchor, pos)
                                } else {
                                    Selection::ordered(anchor, pos)
                                });
                            }
                            state.needs_render = true;
                        }
                        let dir = state.selection_scroll_dir(id, py);
                        if dir != state.sel_scroll_dir || (dir != 0 && state.sel_scroll_at == 0) {
                            state.sel_scroll_dir = dir;
                            state.sel_scroll_at = if dir != 0 { now_ms(state.start) + 50 } else { 0 };
                        }
                    }
                } else {
                    state.sel_scroll_dir = 0;
                    state.sel_scroll_at = 0;
                    state.mouse_motion_report(px, py);
                }
                state.update_cursor_shape();
                state.refresh_hover_hint();
                if !state.pointer_down {
                    state.needs_render = state.needs_render || state.hover_hint.is_some();
                }
            }
            wl_pointer::Event::Button { serial, button, state: WEnum::Value(b), .. } => {
                let pressed = b == wl_pointer::ButtonState::Pressed;
                state.pointer_button(button, pressed, serial);
                state.update_cursor_shape();
                state.refresh_hover_hint();
                state.needs_render = true;
            }
            wl_pointer::Event::Axis { axis: WEnum::Value(a), value, .. } => {
                match a {
                    wl_pointer::Axis::VerticalScroll => state.handle_wheel(value),
                    wl_pointer::Axis::HorizontalScroll => state.handle_hwheel(value),
                    _ => {}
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
                state.offer_mimes_map.entry(id.id()).or_default();
            }
            wl_data_device::Event::Selection { id } => {
                state.offer_mimes = id
                    .as_ref()
                    .and_then(|o| state.offer_mimes_map.remove(&o.id()))
                    .unwrap_or_default();
                state.clipboard_offer = id;
            }
            wl_data_device::Event::Enter { serial, x, y, id, .. } => {
                let s = state.scale as f64;
                state.dnd_pos = (x * s, y * s);
                if let Some(offer) = id {
                    state.dnd_mimes = state.offer_mimes_map.remove(&offer.id()).unwrap_or_default();
                    let mime = if state.dnd_mimes.iter().any(|m| m == "text/uri-list") {
                        Some("text/uri-list")
                    } else if state.dnd_mimes.iter().any(|m| m == "text/plain;charset=utf-8") {
                        Some("text/plain;charset=utf-8")
                    } else {
                        None
                    };
                    offer.accept(serial, mime.map(|m| m.to_string()));
                    if mime.is_some() && offer.version() >= 3 {
                        offer.set_actions(
                            wl_data_device_manager::DndAction::Copy,
                            wl_data_device_manager::DndAction::Copy,
                        );
                    }
                    state.dnd_offer = Some(offer);
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                let s = state.scale as f64;
                state.dnd_pos = (x * s, y * s);
            }
            wl_data_device::Event::Leave => {
                if let Some(o) = state.dnd_offer.take() {
                    o.destroy();
                }
                state.dnd_mimes.clear();
            }
            wl_data_device::Event::Drop => {
                state.finish_drop();
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(App, wl_data_device::WlDataDevice, [
        0 => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for App {
    fn event(state: &mut Self, offer: &wl_data_offer::WlDataOffer, event: wl_data_offer::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            if let Some(v) = state.offer_mimes_map.get_mut(&offer.id()) {
                v.push(mime_type);
            } else {
                state.offer_mimes.push(mime_type);
            }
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
            wl_data_source::Event::Cancelled
                if state.source.as_ref().map(|s| s.id() == src.id()).unwrap_or(false) => {
                    if let Some(s) = state.source.take() {
                        s.destroy();
                    }
                }
            _ => {}
        }
    }
}

fn search_count_label(query: &str, index: usize, results: usize) -> Option<String> {
    if query.is_empty() {
        None
    } else if results == 0 {
        Some("0".into())
    } else {
        Some(format!("{}/{}", index.min(results - 1) + 1, results))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_scale_prefers_most_recent_entered() {
        let mut scales = HashMap::new();
        scales.insert(1u32, 1);
        scales.insert(2u32, 2);
        assert_eq!(latest_scale(&[1, 2], &scales), Some(2));
        assert_eq!(latest_scale(&[2, 1], &scales), Some(1));
        assert_eq!(latest_scale(&[9, 2], &scales), Some(2));
        assert_eq!(latest_scale(&[9], &scales), None);
        assert_eq!(latest_scale(&[] as &[u32], &scales), None);
    }

    #[test]
    fn row_sig_tracks_cells_cursor_and_base() {
        let mut t = Terminal::new(8, 2, 4096);
        let mut p = vte::Parser::new();
        t.feed(&mut p, b"ab\x1b[5mX\x1b[0m\r\ncd");
        let s = row_sig(&t, 0, 0, 7, false, true);
        assert_eq!(s, row_sig(&t, 0, 0, 7, false, true));
        assert_ne!(s, row_sig(&t, 0, 0, 7, false, false));
        assert_ne!(s, row_sig(&t, 0, 0, 8, false, true));
        assert_ne!(s, row_sig(&t, 1, 0, 7, false, true));
        // Cursor sits on row 1: its signature depends on cursor_on.
        assert_ne!(
            row_sig(&t, 1, 1, 7, true, true),
            row_sig(&t, 1, 1, 7, false, true)
        );
        t.feed(&mut p, b"\x1b[Hzz");
        assert_ne!(s, row_sig(&t, 0, 0, 7, false, true));
    }

    #[test]
    fn swap_leaves_swaps_positions() {
        let mut root = Node::Split {
            axis: Axis::LeftRight,
            ratio: 0.5,
            a: Box::new(Node::Leaf(1)),
            b: Box::new(Node::Split {
                axis: Axis::TopBottom,
                ratio: 0.5,
                a: Box::new(Node::Leaf(2)),
                b: Box::new(Node::Leaf(3)),
            }),
        };
        swap_leaves(&mut root, 1, 3);
        let mut leaves = Vec::new();
        leaves_of(&root, &mut leaves);
        assert_eq!(leaves, vec![3, 2, 1]);
    }

    #[test]
    fn pane_area_rect_applies_margin_inside_chrome() {
        let r = pane_area_rect(1000, 600, 30, 20, 8);
        assert_eq!(r, Rect::new(8, 38, 984, 600 - 30 - 20 - 16));
        let clipped = pane_area_rect(10, 10, 30, 20, 64);
        assert_eq!(clipped.w, 0);
        assert_eq!(clipped.h, 0);
    }

    #[test]
    fn layout_node_respects_pane_gap() {
        let root = Node::Split {
            axis: Axis::LeftRight,
            ratio: 0.5,
            a: Box::new(Node::Leaf(1)),
            b: Box::new(Node::Leaf(2)),
        };
        let mut rects = HashMap::new();
        layout_node(&root, Rect::new(0, 0, 101, 20), &mut rects, 9);
        assert_eq!(rects[&1].y, 0);
        assert_eq!(rects[&1].h, 20);
        assert_eq!(rects[&2].x - (rects[&1].x + rects[&1].w), 9);
        assert_eq!(rects[&1].x + rects[&1].w + 9 + rects[&2].w, 101);
    }

    #[test]
    fn preset_lists_cover_defaults_and_step() {
        assert!(BOX_PRESETS.contains(&0));
        assert!(BOX_PRESETS.contains(&8));
        assert!(BOX_PRESETS.windows(2).all(|w| w[0] < w[1]));
        assert!(GAP_PRESETS.contains(&1));
        assert!(GAP_PRESETS.windows(2).all(|w| w[0] < w[1]));
        assert!(BOX_PRESETS.iter().all(|v| (0..=64).contains(v)));
        assert_eq!(preset_values(SettingId::Padding), Some(BOX_PRESETS));
        assert_eq!(preset_values(SettingId::Margin), Some(BOX_PRESETS));
        assert_eq!(preset_values(SettingId::PaneGap), Some(GAP_PRESETS));
    }

    #[test]
    fn divider_hit_and_drag_updates_ratio() {
        let area = Rect::new(0, 0, 201, 100);
        let mut root = Node::Split {
            axis: Axis::LeftRight,
            ratio: 0.5,
            a: Box::new(Node::Leaf(1)),
            b: Box::new(Node::Leaf(2)),
        };
        let mut path = Vec::new();
        let hit = split_hit(&root, area, 101.0, 50.0, 6.0, &mut path, 1).unwrap();
        assert!(hit.0.is_empty());
        assert_eq!(hit.1, Axis::LeftRight);
        assert!(split_hit(&root, area, 20.0, 50.0, 6.0, &mut path, 1).is_none());
        assert!(apply_split_drag(&mut root, area, &hit.0, 140.0, 50.0, 1));
        let ratio = match root {
            Node::Split { ratio, .. } => ratio,
            _ => 0.0,
        };
        assert!((ratio - 0.7).abs() < 0.02, "ratio={}", ratio);
    }
}

/// Remove control characters from pasted text so it cannot terminate a
/// bracketed-paste sequence or inject terminal control sequences.
fn right_click_intercepts(mouse_tracking: bool, shift: bool) -> bool {
    !(mouse_tracking && !shift)
}

pub fn sanitize_paste(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let c = ch as u32;
        if ch == '\t' || ch == '\n' {
            out.push(ch);
        } else if c < 0x20 || (0x7f..=0x9f).contains(&c) {
            continue;
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod extra_tests {
    use super::*;

    #[test]
    fn layout_roundtrip_and_validation() {
        let root = Node::Split {
            axis: Axis::LeftRight,
            ratio: 0.3,
            a: Box::new(Node::Leaf(1)),
            b: Box::new(Node::Split {
                axis: Axis::TopBottom,
                ratio: 0.7,
                a: Box::new(Node::Leaf(2)),
                b: Box::new(Node::Leaf(3)),
            }),
        };
        let layout = SavedLayout {
            active: 1,
            tabs: vec![
                SavedTab {
                    focus: 1,
                    zoomed: false,
                    cwd: Some("/tmp/work".into()),
                    custom_title: Some("work title".into()),
                    root,
                    panes: vec![
                        (1, Some("/tmp/work".into())),
                        (2, Some("/tmp/a\tb".into())),
                        (3, None),
                    ],
                },
                SavedTab {
                    focus: 7,
                    zoomed: true,
                    cwd: None,
                    custom_title: None,
                    root: Node::Leaf(7),
                    panes: vec![(7, Some("/".into()))],
                },
            ],
        };
        let text = serialize_layout(&layout);
        let back = parse_layout(&text).unwrap();
        assert_eq!(back.active, 1);
        assert_eq!(back.tabs.len(), 2);
        assert_eq!(back.tabs[0].focus, 1);
        assert_eq!(back.tabs[0].panes, layout.tabs[0].panes);
        assert_eq!(back.tabs[0].cwd.as_deref(), Some("/tmp/work"));
        assert_eq!(back.tabs[0].custom_title.as_deref(), Some("work title"));
        assert_eq!(back.tabs[1].custom_title, None);
        assert_eq!(back.tabs[1].panes, vec![(7, Some("/".into()))]);
        assert!(back.tabs[1].zoomed);
        let mut leaves = Vec::new();
        leaves_of(&back.tabs[0].root, &mut leaves);
        assert_eq!(leaves, vec![1, 2, 3]);
        assert!(parse_layout("vesper-layout\t1\nactive\t9\n").is_none());
        assert!(parse_layout("bad").is_none());
        assert!(parse_layout(
            "vesper-layout\t1\nactive\t0\ntab\t1\t0\t-\nroot\tL1,L2\npane\t1\t-\n"
        )
        .is_none());
    }

    #[test]
    fn polish_helpers_cycle_tabbar_palette_and_selection() {
        assert_eq!(next_scheme(Scheme::Default), Scheme::Flexoki);
        assert_eq!(next_scheme(Scheme::Kanso), Scheme::Gruvbox);
        assert_eq!(next_scheme(Scheme::TokyoNight), Scheme::Melange);
        assert_eq!(next_scheme(Scheme::Equinox), Scheme::Default);
        assert_eq!(scheme_name(Scheme::CatppuccinMocha), "catppuccin-mocha");
        let always = crate::config::TabBarPref::Always;
        assert!(toggled_tab_bar(true) != always);
        assert!(toggled_tab_bar(false) == always);
        assert_eq!(palette_footer_hint(PaletteMode::Commands), "↑/↓ move · Enter run · Esc close");
        assert_eq!(prefs_footer_hint(false), "↑↓ rows · Tab category · ←→ adjust · Enter edit · Esc close");
        assert_eq!(prefs_footer_hint(true), "press key combination · Backspace clear · Esc cancel");
        assert_eq!(palette_footer_hint(PaletteMode::Fonts), "↑/↓ move · Enter select · Esc back");
        assert_eq!(palette_footer_hint_for(PaletteMode::Commands, Some(PaletteAction::Setting(SettingId::Bell))), "↑/↓ move · Enter edit/cycle · Ctrl+R reset · Esc close");
        assert_eq!(palette_footer_hint_for(PaletteMode::Commands, Some(PaletteAction::Setting(SettingId::KeyBinding("copy")))), "↑/↓ move · Enter rebind · Ctrl+R reset · Esc close");
        assert_eq!(palette_footer_hint_for(PaletteMode::Commands, None), palette_footer_hint(PaletteMode::Commands));
        assert_eq!(startup_diagnostic_status(0), None);
        assert_eq!(startup_diagnostic_status(1).as_deref(), Some("config: 1 diagnostic (run --check-config)"));
        assert_eq!(startup_diagnostic_status(2).as_deref(), Some("config: 2 diagnostics (run --check-config)"));
        assert_eq!(wrap_selection(0, 5, -1), 4);
        assert_eq!(wrap_selection(4, 5, 2), 1);
        assert_eq!(wrap_selection(2, 0, 3), 0);
        assert_eq!(clamp_selection(4, 5, 10), 4);
        assert_eq!(clamp_selection(0, 5, -3), 0);
        assert_eq!(clamp_selection(2, 0, 3), 0);
        let menu = TabMenu { tab: 0, x: 0.0, y: 0.0, items: Vec::new(), selected: 0 };
        assert_eq!(menu.label(TabAction::MoveLeft), "Move tab left");
        assert_eq!(menu.label(TabAction::MoveRight), "Move tab right");
        assert_eq!(menu.label(TabAction::CloseOthers), "Close other tabs");
    }

    #[test]
    fn palette_selected_row_contrasts_with_panel() {
        for scheme in Scheme::ALL {
            for dark in [true, false] {
                let t = render::Theme::new_with_scheme(255, dark, scheme);
                assert_ne!(
                    palette_selected_bg(&t),
                    t.ui_active_bg,
                    "scheme={:?} dark={}",
                    scheme,
                    dark
                );
            }
        }
    }

    #[test]
    fn cheatsheet_geometry_pages_small_windows() {
        assert_eq!(cheatsheet_geometry(50, 10), (2, 10, 25));
        assert_eq!(cheatsheet_geometry(5, 10), (1, 5, 5));
        assert_eq!(cheatsheet_geometry(1, 1), (1, 1, 1));
        assert_eq!(cheatsheet_geometry(0, 4), (1, 1, 1));
        assert_eq!(cheatsheet_geometry(2, 1), (2, 1, 1));
    }

    #[test]
    fn cheatsheet_binding_and_drop_preview() {
        let bs = build_bindings(&[]);
        let cs = bs.iter().find(|b| b.cmd == Cmd::Cheatsheet).unwrap();
        let ev = KeyEvent { keysym: '?' as u32, ctrl: true, shift: true, ..Default::default() };
        assert!(binding_matches(cs, &ev));
        let r = Rect::new(10, 20, 100, 80);
        assert_eq!(drop_preview_rect(r, DropZone::Swap), None);
        assert_eq!(drop_preview_rect(r, DropZone::Left), Some(Rect::new(10, 20, 50, 80)));
        assert_eq!(drop_preview_rect(r, DropZone::Bottom), Some(Rect::new(10, 60, 100, 40)));
    }

    #[test]
    fn bindings_parse_and_override() {
        let bs = build_bindings(&[]);
        let tab = bs.iter().find(|b| b.cmd == Cmd::NewTab).unwrap();
        let ev = KeyEvent { keysym: 'T' as u32, ctrl: true, shift: true, ..Default::default() };
        assert!(binding_matches(tab, &ev));
        let ru_ev = KeyEvent { keysym: 'Е' as u32, base_keysym: 't' as u32, ctrl: true, shift: true, ..Default::default() };
        assert!(binding_matches(tab, &ru_ev));
        let ov = vec![("new_tab".to_string(), "alt+n".to_string()), ("prev_pane".to_string(), "alt+p".to_string())];
        let bs = build_bindings(&ov);
        assert!(!bs.iter().any(|b| b.cmd == Cmd::NewTab && b.key == 't' as u32));
        assert!(bs.iter().any(|b| b.cmd == Cmd::PrevPane && b.alt && b.key == 'p' as u32));
        let none = vec![("quit".to_string(), "none".to_string())];
        assert!(!build_bindings(&none).iter().any(|b| b.cmd == Cmd::Quit));
    }

    #[test]
    fn dnd_uri_conversion_and_quote() {
        assert_eq!(uri_to_path("file:///tmp/a%20b.txt").as_deref(), Some("/tmp/a b.txt"));
        assert_eq!(uri_to_path("https://example.com/x"), None);
        assert_eq!(shell_quote("/tmp/a b.txt"), "'/tmp/a b.txt'");
    }

    #[test]
    fn key_is_letter_uses_base_keysym() {
        let ru = KeyEvent {
            keysym: 'м' as u32,
            base_keysym: 'v' as u32,
            ctrl: true,
            ..Default::default()
        };
        assert!(key_is_letter(&ru, 'v'));
        assert!(!key_is_letter(&ru, 'u'));
        let dollar = KeyEvent {
            keysym: ';' as u32,
            base_keysym: '4' as u32,
            shift: true,
            ..Default::default()
        };
        assert_eq!(layout_char(&dollar), Some('$'));
    }

    #[test]
    fn all_default_bindings_match_real_ru_keymap() {
        let Some(mut kb) = input::test_keyboard("us,ru") else { return };
        for b in build_bindings(&[]) {
            let Some(code) = input::test_us_keycode_for(b.key) else {
                panic!("no evdev keycode for binding {:?}", b);
            };
            let mods = (b.shift as u32) | (if b.ctrl { 4 } else { 0 }) | (if b.alt { 8 } else { 0 });
            kb.update_mods(mods, 0, 0, 1);
            let ev = kb.key_event(code, true);
            kb.key_event(code, false);
            assert!(
                ev.ctrl == b.ctrl && ev.alt == b.alt && ev.shift == b.shift,
                "modifier mismatch for {:?}: {:?}",
                b,
                ev
            );
            assert!(binding_matches(&b, &ev), "binding failed on real RU keymap: {:?} -> {:?}", b, ev);
        }
    }

    #[test]
    fn all_default_bindings_match_ru_layout() {
        for b in build_bindings(&[]) {
            let mut ru = KeyEvent {
                keysym: 'я' as u32,
                base_keysym: b.key,
                ctrl: b.ctrl,
                alt: b.alt,
                shift: b.shift,
                ..Default::default()
            };
            assert!(binding_matches(&b, &ru), "binding failed: {:?}", b);
            ru.base_keysym = 0;
            assert!(!binding_matches(&b, &ru), "binding matched by Russian keysym");
        }
    }

    #[test]
    fn palette_filters_commands() {
        assert!(filter_commands("").len() >= 20);
        let f = filter_commands("flexoki");
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].cmd, Cmd::SchemeFlexoki);
        assert!(filter_commands("theme").iter().any(|c| c.cmd == Cmd::AutoTheme));
        assert!(filter_commands("zzzz").is_empty());
    }

    #[test]
    fn ui_text_fits_cells_and_editor_args_split() {
        assert_eq!(display_width("ab界"), 4);
        assert_eq!(fit_text("abcdef", 4), "abc…");
        assert_eq!(fit_text("界界界", 4), "界…");
        assert_eq!(fit_text("ok", 4), "ok");
        let a = next_session_name();
        let b = next_session_name();
        assert!(a.starts_with(&format!("s{}-", std::process::id())));
        assert_ne!(a, b);
        assert!(CMD_TABLE.iter().any(|c| c.id == "new-session-window"));
        assert!(CMD_TABLE.iter().any(|c| c.id == "list-sessions"));
        assert!(CMD_TABLE.iter().any(|c| c.id == "detach-session"));
        assert!(CMD_TABLE.iter().any(|c| c.id == "equalize-splits"));
        assert!(CMD_TABLE.iter().any(|c| c.id == "mark-prev"));
        assert!(CMD_TABLE.iter().any(|c| c.id == "mark-next"));
        for id in ["move-tab-left", "move-tab-right", "copy-line", "copy-user-vars", "prompt-copy-cwd", "close-other-panes", "close-other-tabs", "resize-pane-left", "resize-pane-right", "resize-pane-up", "resize-pane-down", "search-scope", "clear-notifications", "scheme-gruvbox", "scheme-solarized", "scheme-dracula", "scheme-nord", "scheme-catppuccin-mocha", "scheme-tokyo-night", "toggle-broadcast-input", "swap-pane-prev", "swap-pane-next", "last-tab", "rename-tab", "search-clear", "close-tab", "pick-tab", "cycle-scheme", "toggle-tab-bar", "toggle-dnd", "dismiss-toasts"] {
            assert!(CMD_TABLE.iter().any(|c| c.id == id), "missing {}", id);
        }
        assert!(CMD_TABLE.iter().any(|c| c.id == "attach-session"));
        assert!(CMD_TABLE.iter().any(|c| c.id == "prompt-copy-output"));
        assert_eq!(search_count_label("", 0, 0), None);
        assert_eq!(search_count_label("x", 0, 0).as_deref(), Some("0"));
        assert_eq!(search_count_label("x", 2, 5).as_deref(), Some("3/5"));
        assert_eq!(search_count_label("x", 9, 5).as_deref(), Some("5/5"));
        // Grapheme clusters are never split; wide emoji/ZWJ clusters count 2 cells.
        let fam = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        assert_eq!(display_width(fam), 2);
        assert_eq!(display_width("e\u{301}"), 1);
        assert_eq!(fit_text(&format!("a{}b", fam), 4), format!("a{}b", fam));
        assert_eq!(fit_text(&format!("a{}b", fam), 3), "a…");
        assert_eq!(fit_text("e\u{301}e\u{301}e\u{301}", 2), "e\u{301}…");
        assert_eq!(
            split_command_args("nvim -c \"set nu\" 'my file.txt'"),
            vec!["nvim", "-c", "set nu", "my file.txt"]
        );
        assert_eq!(shell_quote("a b'c"), "'a b'\\''c'");
        assert_eq!(shell_quote("/tmp/plain.rs:1"), "/tmp/plain.rs:1");
    }

    #[test]
    fn paste_sanitizer_strips_control_bytes() {
        let out = sanitize_paste("a\x1b[201~echo PWNED\n\x1b]0;x\x07b\tc\u{9b}");
        assert_eq!(out, "a[201~echo PWNED\n]0;xb\tc");
        assert!(!out.contains('\x1b'));
        assert!(!out.contains('\x07'));
        assert!(out.contains('\n') && out.contains('\t'));
    }

    #[test]
    fn mouse_tracking_right_click_gating() {
        assert!(right_click_intercepts(false, false));
        assert!(right_click_intercepts(false, true));
        assert!(!right_click_intercepts(true, false));
        assert!(right_click_intercepts(true, true));
    }

    #[test]
    fn keybinding_validation_and_conflicts() {
        assert!(validate_keybinding_entry("new_tab", "ctrl+shift+t").is_ok());
        assert!(validate_keybinding_entry("bogus_x", "ctrl+x").is_err());
        assert!(validate_keybinding_entry("new_tab", "ctrl+").is_err());
        let conflicts = keybinding_conflict_diagnostics(&[
            ("copy".to_string(), "ctrl+shift+v".to_string()),
            ("paste".to_string(), "ctrl+shift+v".to_string()),
        ]);
        assert!(conflicts.iter().any(|c| c.contains("conflict") && c.contains("copy") && c.contains("paste")), "{:?}", conflicts);
        assert!(keybinding_conflict_diagnostics(&[]).is_empty());
    }

    #[test]
    fn clipboard_offer_read_has_timeout_and_reads_data() {
        // Data available, writer closed -> returns content.
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let r = unsafe { File::from_raw_fd(fds[0]) };
        let mut w = unsafe { File::from_raw_fd(fds[1]) };
        use std::io::Write;
        w.write_all(b"hello").unwrap();
        drop(w);
        assert_eq!(read_offer_timeout(&r, 200).unwrap(), b"hello");

        // Writer stays open and silent -> bounded timeout instead of hanging.
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let r = unsafe { File::from_raw_fd(fds[0]) };
        let w = unsafe { File::from_raw_fd(fds[1]) };
        let start = Instant::now();
        let err = read_offer_timeout(&r, 40).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));
        drop(w);
    }

    #[test]
    fn mouse_gestures_map_swipe_and_pinch() {
        assert_eq!(swipe_action(-80.0, 4.0), Some(SwipeAction::NextTab));
        assert_eq!(swipe_action(80.0, 4.0), Some(SwipeAction::PrevTab));
        assert_eq!(swipe_action(2.0, 64.0), Some(SwipeAction::Scroll(8)));
        assert_eq!(swipe_action(2.0, -64.0), Some(SwipeAction::Scroll(-8)));
        assert_eq!(swipe_action(4.0, 5.0), None);
        assert_eq!(hwheel_local_action(false), HWheelLocal::Tabs);
        assert_eq!(hwheel_local_action(true), HWheelLocal::Scroll);
        assert!(pinch_font_delta(1.0) == 0.0);
        assert!(pinch_font_delta(1.3) > 0.0);
        assert!(pinch_font_delta(0.7) < 0.0);
        assert!(pinch_font_delta(0.85).abs() <= 1.0);
    }

    #[test]
    fn prefs_helpers_cover_categories_settings_and_scroll() {
        let cats = prefs_categories();
        assert_eq!(cats.len(), 6);
        let mut total = 0;
        for (i, cat) in cats.iter().enumerate() {
            let ids = prefs_settings(i);
            assert!(!ids.is_empty(), "category {} empty", cat);
            assert!(ids.iter().all(|id| !id.name().is_empty()));
            total += ids.len();
        }
        assert!(total >= setting_list().len());
        assert!(setting_list().contains(&SettingId::ScreenReader));
        assert!(prefs_settings(1).contains(&SettingId::ScreenReader));
        assert!(is_bool_setting(SettingId::ScreenReader));
        assert_eq!(ensure_scroll(0, 0, 5), 0);
        assert_eq!(ensure_scroll(7, 0, 5), 3);
        assert_eq!(ensure_scroll(2, 3, 5), 2);
        assert_eq!(prefs_color_presets().len(), 16);
    }

    #[test]
    fn wrap_text_lines_respects_cell_width() {
        let lines = wrap_text_lines("hello world\nsecond line", 8);
        assert!(lines.len() >= 3);
        assert!(lines.iter().all(|l| display_width(l) <= 8));
        assert_eq!(wrap_text_lines("", 4), vec![String::new()]);
    }

    #[test]
    fn key_tokens_include_function_and_navigation_keys() {
        for (token, sym) in [
            ("f1", KEY_F1), ("f12", KEY_F12), ("insert", KEY_Insert), ("delete", KEY_Delete),
            ("print", KEY_Print), ("pause", KEY_Pause), ("menu", KEY_Menu),
            ("kp_enter", KEY_KP_Enter), ("kp_1", KEY_KP_1), ("kp_decimal", KEY_KP_Decimal),
        ] {
            assert_eq!(parse_key_token(token), Some(sym), "{}", token);
        }
    }
}
