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
    let mut args = std::env::args_os().skip(1);
    if let Some(mode) = args
        .next()
        .as_deref()
        .and_then(driver::InstallMode::from_arg)
    {
        let pipe = args.next();
        let (code, detail) =
            driver::install_elevated(mode).unwrap_or_else(|error| (1, Some(error)));
        driver::report_install_result(pipe.as_deref(), code, detail.as_deref());
        std::process::exit(code as i32);
    }
    app::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("PadDesk Host requires Windows.");
    std::process::exit(1);
}
