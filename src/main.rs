mod config;
mod font;
mod input;
mod pty;
mod render;
mod term;
mod wayland;

fn main() {
    if let Err(e) = wayland::run() {
        eprintln!("wisp: {}", e);
        std::process::exit(1);
    }
}
