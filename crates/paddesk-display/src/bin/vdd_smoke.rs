#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("vdd-smoke requires Windows");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    match windows_smoke::run(std::env::args().skip(1)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("vdd-smoke: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
mod windows_smoke {
    use paddesk_display::{
        display_outputs, DisplayModeSpec, Orientation, RelativePlacement, VddBackend,
        VirtualDisplayBackend,
    };
    use std::{error::Error, path::PathBuf, time::Duration};

    const USAGE: &str = "Usage: vdd-smoke [--settings PATH] (--probe | --cleanup | --cycle [--width N] [--height N] [--hz N] [--hold-secs N] [--placement right|left|above|below|mirror] [--orientation landscape|portrait|flipped|portrait-flipped])";

    pub fn run(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
        let mut operation = None;
        let mut settings = None;
        let mut mode = DisplayModeSpec {
            width: 1920,
            height: 1200,
            refresh_hz: 60,
            orientation: Orientation::Landscape,
            scale_percent: 100,
        };
        let mut placement = RelativePlacement::RightOfPrimary;
        let mut hold = Duration::from_secs(2);
        let mut cycle_options = false;
        while let Some(arg) = args.next() {
            let value = || format!("missing value for {arg}");
            match arg.as_str() {
                "--help" | "-h" => {
                    println!("{USAGE}");
                    return Ok(());
                }
                "--probe" | "--cleanup" | "--cycle" => {
                    if operation.replace(arg).is_some() {
                        return Err(format!("choose one operation\n{USAGE}").into());
                    }
                }
                "--settings" => settings = Some(PathBuf::from(args.next().ok_or_else(value)?)),
                "--width" | "--height" | "--hz" | "--hold-secs" => {
                    cycle_options = true;
                    let number = args.next().ok_or_else(value)?.parse::<u32>()?;
                    match arg.as_str() {
                        "--width" => mode.width = number,
                        "--height" => mode.height = number,
                        "--hz" => mode.refresh_hz = number,
                        _ => hold = Duration::from_secs(u64::from(number)),
                    }
                }
                "--placement" => {
                    cycle_options = true;
                    placement = match args.next().ok_or_else(value)?.as_str() {
                        "right" => RelativePlacement::RightOfPrimary,
                        "left" => RelativePlacement::LeftOfPrimary,
                        "above" => RelativePlacement::AbovePrimary,
                        "below" => RelativePlacement::BelowPrimary,
                        "mirror" => RelativePlacement::Mirror,
                        other => return Err(format!("unknown placement {other}").into()),
                    };
                }
                "--orientation" => {
                    cycle_options = true;
                    mode.orientation = match args.next().ok_or_else(value)?.as_str() {
                        "landscape" => Orientation::Landscape,
                        "portrait" => Orientation::Portrait,
                        "flipped" => Orientation::Flipped,
                        "portrait-flipped" => Orientation::PortraitFlipped,
                        other => return Err(format!("unknown orientation {other}").into()),
                    };
                }
                _ => return Err(format!("unknown argument {arg}\n{USAGE}").into()),
            }
        }

        if cycle_options && operation.as_deref() != Some("--cycle") {
            return Err("display mode options require --cycle".into());
        }
        let mut backend = settings.map(VddBackend::new).unwrap_or_default();
        match operation.as_deref() {
            Some("--probe") => {
                let probe = backend.probe()?;
                println!(
                    "{} (installed driver {}, supported driver {}) available={}",
                    probe.backend_id,
                    probe
                        .installed_driver_version
                        .as_deref()
                        .unwrap_or("unknown"),
                    probe.supported_driver_version.unwrap_or_default(),
                    probe.available
                );
                println!(
                    "Pipe {}: {}",
                    probe.pipe_path.unwrap_or_default(),
                    probe.pipe_status.as_deref().unwrap_or_default()
                );
                println!("XML {}", probe.settings_path.unwrap_or_default().display());
                if let Some(settings) = probe.settings {
                    println!(
                        "XML: {} modes, monitor count {:?}, hardware cursor={}, alpha cursor={}",
                        settings.modes.len(),
                        settings.monitor_count,
                        settings.hardware_cursor,
                        settings.alpha_cursor_support
                    );
                }
                if let Some(error) = probe.settings_error {
                    println!("XML error: {error}");
                }
                for output in probe.outputs {
                    let handle = output.handle;
                    println!(
                        "{} {} {:?} LUID {:?} target {} bounds {:?} {} / {} Hz primary={}",
                        handle.backend_id,
                        handle.gdi_device_name,
                        output.friendly_name,
                        handle.adapter_luid,
                        handle.target_id,
                        handle.virtual_bounds,
                        output.refresh_hz.0,
                        output.refresh_hz.1,
                        output.primary
                    );
                    println!(
                        "  adapter={} monitor={}",
                        output.adapter_device_path, output.monitor_device_path
                    );
                }
            }
            Some("--cleanup") => println!(
                "Reclaimed {} orphaned VDD display(s)",
                backend.cleanup_orphans()?
            ),
            Some("--cycle") => {
                let reclaimed = backend.cleanup_orphans()?;
                if reclaimed > 0 {
                    println!("Reclaimed {reclaimed} orphaned VDD display(s) before attach");
                }
                let handle = backend.attach_and_configure(&mode, placement)?;
                println!(
                    "Active {} LUID {:?} target {} bounds {:?} at {} Hz ({:?})",
                    handle.gdi_device_name,
                    handle.adapter_luid,
                    handle.target_id,
                    handle.virtual_bounds,
                    mode.refresh_hz,
                    mode.orientation
                );
                std::thread::sleep(hold);
                backend.detach_and_reclaim(&handle)?;
                let remaining = display_outputs()?
                    .into_iter()
                    .filter(|output| output.handle.backend_id == handle.backend_id)
                    .count();
                if remaining != 0 {
                    return Err(
                        format!("{remaining} MttVDD output(s) still active after reclaim").into(),
                    );
                }
                println!(
                    "Reclaimed {}. Active MttVDD outputs: {remaining}",
                    handle.gdi_device_name
                );
            }
            _ => return Err(USAGE.into()),
        }
        Ok(())
    }
}
