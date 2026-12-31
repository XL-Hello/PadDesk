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
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(driver::ELEVATED_INSTALL))
    {
        if let Err(error) = driver::install_elevated() {
            driver::show_install_error(&error);
            std::process::exit(1);
        }
        return;
    }
    app::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("PadDesk Host requires Windows.");
    std::process::exit(1);
}
