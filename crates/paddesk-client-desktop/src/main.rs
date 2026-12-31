#[cfg(windows)]
mod decoder;
#[cfg(windows)]
mod desktop;
#[cfg(windows)]
mod renderer;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    desktop::run()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("paddesk-client-desktop requires Windows");
    std::process::ExitCode::FAILURE
}
