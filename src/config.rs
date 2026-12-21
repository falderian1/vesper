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
    pub font_px: f32,
    pub alpha: u8,
    pub scrollback_cap: usize,
    pub init_w: i32,
    pub init_h: i32,
    pub padding: i32,
    pub theme: ThemePref,
    pub scheme: Scheme,
    pub force_scale: Option<f32>,
    /// Extra shell override (WISP_SHELL / config `shell`); falls back to $SHELL in pty.rs.
    pub shell: Option<String>,
    pub cwd: Option<String>,
    pub command: Option<String>,
    pub key_bindings: Vec<(String, String)>,
}

#[derive(Clone, Default)]
struct Settings {
    font: Option<String>,
    font_size: Option<f32>,
    alpha: Option<f32>,
    padding: Option<i32>,
    theme: Option<ThemePref>,
    scheme: Option<Scheme>,
    /// Some(None) = auto (compositor decides); Some(Some(v)) = forced scale.
    scale: Option<Option<f32>>,
    scrollback_kb: Option<usize>,
    shell: Option<String>,
    key_bindings: Vec<(String, String)>,
}

impl Config {
    pub fn load_with(config_override: Option<&str>, cwd: Option<&str>, command: Option<&str>) -> Config {
        let mut s = Settings::default();
        if let Some(path) = config_path(config_override) {
            match std::fs::read_to_string(&path) {
                Ok(text) => apply_text(&mut s, &text, &path),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => eprintln!("wisp: config: {}: {}", path.display(), e),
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
        cfg
    }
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

fn warn(path: &Path, line: usize, msg: &str) {
    eprintln!("wisp: config: {}:{}: {}", path.display(), line, msg);
}

fn strip_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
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
            warn(path, line_no, "expected key = value");
            continue;
        };
        let key = line[..eq].trim().to_ascii_lowercase().replace('-', "_");
        let value = unquote(strip_comment(line[eq + 1..].trim()).trim());
        let res: Result<(), String> = match key.as_str() {
            "font" => {
                s.font = if value.is_empty() { None } else { Some(value.to_string()) };
                Ok(())
            }
            "font_size" => parse_f32(value).map(|v| s.font_size = Some(v)),
            "alpha" => parse_f32(value).map(|v| s.alpha = Some(v)),
            "padding" => value.parse::<i32>().map(|v| s.padding = Some(v)).map_err(|_| format!("invalid integer `{}`", value)),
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
                s.shell = if value.is_empty() { None } else { Some(value.to_string()) };
                Ok(())
            }
            "scheme" | "preset" => match parse_scheme(value) {
                Some(v) => {
                    s.scheme = Some(v);
                    Ok(())
                }
                None => Err(format!("invalid scheme `{}` (want default, flexoki, vscode or kanso)", value)),
            },
            _ if key.starts_with("key_") => {
                s.key_bindings.push((key[4..].to_string(), value.to_string()));
                Ok(())
            }
            _ => Err(format!("unknown key `{}`", key)),
        };
        if let Err(msg) = res {
            warn(path, line_no, &msg);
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
    for (k, v) in std::env::vars_os() {
        let Some(k) = k.to_str() else { continue };
        if !k.starts_with("WISP_") {
            continue;
        }
        if let Some(v) = v.to_str() {
            apply_env_var(s, k, v);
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
        "WISP_SCHEME" => match parse_scheme(value) {
            Some(v) => s.scheme = Some(v),
            None => return false,
        },
        _ => return false,
    }
    true
}

fn expand_tilde(v: &str) -> String {
    if let Some(rest) = v.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home).join(rest).to_string_lossy().into_owned();
            }
        }
    }
    v.to_string()
}

impl Settings {
    fn into_config(self) -> Config {
        let font_px = self.font_size.unwrap_or(18.0).clamp(6.0, 96.0);
        let alpha_f = self.alpha.unwrap_or(0.92).clamp(0.1, 1.0);
        let scrollback_kb = self.scrollback_kb.unwrap_or(1024).min(1024 * 1024);
        let force_scale = match self.scale {
            Some(opt) => opt.map(|s| s.clamp(0.5, 4.0)),
            None => None,
        };
        Config {
            font: self.font.filter(|s| !s.is_empty()).map(|s| expand_tilde(&s)),
            font_px,
            alpha: (alpha_f * 255.0).round() as u8,
            scrollback_cap: scrollback_kb.saturating_mul(1024),
            init_w: 1200,
            init_h: 720,
            padding: self.padding.unwrap_or(8).clamp(0, 64),
            theme: self.theme.unwrap_or(ThemePref::Auto),
            scheme: self.scheme.unwrap_or(Scheme::Default),
            force_scale,
            shell: self.shell.filter(|s| !s.is_empty()).map(|s| expand_tilde(&s)),
            cwd: None,
            command: None,
            key_bindings: self.key_bindings.clone(),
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
}
