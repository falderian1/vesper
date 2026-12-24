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
mod tree;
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
    )
}

fn parse_geometry(v: &str) -> Option<(i32, i32)> {
    let (w, h) = v.split_once(['x', 'X'])?;
    let (w, h) = (w.trim().parse::<i32>().ok()?, h.trim().parse::<i32>().ok()?);
    (w >= 200 && h >= 100).then_some((w, h))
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
    let mut restore = false;
    let mut i = 0usize;
    while i < args.len() {
        let raw = &args[i];
        let (flag, inline) = match raw.split_once('=') {
            Some((f, v)) if matches!(f, "--config" | "--cwd" | "--command" | "--geometry" | "--title" | "--class" | "--app-id") => (f, Some(v.to_string())),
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
            "--restore" => restore = true,
            "--config" | "--cwd" | "-d" | "--command" | "-e" | "--geometry" | "--title" | "--class" | "--app-id" => {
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
    ) {
        eprintln!("vesper: {}", e);
        std::process::exit(1);
    }
}
