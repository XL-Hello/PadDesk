#[cfg(windows)]
mod engine;
#[cfg(windows)]
mod video;

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Backend {
    Vdd,
    Mirror,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Source {
    Desktop,
    Synthetic,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Codec {
    Hevc,
    H264,
}

#[cfg(windows)]
impl From<Codec> for paddesk_protocol::CodecId {
    fn from(value: Codec) -> Self {
        match value {
            Codec::Hevc => Self::Hevc,
            Codec::H264 => Self::H264,
        }
    }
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
    #[arg(long, value_enum, default_value = "h264")]
    codec: Codec,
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
}

#[cfg(windows)]
#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> anyhow::Result<()> {
    use clap::Parser;
    engine::run(Args::parse()).await
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("paddesk-host requires Windows");
    std::process::ExitCode::FAILURE
}
