#![cfg(windows)]

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use paddesk_codec::CodecTier;

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for<T>(timeout: Duration, mut poll: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(result) = poll() {
            return Some(result);
        }
        thread::sleep(Duration::from_millis(20));
    }
    None
}

fn log(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn hardware_loopback_cursor_input_and_grace_reclaim() {
    let client_bin = PathBuf::from(env!("CARGO_BIN_EXE_paddesk-client-desktop"));
    // Cargo builds the viewer's executable for its integration test. Build
    // the sibling host explicitly so a stale binary cannot give a false pass.
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(|path| workspace.join(path))
        .unwrap_or_else(|| workspace.join("target"));
    let output = Command::new(env!("CARGO"))
        .args(["build", "-p", "paddesk-host", "--target-dir"])
        .arg(&target_dir)
        .current_dir(workspace)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "Host build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let host_bin = target_dir.join("debug/paddesk-host.exe");

    let dir = tempfile::tempdir().unwrap();
    let host_log = dir.path().join("host.log");
    let client_log = dir.path().join("client.log");
    let csv = dir.path().join("frames.csv");
    let host_stdout = File::create(&host_log).unwrap();
    let host_stderr = host_stdout.try_clone().unwrap();
    let mut host = Process(
        Command::new(host_bin)
            .args([
                "--bind",
                "127.0.0.1:0",
                "--backend",
                "mirror",
                "--source",
                "synthetic",
                "--dry-run-input",
                "--auto-trust",
                "--grace-secs",
                "1",
                "--width",
                "640",
                "--height",
                "400",
                "--hz",
                "60",
                "--codec",
                "h264",
            ])
            .arg("--state-dir")
            .arg(dir.path().join("host"))
            .stdout(Stdio::from(host_stdout))
            .stderr(Stdio::from(host_stderr))
            .spawn()
            .unwrap(),
    );
    let address = wait_for(Duration::from_secs(8), || {
        log(&host_log)
            .lines()
            .find_map(|line| line.strip_prefix("listening ").map(str::to_owned))
    })
    .unwrap_or_else(|| panic!("host did not listen: {}", log(&host_log)));
    let client_stdout = File::create(&client_log).unwrap();
    let client_stderr = client_stdout.try_clone().unwrap();
    let mut client = Process(
        Command::new(client_bin)
            .args([
                "--connect",
                &address,
                "--benchmark",
                "--frames",
                "60",
                "--width",
                "640",
                "--height",
                "400",
                "--hz",
                "60",
                "--codec",
                "h264",
            ])
            .arg("--state-dir")
            .arg(dir.path().join("client"))
            .arg("--csv-out")
            .arg(&csv)
            .stdout(Stdio::from(client_stdout))
            .stderr(Stdio::from(client_stderr))
            .spawn()
            .unwrap(),
    );
    let status = wait_for(Duration::from_secs(45), || client.0.try_wait().unwrap())
        .unwrap_or_else(|| panic!("client timed out: {}\n{}", log(&client_log), log(&host_log)));
    let disconnect = Instant::now();
    let output = log(&client_log);
    assert!(status.success(), "{output}\n{}", log(&host_log));
    assert!(
        output.contains("hardware decoder") && output.contains("decoded frames=60"),
        "{output}"
    );
    assert!(
        output.contains("cursor_shape=true") && !output.contains("cursor_moves=0"),
        "{output}"
    );
    assert!(output.contains("rtt_ms samples="), "{output}");
    let data = log(&csv);
    let mut rows = data.lines();
    assert_eq!(
        rows.next(),
        Some("frame_id,capture_ts_us,recv_ts_us,decode_ms,present_ms,bytes,is_keyframe")
    );
    let mut previous = None;
    let mut idrs = 0;
    assert_eq!(
        rows.inspect(|row| {
            let fields: Vec<_> = row.split(',').collect();
            assert_eq!(fields.len(), 7);
            let id = fields[0].parse::<u32>().unwrap();
            assert!(previous.is_none_or(|prev| id > prev));
            previous = Some(id);
            assert!(fields[1].parse::<u32>().is_ok());
            assert!(fields[2].parse::<u64>().is_ok());
            assert!(fields[3].parse::<f64>().unwrap() >= 0.);
            assert!(fields[4].is_empty());
            assert!(fields[5].parse::<usize>().unwrap() > 0);
            idrs += usize::from(fields[6] == "1");
        })
        .count(),
        60
    );
    assert!(idrs > 0);
    let reclaimed = wait_for(Duration::from_secs(5), || {
        let output = log(&host_log);
        output.contains("display reclaimed").then_some(output)
    })
    .unwrap_or_else(|| panic!("host did not reclaim the mirror lease: {}", log(&host_log)));
    assert!(
        disconnect.elapsed() >= Duration::from_millis(700),
        "{reclaimed}"
    );
    let hardware_encoder = reclaimed.lines().any(|line| {
        line.starts_with("hardware encoder ")
            || (line.starts_with("encoder ")
                && [CodecTier::DiscreteGpu, CodecTier::IntegratedGpu]
                    .iter()
                    .any(|tier| line.ends_with(&format!("(H264, {})", tier.label()))))
    });
    assert!(
        reclaimed.contains("display attached") && hardware_encoder,
        "{reclaimed}"
    );
    assert!(reclaimed.contains("dry-run input events=5"), "{reclaimed}");
    assert!(host.0.try_wait().unwrap().is_none());
    eprintln!("{output}\n{reclaimed}");
}
