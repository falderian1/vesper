#![allow(non_upper_case_globals)]
mod config;
mod a11y;
mod font;
mod input;
mod math;
mod pty;
mod render;
mod session;
mod smart;
mod syscolor;
mod term;
mod tree;
mod unicode_tables;
mod url;
mod util;
mod wayland;

fn usage() -> &'static str {
    concat!(
        "Usage: vesper [OPTIONS]\n\n",
        "Options:\n",
        "  -h, --help              Show this help\n",
        "  -V, --version           Show version\n",
        "      --config PATH       Config file (empty disables; overrides VESPER_CONFIG)\n",
        "  -d, --cwd PATH          Working directory for the spawned shell\n",
        "  -e, --command CMD       Run CMD via shell -c in the initial pane\n",
        "      --geometry WxH      Initial window size in logical pixels\n",
        "      --fullscreen        Start fullscreen\n",
        "      --title TITLE       Window title override\n",
        "      --class CLASS       Wayland app_id / window class\n",
        "      --app-id ID         Alias for --class\n",
        "      --check-config      Validate configuration and exit\n",
        "      --restore           Restore layout saved on exit (tabs/panes/cwds)\n",
        "      --theme-preview     Print ANSI preview of all color schemes and exit\n",
        "      --daemon            Run the persistent session daemon\n",
        "  -s, --session NAME      Attach or create a persistent daemon session\n",
        "      --list-sessions     List daemon sessions\n",
        "      --kill-session NAME Kill a daemon session\n",
        "      --rename-session OLD=NEW Rename a daemon session\n",
        "      --new-session       Start a window attached to a fresh named session\n",
    )
}

fn print_theme_previews() {
    fn fg(c: u32) -> String { format!("\x1b[38;2;{};{};{}m", c >> 16 & 255, c >> 8 & 255, c & 255) }
    fn bg(c: u32) -> String { format!("\x1b[48;2;{};{};{}m", c >> 16 & 255, c >> 8 & 255, c & 255) }
    fn pad(s: &str) -> String { format!("{:<64}", s) }
    let reset = "\x1b[0m";
    let tail = " ".repeat(28) + reset;
    for (i, scheme) in config::Scheme::ALL.iter().enumerate() {
        for dark in [true, false] {
            let t = render::Theme::new_with_scheme(255, dark, *scheme);
            let b = bg(t.bg);
            let head = pad(&format!(" {} · {} · {}", scheme.name(),
                if dark { "dark" } else { "light" }, i + 1));
            println!("{}{}{}{reset}", bg(t.border), fg(t.ui_active_fg), head);
            println!("{b}{}user@vesper {}~/wisp {}$ cargo build {}--release{tail}",
                fg(t.palette[2]), fg(t.palette[4]), fg(t.fg), fg(t.palette[6]));
            println!("{b}{}fn main() {}println!({}\"hello, themes\"{});{tail}",
                fg(t.palette[5]), fg(t.palette[4]), fg(t.palette[2]), fg(t.palette[4]));
            println!("{b}{}  - outdated palette  {}+ 30 new themes{tail}",
                fg(t.palette[1]), fg(t.palette[2]));
            println!("{} {} selected text sample{reset}", bg(t.selection), fg(t.fg));
            let mut sw = String::new();
            for c in &t.palette[..16] {
                sw.push_str(&fg(*c));
                sw.push_str("\u{2588}\u{2588}");
            }
            println!("{b}{sw}{tail}");
            println!("{}{}{}{reset}", bg(t.ui_bg), fg(t.ui_fg),
                pad("  tab bar · status · accent"));
        }
        println!();
    }
}

fn parse_geometry(v: &str) -> Option<(i32, i32)> {
    let (w, h) = v.split_once(['x', 'X'])?;
    let (w, h) = (w.trim().parse::<i32>().ok()?, h.trim().parse::<i32>().ok()?);
    (w >= 200 && h >= 100).then_some((w, h))
}

fn parse_rename_spec(spec: &str) -> Result<(String, String), String> {
    let Some((old, new)) = spec.split_once('=') else {
        return Err("--rename-session expects OLD=NEW".into());
    };
    let (old, new) = (old.trim(), new.trim());
    if old.is_empty() || new.is_empty() {
        return Err("--rename-session requires non-empty OLD and NEW names".into());
    }
    if old == new {
        return Err("--rename-session OLD and NEW must differ".into());
    }
    Ok((old.to_string(), new.to_string()))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut command: Option<String> = None;
    let mut geometry: Option<(i32, i32)> = None;
    let mut fullscreen = false;
    let mut title: Option<String> = None;
    let mut app_id: Option<String> = None;
    let mut check_config = false;
    let mut theme_preview = false;
    let mut restore = false;
    let mut session: Option<String> = None;
    let mut daemon = false;
    let mut list_sessions = false;
    let mut kill_session: Option<String> = None;
    let mut rename_session: Option<String> = None;
    let mut new_session = false;
    let mut i = 0usize;
    while i < args.len() {
        let raw = &args[i];
        let (flag, inline) = match raw.split_once('=') {
            Some((f, v)) if matches!(f, "--config" | "--cwd" | "--command" | "--geometry" | "--title" | "--class" | "--app-id" | "--session" | "-s" | "--kill-session" | "--rename-session") => (f, Some(v.to_string())),
            _ => (raw.as_str(), None),
        };
        match flag {
            "-h" | "--help" => {
                print!("{}", usage());
                return;
            }
            "-V" | "--version" => {
                println!("vesper {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--fullscreen" => fullscreen = true,
            "--check-config" => check_config = true,
            "--theme-preview" => theme_preview = true,
            "--restore" => restore = true,
            "--daemon" => daemon = true,
            "--list-sessions" => list_sessions = true,
            "--new-session" => new_session = true,
            "--config" | "--cwd" | "-d" | "--command" | "-e" | "--geometry" | "--title" | "--class" | "--app-id" | "--session" | "-s" | "--kill-session" | "--rename-session" => {
                let val = match inline {
                    Some(v) => v,
                    None => {
                        if i + 1 < args.len() {
                            i += 1;
                            args[i].clone()
                        } else {
                            eprintln!("vesper: {} requires a value", flag);
                            eprintln!("{}", usage());
                            std::process::exit(2);
                        }
                    }
                };
                match flag {
                    "--config" => config = Some(val),
                    "--cwd" | "-d" => cwd = Some(val),
                    "--command" | "-e" => command = Some(val),
                    "--title" => title = Some(val),
                    "--class" | "--app-id" => app_id = Some(val),
                    "--session" | "-s" => session = Some(val),
                    "--kill-session" => kill_session = Some(val),
                    "--rename-session" => rename_session = Some(val),
                    "--geometry" => match parse_geometry(&val) {
                        Some(g) => geometry = Some(g),
                        None => {
                            eprintln!("vesper: invalid geometry `{}` (want WxH, min 200x100)", val);
                            std::process::exit(2);
                        }
                    },
                    _ => unreachable!(),
                }
            }
            _ => {
                eprintln!("vesper: unknown argument `{}`", raw);
                eprintln!("{}", usage());
                std::process::exit(2);
            }
        }
        i += 1;
    }
    if let Some(s) = &session {
        if s.trim().is_empty() {
            eprintln!("vesper: --session requires a non-empty name");
            std::process::exit(2);
        }
    }
    if daemon {
        if let Err(e) = session::daemon_main() {
            eprintln!("vesper: daemon: {}", e);
            std::process::exit(1);
        }
        return;
    }
    if list_sessions {
        match session::list_sessions_default() {
            Ok(list) if list.is_empty() => println!("no sessions"),
            Ok(list) => {
                for l in list {
                    println!("{}", l);
                }
            }
            Err(e) => {
                eprintln!("vesper: session daemon unavailable: {}", e);
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some(spec) = rename_session {
        let (old, new) = match parse_rename_spec(&spec) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("vesper: {}", e);
                std::process::exit(2);
            }
        };
        match session::rename_session(&old, &new) {
            Ok(true) => println!("renamed {} -> {}", old, new),
            Ok(false) => {
                eprintln!("vesper: rename failed for {}", old);
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("vesper: session daemon unavailable: {}", e);
                std::process::exit(1);
            }
        }
        return;
    }
    if new_session && session.is_none() {
        session = Some(format!("s{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)));
    }
    if let Some(name) = kill_session {
        if name.trim().is_empty() {
            eprintln!("vesper: --kill-session requires a non-empty name");
            std::process::exit(2);
        }
        match session::kill_session(&name) {
            Ok(true) => println!("killed {}", name),
            Ok(false) => {
                eprintln!("vesper: session not found: {}", name);
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("vesper: session daemon unavailable: {}", e);
                std::process::exit(1);
            }
        }
        return;
    }
    if theme_preview {
        print_theme_previews();
        return;
    }
    if check_config {
        let cfg = config::Config::load_with(config.as_deref(), cwd.as_deref(), command.as_deref());
        if cfg.diagnostics.is_empty() {
            println!("config OK");
            return;
        }
        std::process::exit(1);
    }
    if let Err(e) = wayland::run_with(
        config.as_deref(),
        cwd.as_deref(),
        command.as_deref(),
        geometry,
        fullscreen,
        title.as_deref(),
        app_id.as_deref(),
        restore,
        session.as_deref(),
    ) {
        eprintln!("vesper: {}", e);
        std::process::exit(1);
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_spec_validation() {
        assert_eq!(parse_rename_spec("old=new"), Ok(("old".into(), "new".into())));
        assert_eq!(parse_rename_spec(" old = new "), Ok(("old".into(), "new".into())));
        assert_eq!(parse_rename_spec("a=b=c").unwrap(), ("a".into(), "b=c".into()));
        assert!(parse_rename_spec("old").is_err());
        assert!(parse_rename_spec("=new").is_err());
        assert!(parse_rename_spec("old=").is_err());
        assert!(parse_rename_spec("same=same").is_err());
    }
}
