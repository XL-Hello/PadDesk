#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![allow(
    non_snake_case,
    reason = "The portable executable is named PadDesk-Host"
)]

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod driver;
#[cfg(windows)]
mod state;

#[cfg(windows)]
fn main() {
    app::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("PadDesk Host requires Windows.");
    std::process::exit(1);
}
