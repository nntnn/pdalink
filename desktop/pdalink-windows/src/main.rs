#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod profile;
#[cfg(windows)]
mod proxy;
#[cfg(windows)]
mod ring;
#[cfg(windows)]
mod runtime;
#[cfg(windows)]
mod tunnel;
#[cfg(windows)]
mod wlan;

#[cfg(windows)]
fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Err(error) = app::run(&args) {
        if args.is_empty() {
            app::show_error(&error.to_string());
        } else {
            eprintln!("{error}");
        }
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("pdalink-windows requires Windows");
}
