#![allow(non_upper_case_globals)]
mod config;
mod font;
mod input;
mod math;
mod pty;
mod render;
mod smart;
mod syscolor;
mod term;
mod url;
mod wayland;

fn usage() -> &'static str {
    concat!(
        "Usage: wisp [OPTIONS]\n\n",
        "Options:\n",
        "  -h, --help              Show this help\n",
        "  -V, --version           Show version\n",
        "      --config PATH       Config file (empty disables; overrides WISP_CONFIG)\n",
        "  -d, --cwd PATH          Working directory for the spawned shell\n",
        "  -e, --command CMD       Run CMD via shell -c in the initial pane\n",
        "      --geometry WxH      Initial window size in logical pixels\n",
        "      --fullscreen        Start fullscreen\n",
        "      --title TITLE       Window title override\n",
        "      --class CLASS       Wayland app_id / window class\n",
        "      --check-config      Validate configuration and exit\n",
    )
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
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "-h" | "--help" => {
                print!("{}", usage());
                return;
            }
            "-V" | "--version" => {
                println!("wisp {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--fullscreen" => fullscreen = true,
            "--check-config" => check_config = true,
            "--config" | "--cwd" | "-d" | "--command" | "-e" | "--geometry" | "--title" | "--class" | "--app-id" => {
                let val = if i + 1 < args.len() {
                    i += 1;
                    args[i].clone()
                } else {
                    eprintln!("wisp: {} requires a value", a);
                    eprintln!("{}", usage());
                    std::process::exit(2);
                };
                match a.as_str() {
                    "--config" => config = Some(val),
                    "--cwd" | "-d" => cwd = Some(val),
                    "--command" | "-e" => command = Some(val),
                    "--title" => title = Some(val),
                    "--class" | "--app-id" => app_id = Some(val),
                    "--geometry" => match val.split_once(['x', 'X']) {
                        Some((w, h)) => match (w.parse::<i32>(), h.parse::<i32>()) {
                            (Ok(w), Ok(h)) if w >= 200 && h >= 100 => geometry = Some((w, h)),
                            _ => {
                                eprintln!("wisp: invalid geometry `{}` (want WxH, min 200x100)", val);
                                std::process::exit(2);
                            }
                        },
                        None => {
                            eprintln!("wisp: invalid geometry `{}` (want WxH)", val);
                            std::process::exit(2);
                        }
                    },
                    _ => {}
                }
            }
            _ if a.starts_with("--config=") => config = Some(a[9..].to_string()),
            _ if a.starts_with("--cwd=") => cwd = Some(a[6..].to_string()),
            _ if a.starts_with("--command=") => command = Some(a[10..].to_string()),
            _ if a.starts_with("--geometry=") => {
                let val = &a[11..];
                match val.split_once(['x', 'X']).and_then(|(w, h)| {
                    Some((w.parse::<i32>().ok()?, h.parse::<i32>().ok()?))
                }) {
                    Some((w, h)) if w >= 200 && h >= 100 => geometry = Some((w, h)),
                    _ => {
                        eprintln!("wisp: invalid geometry `{}` (want WxH, min 200x100)", val);
                        std::process::exit(2);
                    }
                }
            }
            _ if a.starts_with("--title=") => title = Some(a[8..].to_string()),
            _ if a.starts_with("--class=") => app_id = Some(a[8..].to_string()),
            _ if a.starts_with("--app-id=") => app_id = Some(a[9..].to_string()),
            _ => {
                eprintln!("wisp: unknown argument `{}`", a);
                eprintln!("{}", usage());
                std::process::exit(2);
            }
        }
        i += 1;
    }
    if check_config {
        let cfg = config::Config::load_with(config.as_deref(), cwd.as_deref(), command.as_deref());
        if cfg.diagnostics.is_empty() {
            println!("config OK");
            return;
        }
        for d in &cfg.diagnostics {
            eprintln!("wisp: config: {}", d);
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
    ) {
        eprintln!("wisp: {}", e);
        std::process::exit(1);
    }
}
