#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod proxy;
#[cfg(windows)]
mod wlan;

#[cfg(windows)]
fn main() {
    if let Err(error) = app::run() {
        app::show_error(&error.to_string());
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("pdalink-windows requires Windows");
}
