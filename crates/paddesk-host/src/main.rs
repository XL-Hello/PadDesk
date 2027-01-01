#[cfg(windows)]
use paddesk_host::{
    load_app_settings, start_host, AccelerationPriority, Backend, CodecPolicy, CodecPreference,
    HostConfig, Source,
};

#[cfg(windows)]
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Codec {
    Hevc,
    H264,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Accel {
    GpuFirst,
    CpuHwFirst,
    SoftwareOnly,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Preference {
    AutoHevcFirst,
    H264First,
}

#[cfg(windows)]
#[derive(clap::Parser)]
struct Args {
    #[arg(long, default_value = "0.0.0.0:47890")]
    bind: std::net::SocketAddr,
    #[arg(long, value_enum, default_value = "vdd")]
    backend: Backend,
    #[arg(long, value_enum, default_value = "desktop")]
    source: Source,
    /// Legacy codec preference. --codec-preference takes precedence.
    #[arg(long, value_enum)]
    codec: Option<Codec>,
    #[arg(long, value_enum, default_value = "gpu-first")]
    accel: Accel,
    #[arg(long, value_enum)]
    codec_preference: Option<Preference>,
    #[arg(long)]
    no_auto_fallback: bool,
    #[arg(long, default_value_t = 1920)]
    width: u16,
    #[arg(long, default_value_t = 1200)]
    height: u16,
    #[arg(long, default_value_t = 60)]
    hz: u16,
    #[arg(long, default_value_t = 8)]
    grace_secs: u64,
    /// Approve opted-in loopback clients automatically.
    #[arg(long)]
    auto_trust: bool,
    #[arg(long)]
    dry_run_input: bool,
    /// Optional directory for this host's certificate and peer pins.
    #[arg(long)]
    state_dir: Option<std::path::PathBuf>,
    #[arg(long)]
    no_lan: bool,
    #[arg(long)]
    no_usb: bool,
}

#[cfg(windows)]
#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> anyhow::Result<()> {
    use clap::Parser;
    use std::io::Write;

    let args = Args::parse();
    let codec_policy = CodecPolicy {
        acceleration_priority: match args.accel {
            Accel::GpuFirst => AccelerationPriority::GpuFirst,
            Accel::CpuHwFirst => AccelerationPriority::CpuHardwareFirst,
            Accel::SoftwareOnly => AccelerationPriority::SoftwareOnly,
        },
        codec_preference: match (args.codec_preference, args.codec) {
            (Some(Preference::H264First), _) | (None, Some(Codec::H264)) => {
                CodecPreference::H264First
            }
            _ => CodecPreference::AutoHevcFirst,
        },
        auto_fallback: !args.no_auto_fallback,
    };
    let (pairing, mut pins) = tokio::sync::mpsc::channel(8);
    let mut config = HostConfig {
        bind: args.bind,
        enable_lan: !args.no_lan,
        enable_usb: !args.no_usb,
        backend: args.backend,
        display_placement: Default::default(),
        source: args.source,
        codec: codec_policy.codec_preference.codecs()[0],
        codec_policy,
        width: args.width,
        height: args.height,
        hz: args.hz,
        grace_secs: args.grace_secs,
        auto_trust: args.auto_trust,
        dry_run_input: args.dry_run_input,
        state_dir: args.state_dir,
        require_pairing_approval: false,
        pairing_requests: Some(pairing),
    };
    config.display_placement =
        load_app_settings(&config.state_directory().join("app_settings.toml")).display_placement;
    let (host, mut events) = start_host(config).await?;
    if let Some(port) = host.snapshot().listen_port {
        println!(
            "listening {}",
            std::net::SocketAddr::new(args.bind.ip(), port)
        );
        std::io::stdout().flush()?;
    }
    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            result = &mut stop => {
                let cleanup = host.shutdown().await;
                result?;
                return cleanup;
            }
            changed = events.changed() => {
                changed?;
                if !events.borrow_and_update().running {
                    return host.shutdown().await;
                }
            }
            Some(request) = pins.recv() => {
                println!("Pairing PIN for {}: {}", request.device_name.escape_default(), request.pin);
                std::io::stdout().flush()?;
            }
        }
    }
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("paddesk-host requires Windows");
    std::process::ExitCode::FAILURE
}
