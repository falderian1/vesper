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
    )
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut command: Option<String> = None;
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
            "--config" | "--cwd" | "-d" | "--command" | "-e" => {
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
                    _ => command = Some(val),
                }
            }
            _ if a.starts_with("--config=") => config = Some(a[9..].to_string()),
            _ if a.starts_with("--cwd=") => cwd = Some(a[6..].to_string()),
            _ if a.starts_with("--command=") => command = Some(a[10..].to_string()),
            _ => {
                eprintln!("wisp: unknown argument `{}`", a);
                eprintln!("{}", usage());
                std::process::exit(2);
            }
        }
        i += 1;
    }
    if let Err(e) = wayland::run(config.as_deref(), cwd.as_deref(), command.as_deref()) {
        eprintln!("wisp: {}", e);
        std::process::exit(1);
    }
}
