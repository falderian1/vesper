//! Configuration: defaults <- config file <- WISP_* environment variables.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThemePref {
    Auto,
    Dark,
    Light,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scheme {
    Default,
    Flexoki,
    Vscode,
    Kanso,
}

pub fn parse_scheme(v: &str) -> Option<Scheme> {
    match v.to_ascii_lowercase().as_str() {
        "default" => Some(Scheme::Default),
        "flexoki" => Some(Scheme::Flexoki),
        "vscode" => Some(Scheme::Vscode),
        "kanso" | "kanagawa" => Some(Scheme::Kanso),
        _ => None,
    }
}

#[derive(Clone)]
pub struct Config {
    pub font: Option<String>,
    pub font_bold: Option<String>,
    pub font_italic: Option<String>,
    pub font_bold_italic: Option<String>,
    pub font_px: f32,
    pub alpha: u8,
    pub scrollback_cap: usize,
    pub init_w: i32,
    pub init_h: i32,
    pub padding: i32,
    pub pane_gap: i32,
    pub margin: i32,
    pub theme: ThemePref,
    pub scheme: Scheme,
    pub force_scale: Option<f32>,
    /// Extra shell override (WISP_SHELL / config `shell`); falls back to $SHELL in pty.rs.
    pub shell: Option<String>,
    pub cwd: Option<String>,
    pub command: Option<String>,
    pub key_bindings: Vec<(String, String)>,
    pub cursor_blink: bool,
    pub bell: bool,
    pub scrollbar: bool,
    pub confirm_close: bool,
    pub copy_on_select: bool,
    pub osc52_write: bool,
    pub search_all: bool,
    pub color_fg: Option<u32>,
    pub color_bg: Option<u32>,
    pub color_cursor: Option<u32>,
    pub color_selection: Option<u32>,
    pub color_ansi: [Option<u32>; 16],
    pub key_repeat_rate: Option<i32>,
    pub key_repeat_delay: Option<i32>,
    pub fullscreen: bool,
    pub title: Option<String>,
    pub app_id: Option<String>,
    /// CLI --config override (preserved across palette config reload).
    pub config_override: Option<String>,
    /// Resolved config file path used for palette settings persistence.
    pub config_file: Option<PathBuf>,
    pub env_overrides: Vec<String>,
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Default)]
struct Settings {
    font: Option<String>,
    font_bold: Option<String>,
    font_italic: Option<String>,
    font_bold_italic: Option<String>,
    font_size: Option<f32>,
    alpha: Option<f32>,
    padding: Option<i32>,
    pane_gap: Option<i32>,
    margin: Option<i32>,
    theme: Option<ThemePref>,
    scheme: Option<Scheme>,
    /// Some(None) = auto (compositor decides); Some(Some(v)) = forced scale.
    scale: Option<Option<f32>>,
    scrollback_kb: Option<usize>,
    shell: Option<String>,
    key_bindings: Vec<(String, String)>,
    cursor_blink: Option<bool>,
    bell: Option<bool>,
    scrollbar: Option<bool>,
    confirm_close: Option<bool>,
    copy_on_select: Option<bool>,
    osc52_write: Option<bool>,
    search_all: Option<bool>,
    color_fg: Option<u32>,
    color_bg: Option<u32>,
    color_cursor: Option<u32>,
    color_selection: Option<u32>,
    color_ansi: [Option<u32>; 16],
    window_width: Option<i32>,
    window_height: Option<i32>,
    key_repeat_rate: Option<i32>,
    key_repeat_delay: Option<i32>,
    fullscreen: Option<bool>,
    title: Option<String>,
    app_id: Option<String>,
    env_keys: Vec<String>,
    diagnostics: Vec<String>,
}

impl Config {
    pub fn load_with(config_override: Option<&str>, cwd: Option<&str>, command: Option<&str>) -> Config {
        let mut s = Settings::default();
        let cfg_path = config_path(config_override);
        if let Some(path) = &cfg_path {
            match std::fs::read_to_string(path) {
                Ok(text) => apply_text(&mut s, &text, path),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    let msg = format!("config: {}: {}", path.display(), e);
                    eprintln!("wisp: {}", msg);
                    s.diagnostics.push(msg);
                }
            }
        }
        apply_env(&mut s);
        let mut cfg = s.into_config();
        if let Some(c) = cwd {
            cfg.cwd = Some(expand_tilde(c));
        }
        if let Some(c) = command {
            cfg.command = Some(c.to_string());
        }
        cfg.config_override = config_override.map(|s| s.to_string());
        cfg.config_file = cfg_path;
        cfg
    }
}

/// Expand a leading `~` / `~/` to $HOME.
pub fn expand_tilde(v: &str) -> String {
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            if let Some(rest) = v.strip_prefix("~/") {
                return PathBuf::from(&home).join(rest).to_string_lossy().into_owned();
            }
            if v == "~" {
                return PathBuf::from(home).to_string_lossy().into_owned();
            }
        }
    }
    v.to_string()
}

/// Resolve a path from the config file: `~` expands, relative paths become
/// relative to the config file's directory.
fn resolve_file_path(v: &str, cfg_path: &Path) -> String {
    let expanded = expand_tilde(v);
    if expanded != v || expanded.starts_with('/') {
        return expanded;
    }
    if let Some(dir) = cfg_path.parent() {
        if !dir.as_os_str().is_empty() {
            let joined = dir.join(&expanded);
            let mut clean = PathBuf::new();
            for comp in joined.components() {
                match comp {
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => {
                        clean.pop();
                    }
                    other => clean.push(other.as_os_str()),
                }
            }
            return clean.to_string_lossy().into_owned();
        }
    }
    expanded
}

fn quote_config_value(v: &str) -> String {
    if v.is_empty() {
        return String::new();
    }
    let needs = v.trim() != v || v.contains('#');
    if !needs {
        return v.to_string();
    }
    if !v.contains('"') {
        format!("\"{}\"", v)
    } else if !v.contains('\'') {
        format!("'{}'", v)
    } else {
        v.to_string()
    }
}

/// Update or append a single key in the config file, preserving other lines/comments.
pub fn save_setting(path: &Path, key: &str, value: &str) -> std::io::Result<()> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = existing.lines().map(|s| s.to_string()).collect();
    let key_norm = key.to_ascii_lowercase().replace('-', "_");
    let rendered = |v: &str| {
        let q = quote_config_value(v);
        if q.is_empty() { format!("{} =", key) } else { format!("{} = {}", key, q) }
    };
    let mut replaced = false;
    for line in lines.iter_mut() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(eq) = line.find('=') {
            let k = line[..eq].trim().to_ascii_lowercase().replace('-', "_");
            if k == key_norm {
                *line = rendered(value);
                replaced = true;
            }
        }
    }
    if !replaced {
        lines.push(rendered(value));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    write_config_atomic(path, &out)
}

/// Remove all lines for `key` from the config file (falls back to default on reload).
pub fn remove_setting(path: &Path, key: &str) -> std::io::Result<()> {
    let existing = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let key_norm = key.to_ascii_lowercase().replace('-', "_");
    let mut changed = false;
    let lines: Vec<&str> = existing
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return true;
            }
            if let Some(eq) = line.find('=') {
                let k = line[..eq].trim().to_ascii_lowercase().replace('-', "_");
                if k == key_norm {
                    changed = true;
                    return false;
                }
            }
            true
        })
        .collect();
    if !changed {
        return Ok(());
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    write_config_atomic(path, &out)
}

fn write_config_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("config");
    let tmp = path.with_file_name(format!(".{}.tmp.{}", file_name, std::process::id()));
    std::fs::write(&tmp, content)?;
    if let Ok(meta) = std::fs::metadata(path) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(meta.permissions().mode()));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Parse optional color: empty clears, otherwise `parse_color`.
pub fn parse_opt_color(s: &str) -> Result<Option<u32>, String> {
    if s.is_empty() {
        Ok(None)
    } else {
        parse_color(s).map(Some).ok_or_else(|| format!("invalid color `{}`", s))
    }
}

/// Parse `#rrggbb`, `rrggbb`, `0xrrggbb`, or `rgb:rr/gg/bb`.
pub fn parse_color(s: &str) -> Option<u32> {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("rgb:") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() != 3 {
            return None;
        }
        let comp = |p: &str| -> Option<u32> {
            if p.is_empty() || p.len() > 4 || !p.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let v = u32::from_str_radix(p, 16).ok()?;
            let max = (1u32 << (4 * p.len() as u32)) - 1;
            Some((v * 255 + max / 2) / max)
        };
        return Some((comp(parts[0])? << 16) | (comp(parts[1])? << 8) | comp(parts[2])?);
    }
    let hex = t.strip_prefix('#').or_else(|| t.strip_prefix("0x")).or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return u32::from_str_radix(hex, 16).ok();
    }
    None
}

fn config_path(cli_override: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = cli_override {
        return if p.is_empty() { None } else { Some(PathBuf::from(p)) };
    }
    if let Some(v) = std::env::var_os("WISP_CONFIG") {
        // An empty WISP_CONFIG disables config file loading.
        return if v.is_empty() { None } else { Some(PathBuf::from(v)) };
    }
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        if !x.is_empty() {
            return Some(PathBuf::from(x).join("wisp").join("config"));
        }
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".config").join("wisp").join("config"))
}

fn warn(s: &mut Settings, path: &Path, line: usize, msg: &str) {
    let text = format!("{}:{}: {}", path.display(), line, msg);
    s.diagnostics.push(text.clone());
    eprintln!("wisp: config: {}", text);
}

fn push_warn(s: &mut Settings, msg: String) {
    s.diagnostics.push(msg.clone());
    eprintln!("wisp: config: {}", msg);
}

fn parse_i32_into(v: &str, dst: &mut Option<i32>) -> Result<(), String> {
    v.parse::<i32>().map(|n| *dst = Some(n)).map_err(|_| format!("invalid integer `{}`", v))
}

fn parse_bool(v: &str) -> Result<bool, String> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!("invalid boolean `{}` (want true/false)", v)),
    }
}

fn strip_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    let mut kept_color = false;
    for (i, &b) in bytes.iter().enumerate() {
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
                    // A `#rrggbb` value at the start of the value is a color, not a comment.
                    let color = s.trim_start().starts_with('#')
                        && bytes.len() >= i + 7
                        && bytes[i + 1..i + 7].iter().all(|c| c.is_ascii_hexdigit())
                        && (bytes.len() == i + 7 || bytes[i + 7].is_ascii_whitespace());
                    if color && !kept_color && s[..i].trim().is_empty() {
                        kept_color = true;
                        continue;
                    }
                    return &s[..i];
                }
            }
        }
    }
    s
}

fn unquote(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() >= 2 && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\'')) {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn apply_text(s: &mut Settings, text: &str, path: &Path) {
    for (i, raw) in text.lines().enumerate() {
        let line_no = i + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(eq) = line.find('=') else {
            warn(s, path, line_no, "expected key = value");
            continue;
        };
        let key = line[..eq].trim().to_ascii_lowercase().replace('-', "_");
        let value = unquote(strip_comment(line[eq + 1..].trim()).trim());
        let res: Result<(), String> = match key.as_str() {
            "font" => {
                s.font = if value.is_empty() { None } else { Some(resolve_file_path(value, path)) };
                Ok(())
            }
            "font_bold" => {
                s.font_bold = if value.is_empty() { None } else { Some(resolve_file_path(value, path)) };
                Ok(())
            }
            "font_italic" => {
                s.font_italic = if value.is_empty() { None } else { Some(resolve_file_path(value, path)) };
                Ok(())
            }
            "font_bold_italic" => {
                s.font_bold_italic = if value.is_empty() { None } else { Some(resolve_file_path(value, path)) };
                Ok(())
            }
            "font_size" => parse_f32(value).map(|v| s.font_size = Some(v)),
            "alpha" => parse_f32(value).map(|v| s.alpha = Some(v)),
            "padding" => parse_i32_into(value, &mut s.padding),
            "pane_gap" => parse_i32_into(value, &mut s.pane_gap),
            "margin" => parse_i32_into(value, &mut s.margin),
            "scrollback_kb" => value
                .parse::<usize>()
                .map(|v| s.scrollback_kb = Some(v))
                .map_err(|_| format!("invalid integer `{}`", value)),
            "theme" => match value.to_ascii_lowercase().as_str() {
                "auto" => {
                    s.theme = Some(ThemePref::Auto);
                    Ok(())
                }
                "dark" => {
                    s.theme = Some(ThemePref::Dark);
                    Ok(())
                }
                "light" => {
                    s.theme = Some(ThemePref::Light);
                    Ok(())
                }
                _ => Err(format!("invalid theme `{}` (want auto, dark or light)", value)),
            },
            "scale" => {
                if value.eq_ignore_ascii_case("auto") {
                    s.scale = Some(None);
                    Ok(())
                } else {
                    parse_f32(value).map(|v| s.scale = Some(Some(v)))
                }
            }
            "shell" => {
                s.shell = if value.is_empty() { None } else { Some(resolve_file_path(value, path)) };
                Ok(())
            }
            "scheme" | "preset" => match parse_scheme(value) {
                Some(v) => {
                    s.scheme = Some(v);
                    Ok(())
                }
                None => Err(format!("invalid scheme `{}` (want default, flexoki, vscode or kanso)", value)),
            },
            "cursor_blink" => parse_bool(value).map(|v| s.cursor_blink = Some(v)),
            "bell" => parse_bool(value).map(|v| s.bell = Some(v)),
            "scrollbar" => parse_bool(value).map(|v| s.scrollbar = Some(v)),
            "confirm_close" => parse_bool(value).map(|v| s.confirm_close = Some(v)),
            "copy_on_select" | "copy_on_select_clipboard" => parse_bool(value).map(|v| s.copy_on_select = Some(v)),
            "osc52_write" => parse_bool(value).map(|v| s.osc52_write = Some(v)),
            "search_scope" => match value.to_ascii_lowercase().as_str() {
                "pane" | "focused" => {
                    s.search_all = Some(false);
                    Ok(())
                }
                "all" | "all_panes" => {
                    s.search_all = Some(true);
                    Ok(())
                }
                _ => Err(format!("invalid search_scope `{}` (want pane or all)", value)),
            },
            "color_fg" | "fg" => parse_opt_color(value).map(|v| s.color_fg = v),
            "color_bg" | "bg" => parse_opt_color(value).map(|v| s.color_bg = v),
            "color_cursor" | "cursor_color" => parse_opt_color(value).map(|v| s.color_cursor = v),
            "color_selection" | "selection_color" => parse_opt_color(value).map(|v| s.color_selection = v),
            _ if key.strip_prefix("color").and_then(|n| n.parse::<usize>().ok()).map(|i| i < 16).unwrap_or(false) => {
                let idx = key[5..].parse::<usize>().unwrap_or(0);
                parse_opt_color(value).map(|v| s.color_ansi[idx] = v)
            }
            "window_width" => parse_i32_into(value, &mut s.window_width),
            "window_height" => parse_i32_into(value, &mut s.window_height),
            "geometry" => (|| -> Result<(), String> {
                let (w, h) = value.split_once(['x', 'X']).ok_or_else(|| format!("invalid geometry `{}` (want WxH)", value))?;
                let w = w.trim().parse::<i32>().map_err(|_| format!("invalid geometry `{}` (want WxH)", value))?;
                let h = h.trim().parse::<i32>().map_err(|_| format!("invalid geometry `{}` (want WxH)", value))?;
                s.window_width = Some(w);
                s.window_height = Some(h);
                Ok(())
            })(),
            "key_repeat_rate" => parse_i32_into(value, &mut s.key_repeat_rate),
            "key_repeat_delay" => parse_i32_into(value, &mut s.key_repeat_delay),
            "fullscreen" => parse_bool(value).map(|v| s.fullscreen = Some(v)),
            "title" => {
                s.title = if value.is_empty() { None } else { Some(value.to_string()) };
                Ok(())
            }
            "app_id" | "class" => {
                s.app_id = if value.is_empty() { None } else { Some(value.to_string()) };
                Ok(())
            }
            _ if key.starts_with("key_") => {
                s.key_bindings.push((key[4..].to_string(), value.to_string()));
                Ok(())
            }
            _ => Err(format!("unknown key `{}`", key)),
        };
        if let Err(msg) = res {
            warn(s, path, line_no, &msg);
        }
    }
}

fn parse_f32(s: &str) -> Result<f32, String> {
    match s.trim().parse::<f32>() {
        Ok(v) if v.is_finite() => Ok(v),
        _ => Err(format!("invalid number `{}`", s)),
    }
}

fn apply_env(s: &mut Settings) {
    let mut vars: Vec<(String, String)> = Vec::new();
    for (k, v) in std::env::vars_os() {
        if let (Some(k), Some(v)) = (k.to_str(), v.to_str()) {
            if k.starts_with("WISP_") {
                vars.push((k.to_string(), v.to_string()));
            }
        }
    }
    vars.sort();
    for (k, v) in vars {
        if apply_env_var(s, &k, &v) {
            if k != "WISP_CONFIG" {
                s.env_keys.push(k);
            }
        } else if !v.is_empty() && k != "WISP_CONFIG" {
            push_warn(s, format!("{}: invalid value `{}`", k, v));
        }
    }
}

fn apply_env_var(s: &mut Settings, key: &str, value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    match key {
        "WISP_FONT" => s.font = Some(value.to_string()),
        "WISP_FONT_SIZE" => match parse_f32(value) {
            Ok(v) => s.font_size = Some(v),
            Err(_) => return false,
        },
        "WISP_ALPHA" => match parse_f32(value) {
            Ok(v) => s.alpha = Some(v),
            Err(_) => return false,
        },
        "WISP_PADDING" => match value.parse::<i32>() {
            Ok(v) => s.padding = Some(v),
            Err(_) => return false,
        },
        "WISP_PANE_GAP" => match value.parse::<i32>() {
            Ok(v) => s.pane_gap = Some(v),
            Err(_) => return false,
        },
        "WISP_MARGIN" => match value.parse::<i32>() {
            Ok(v) => s.margin = Some(v),
            Err(_) => return false,
        },
        "WISP_SCROLLBACK_KB" => match value.parse::<usize>() {
            Ok(v) => s.scrollback_kb = Some(v),
            Err(_) => return false,
        },
        "WISP_THEME" => match value.to_ascii_lowercase().as_str() {
            "auto" => s.theme = Some(ThemePref::Auto),
            "dark" => s.theme = Some(ThemePref::Dark),
            "light" => s.theme = Some(ThemePref::Light),
            _ => return false,
        },
        "WISP_SCALE" => {
            if value.eq_ignore_ascii_case("auto") {
                s.scale = Some(None);
            } else {
                match parse_f32(value) {
                    Ok(v) => s.scale = Some(Some(v)),
                    Err(_) => return false,
                }
            }
        }
        "WISP_SHELL" => s.shell = Some(value.to_string()),
        "WISP_FONT_BOLD" => s.font_bold = Some(value.to_string()),
        "WISP_FONT_ITALIC" => s.font_italic = Some(value.to_string()),
        "WISP_FONT_BOLD_ITALIC" => s.font_bold_italic = Some(value.to_string()),
        "WISP_CURSOR_BLINK" => match parse_bool(value) {
            Ok(v) => s.cursor_blink = Some(v),
            Err(_) => return false,
        },
        "WISP_BELL" => match parse_bool(value) {
            Ok(v) => s.bell = Some(v),
            Err(_) => return false,
        },
        "WISP_SCROLLBAR" => match parse_bool(value) {
            Ok(v) => s.scrollbar = Some(v),
            Err(_) => return false,
        },
        "WISP_CONFIRM_CLOSE" => match parse_bool(value) {
            Ok(v) => s.confirm_close = Some(v),
            Err(_) => return false,
        },
        "WISP_COPY_ON_SELECT" => match parse_bool(value) {
            Ok(v) => s.copy_on_select = Some(v),
            Err(_) => return false,
        },
        "WISP_OSC52_WRITE" => match parse_bool(value) {
            Ok(v) => s.osc52_write = Some(v),
            Err(_) => return false,
        },
        "WISP_SEARCH_SCOPE" => match value.to_ascii_lowercase().as_str() {
            "pane" | "focused" => s.search_all = Some(false),
            "all" | "all_panes" => s.search_all = Some(true),
            _ => return false,
        },
        "WISP_COLOR_FG" => match parse_color(value) {
            Some(v) => s.color_fg = Some(v),
            None => return false,
        },
        "WISP_COLOR_BG" => match parse_color(value) {
            Some(v) => s.color_bg = Some(v),
            None => return false,
        },
        "WISP_COLOR_CURSOR" => match parse_color(value) {
            Some(v) => s.color_cursor = Some(v),
            None => return false,
        },
        "WISP_COLOR_SELECTION" => match parse_color(value) {
            Some(v) => s.color_selection = Some(v),
            None => return false,
        },
        "WISP_WINDOW_WIDTH" => match value.parse::<i32>() {
            Ok(v) => s.window_width = Some(v),
            Err(_) => return false,
        },
        "WISP_WINDOW_HEIGHT" => match value.parse::<i32>() {
            Ok(v) => s.window_height = Some(v),
            Err(_) => return false,
        },
        "WISP_GEOMETRY" => {
            let Some((w, h)) = value.split_once(['x', 'X']) else { return false };
            let (Ok(w), Ok(h)) = (w.trim().parse::<i32>(), h.trim().parse::<i32>()) else { return false };
            s.window_width = Some(w);
            s.window_height = Some(h);
        }
        "WISP_KEY_REPEAT_RATE" => match value.parse::<i32>() {
            Ok(v) => s.key_repeat_rate = Some(v),
            Err(_) => return false,
        },
        "WISP_KEY_REPEAT_DELAY" => match value.parse::<i32>() {
            Ok(v) => s.key_repeat_delay = Some(v),
            Err(_) => return false,
        },
        "WISP_FULLSCREEN" => match parse_bool(value) {
            Ok(v) => s.fullscreen = Some(v),
            Err(_) => return false,
        },
        "WISP_TITLE" => s.title = Some(value.to_string()),
        "WISP_APP_ID" => s.app_id = Some(value.to_string()),
        "WISP_SCHEME" => match parse_scheme(value) {
            Some(v) => s.scheme = Some(v),
            None => return false,
        },
        _ if key.strip_prefix("WISP_COLOR_").and_then(|n| n.parse::<usize>().ok()).map(|i| i < 16).unwrap_or(false) => {
            let idx = key[11..].parse::<usize>().unwrap_or(0);
            match parse_color(value) {
                Some(v) => s.color_ansi[idx] = Some(v),
                None => return false,
            }
        }
        _ => return false,
    }
    true
}

impl Settings {
    pub fn into_config(self) -> Config {
        let font_px = self.font_size.unwrap_or(18.0).clamp(crate::font::MIN_FONT_PX, crate::font::MAX_FONT_PX);
        let alpha_f = self.alpha.unwrap_or(0.92).clamp(0.1, 1.0);
        let scrollback_kb = self.scrollback_kb.unwrap_or(1024).min(64 * 1024);
        let force_scale = match self.scale {
            Some(opt) => opt.map(|s| s.clamp(0.5, 4.0)),
            None => None,
        };
        let clean = |s: Option<String>| s.filter(|v| !v.is_empty()).map(|v| expand_tilde(&v));
        let font = clean(self.font);
        let font_bold = clean(self.font_bold);
        let font_italic = clean(self.font_italic);
        let font_bold_italic = clean(self.font_bold_italic);
        let shell = clean(self.shell);
        let mut diagnostics = self.diagnostics.clone();
        for (label, value) in [("font", &font), ("font_bold", &font_bold), ("font_italic", &font_italic), ("font_bold_italic", &font_bold_italic)] {
            if let Some(path) = value {
                if !std::path::Path::new(path).exists() {
                    let msg = format!("{}: `{}` not found", label, path);
                    eprintln!("wisp: config: {}", msg);
                    diagnostics.push(msg);
                }
            }
        }
        Config {
            font,
            font_bold,
            font_italic,
            font_bold_italic,
            font_px,
            alpha: (alpha_f * 255.0).round() as u8,
            scrollback_cap: scrollback_kb.saturating_mul(1024),
            init_w: self.window_width.unwrap_or(1200).clamp(200, 32768),
            init_h: self.window_height.unwrap_or(720).clamp(100, 32768),
            padding: self.padding.unwrap_or(8).clamp(0, 64),
            pane_gap: self.pane_gap.unwrap_or(1).clamp(0, 64),
            margin: self.margin.unwrap_or(0).clamp(0, 64),
            theme: self.theme.unwrap_or(ThemePref::Auto),
            scheme: self.scheme.unwrap_or(Scheme::Default),
            force_scale,
            shell,
            cwd: None,
            command: None,
            key_bindings: self.key_bindings.clone(),
            cursor_blink: self.cursor_blink.unwrap_or(true),
            bell: self.bell.unwrap_or(true),
            scrollbar: self.scrollbar.unwrap_or(true),
            confirm_close: self.confirm_close.unwrap_or(false),
            copy_on_select: self.copy_on_select.unwrap_or(false),
            osc52_write: self.osc52_write.unwrap_or(true),
            search_all: self.search_all.unwrap_or(false),
            color_fg: self.color_fg,
            color_bg: self.color_bg,
            color_cursor: self.color_cursor,
            color_selection: self.color_selection,
            color_ansi: self.color_ansi,
            key_repeat_rate: self.key_repeat_rate.filter(|v| *v >= 0),
            key_repeat_delay: self.key_repeat_delay.filter(|v| *v >= 0),
            fullscreen: self.fullscreen.unwrap_or(false),
            title: self.title.filter(|s| !s.is_empty()),
            app_id: self.app_id.filter(|s| !s.is_empty()),
            config_override: None,
            config_file: None,
            env_overrides: self.env_keys,
            diagnostics,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        apply_text(&mut s, text, Path::new("test-config"));
        s
    }

    #[test]
    fn defaults() {
        let c = Settings::default().into_config();
        assert_eq!(c.font_px, 18.0);
        assert_eq!(c.alpha, 235);
        assert_eq!(c.padding, 8);
        assert_eq!(c.pane_gap, 1);
        assert_eq!(c.margin, 0);
        assert!(!c.copy_on_select);
        assert_eq!(c.scrollback_cap, 1024 * 1024);
        assert_eq!(c.theme, ThemePref::Auto);
        assert_eq!(c.scheme, Scheme::Default);
        assert!(c.force_scale.is_none());
        assert!(c.font.is_none());
        assert!(c.shell.is_none());
    }

    #[test]
    fn parses_file() {
        let s = parse(
            "# comment\n\
             font = \"/tmp/My Font.ttf\"   # inline\n\
             font-size = 20\n\
             alpha: nope\n\
             alpha = 0.5\n\
             padding = 12\n\
             theme = light\n\
             scale = 1.5\n\
             scrollback_kb = 2048\n\
             shell = '/bin/zsh'\n\
             bogus = 1\n\
             nokey\n",
        );
        let c = s.into_config();
        assert_eq!(c.font.as_deref(), Some("/tmp/My Font.ttf"));
        assert_eq!(c.font_px, 20.0);
        assert!((c.alpha as f32 - 127.5).abs() <= 1.0);
        assert_eq!(c.padding, 12);
        assert_eq!(c.theme, ThemePref::Light);
        assert_eq!(c.force_scale, Some(1.5));
        assert_eq!(c.scrollback_cap, 2048 * 1024);
        assert_eq!(c.shell.as_deref(), Some("/bin/zsh"));
    }

    #[test]
    fn clamps_and_auto_scale() {
        let c = parse("font_size = 999\nalpha = 0\npadding = -5\nscale = auto\nscrollback_kb = 0\n")
            .into_config();
        assert_eq!(c.font_px, 96.0);
        assert_eq!(c.alpha, 26);
        assert_eq!(c.padding, 0);
        assert!(c.force_scale.is_none());
        assert_eq!(c.scrollback_cap, 0);
    }

    #[test]
    fn env_overrides_file() {
        let mut s = parse("font_size = 14\ntheme = light\nscale = 1.5\npadding = 4\n");
        assert!(apply_env_var(&mut s, "WISP_FONT_SIZE", "22"));
        assert!(apply_env_var(&mut s, "WISP_THEME", "dark"));
        assert!(apply_env_var(&mut s, "WISP_SCALE", "auto"));
        assert!(apply_env_var(&mut s, "WISP_PADDING", "2"));
        assert!(!apply_env_var(&mut s, "WISP_PADDING", "oops"));
        let c = s.into_config();
        assert_eq!(c.font_px, 22.0);
        assert_eq!(c.theme, ThemePref::Dark);
        assert!(c.force_scale.is_none());
        assert_eq!(c.padding, 2);
    }

    #[test]
    fn theme_auto_and_env() {
        let mut s = parse("theme = auto\n");
        assert_eq!(s.clone().into_config().theme, ThemePref::Auto);
        assert!(apply_env_var(&mut s, "WISP_THEME", "light"));
        assert_eq!(s.into_config().theme, ThemePref::Light);
        let mut s = Settings::default();
        assert!(apply_env_var(&mut s, "WISP_THEME", "auto"));
        assert!(!apply_env_var(&mut s, "WISP_THEME", "blue"));
        assert_eq!(s.into_config().theme, ThemePref::Auto);
    }

    #[test]
    fn comments_and_quotes() {
        assert_eq!(strip_comment("abc # def"), "abc ");
        assert_eq!(strip_comment("\"a # b\" # c"), "\"a # b\" ");
        assert_eq!(unquote("\"x y\""), "x y");
        assert_eq!(unquote("'x'"), "x");
        assert_eq!(unquote("x"), "x");
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;

    #[test]
    fn scheme_and_keybindings_parse() {
        let mut s = Settings::default();
        apply_text(&mut s, "scheme = flexoki\nkey_new_tab = alt+n\nkey_bogus_x = ctrl+x\n", Path::new("t"));
        let c = s.into_config();
        assert_eq!(c.scheme, Scheme::Flexoki);
        assert!(c.key_bindings.iter().any(|(k, v)| k == "new_tab" && v == "alt+n"));
        assert!(c.key_bindings.iter().any(|(k, _)| k == "bogus_x"));
        assert_eq!(parse_scheme("vscode"), Some(Scheme::Vscode));
        assert_eq!(parse_scheme("kanagawa"), Some(Scheme::Kanso));
        assert_eq!(parse_scheme("nope"), None);
        let mut s = Settings::default();
        assert!(apply_env_var(&mut s, "WISP_SCHEME", "kanso"));
        assert_eq!(s.into_config().scheme, Scheme::Kanso);
    }

    #[test]
    fn relative_paths_colors_and_diagnostics() {
        let mut s = Settings::default();
        apply_text(
            &mut s,
            "font = fonts/My.ttf\nfont_bold = fonts/Bold.ttf\nshell = ./sh\n\
             geometry = 900x500\ncolor1 = #ff0000\ncolor_fg = rgb:11/22/33\n\
             search_scope = all\nconfirm_close = true\n\
             scrollback_kb = 9999999\n",
            Path::new("/tmp/cfgdir/config"),
        );
        let c = s.into_config();
        assert_eq!(c.font.as_deref(), Some("/tmp/cfgdir/fonts/My.ttf"));
        assert_eq!(c.font_bold.as_deref(), Some("/tmp/cfgdir/fonts/Bold.ttf"));
        assert_eq!(c.shell.as_deref(), Some("/tmp/cfgdir/sh"));
        assert_eq!((c.init_w, c.init_h), (900, 500));
        assert_eq!(c.color_ansi[1], Some(0xff0000));
        assert_eq!(c.color_fg, Some(0x112233));
        assert!(c.search_all && c.confirm_close);
        assert_eq!(c.scrollback_cap, 64 * 1024 * 1024);
        // Missing font paths are reported as diagnostics, not silently dropped.
        assert!(c.diagnostics.iter().any(|d| d.contains("fonts/My.ttf")));

        let mut s = Settings::default();
        apply_text(&mut s, "bogus = 1\nalpha = nope\n", Path::new("t"));
        let c = s.into_config();
        assert_eq!(c.diagnostics.len(), 2);
        assert!(!apply_env_var(&mut Settings::default(), "WISP_ALPHA", "nope"));
        assert_eq!(parse_color("rgb:ff/00/80"), Some(0xff0080));
    }

    #[test]
    fn save_setting_updates_and_appends_preserving_comments() {
        let path = std::env::temp_dir().join(format!("wisp-save-test-{}.conf", std::process::id()));
        std::fs::write(&path, "# comment line\ntheme = dark\nkey_new_tab = alt+n\ntheme = auto\n").unwrap();
        save_setting(&path, "theme", "light").unwrap();
        save_setting(&path, "padding", "12").unwrap();
        save_setting(&path, "title", "a # b").unwrap();
        save_setting(&path, "color_fg", "").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# comment line"));
        let mut s = Settings::default();
        apply_text(&mut s, &text, &path);
        let c = s.into_config();
        assert_eq!(c.theme, ThemePref::Light);
        assert_eq!(c.padding, 12);
        assert_eq!(c.title.as_deref(), Some("a # b"));
        assert_eq!(c.color_fg, None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn remove_setting_deletes_key_and_preserves_comments() {
        let path = std::env::temp_dir().join(format!("wisp-remove-test-{}.conf", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "# c\ntheme = light\ntitle = x\ntheme = dark\n").unwrap();
        remove_setting(&path, "theme").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("theme"));
        assert!(text.contains("title = x"));
        assert!(text.contains("# c"));
        remove_setting(&path, "missing").unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pane_gap_parse() {
        let mut s = Settings::default();
        apply_text(&mut s, "pane_gap = 8\nmargin = 12\n", Path::new("t"));
        let c = s.into_config();
        assert_eq!(c.pane_gap, 8);
        assert_eq!(c.margin, 12);
        let mut s = Settings::default();
        assert!(apply_env_var(&mut s, "WISP_PANE_GAP", "4"));
        assert!(apply_env_var(&mut s, "WISP_MARGIN", "16"));
        assert!(apply_env_var(&mut s, "WISP_COPY_ON_SELECT", "false"));
        assert!(!s.clone().into_config().copy_on_select);
        let mut s2 = Settings::default();
        apply_text(&mut s2, "copy_on_select = false\n", Path::new("t"));
        assert!(!s2.into_config().copy_on_select);
        let mut s3 = Settings::default();
        assert!(apply_env_var(&mut s3, "WISP_OSC52_WRITE", "false"));
        let c3 = s3.into_config();
        assert!(!c3.osc52_write);
        let mut s4 = Settings::default();
        apply_text(&mut s4, "osc52_write = false\n", Path::new("t"));
        assert!(!s4.into_config().osc52_write);
        let c = s.into_config();
        assert_eq!(c.pane_gap, 4);
        assert_eq!(c.margin, 16);
    }
}
