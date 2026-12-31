use std::{
    collections::BTreeSet,
    env, fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};

use paddesk_display::{VddBackend, VirtualDisplayBackend};
use paddesk_host::BackendProbeInfo;
use serde::Serialize;

const SCRIPT: &str = "install-vdd.ps1";
const DRIVER_FILES: &[(&str, &[u8])] = &[
    (
        SCRIPT,
        include_bytes!("../../../../drivers/vdd/install-vdd.ps1"),
    ),
    (
        "MttVDD.inf",
        include_bytes!("../../../../drivers/vdd/MttVDD.inf"),
    ),
    (
        "MttVDD.dll",
        include_bytes!("../../../../drivers/vdd/MttVDD.dll"),
    ),
    (
        "MttVDD.cat",
        include_bytes!("../../../../drivers/vdd/MttVDD.cat"),
    ),
    (
        "vdd_settings.xml",
        include_bytes!("../../../../drivers/vdd/vdd_settings.xml"),
    ),
];
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Diagnostics {
    installed_version: Option<String>,
    supported_version: Option<&'static str>,
    pipe_connected: Option<bool>,
    pipe_status: Option<String>,
    resolution_count: Option<usize>,
    detail: Option<String>,
}

impl Diagnostics {
    pub fn from_probe(info: Option<&BackendProbeInfo>, error: Option<String>) -> Self {
        let Some(info) = info else {
            return Self {
                detail: error,
                ..Self::default()
            };
        };
        Self {
            installed_version: info.installed_driver_version.clone(),
            supported_version: info.supported_driver_version,
            pipe_connected: info
                .pipe_status
                .as_deref()
                .map(|status| status.eq_ignore_ascii_case("PING sent, reply: PONG")),
            pipe_status: info.pipe_status.clone(),
            resolution_count: info.settings.as_ref().map(|settings| {
                settings
                    .modes
                    .iter()
                    .map(|mode| (mode.width, mode.height))
                    .collect::<BTreeSet<_>>()
                    .len()
            }),
            detail: info.settings_error.clone().or(error),
        }
    }

    pub fn probe() -> Self {
        match VddBackend::default().probe() {
            Ok(info) => Self::from_probe(Some(&info), None),
            Err(error) => Self::from_probe(None, Some(error.to_string())),
        }
    }
}

fn package_at(directory: &Path) -> Option<Vec<(&'static str, Vec<u8>)>> {
    DRIVER_FILES
        .iter()
        .map(|&(name, embedded)| {
            let bytes = fs::read(directory.join(name)).ok()?;
            (bytes == embedded).then_some((name, bytes))
        })
        .collect()
}

pub fn install() -> Result<(), String> {
    let exe = env::current_exe().map_err(|error| error.to_string())?;
    let local_package = exe
        .ancestors()
        .skip(1)
        .map(|directory| directory.join("drivers").join("vdd"))
        .find_map(|directory| package_at(&directory));

    // Copy the verified bytes into a fresh directory before running the
    // elevated installer, which reads its companion files from that directory.
    let stage = tempfile::Builder::new()
        .prefix("paddesk-vdd-")
        .tempdir()
        .map_err(|error| error.to_string())?;
    let files = local_package.unwrap_or_else(|| {
        DRIVER_FILES
            .iter()
            .map(|&(name, bytes)| (name, bytes.to_vec()))
            .collect()
    });
    for (name, bytes) in files {
        fs::write(stage.path().join(name), bytes).map_err(|error| error.to_string())?;
    }

    let powershell = PathBuf::from(env::var_os("SystemRoot").ok_or("无法定位 Windows 目录")?)
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    // The vendored script handles UAC and waits for the elevated process.
    let result = Command::new(powershell)
        .creation_flags(CREATE_NO_WINDOW)
        .current_dir(stage.path())
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(stage.path().join(SCRIPT))
        .arg("-Silent")
        .output()
        .map_err(|error| format!("无法启动驱动安装程序：{error}"))?;
    if result.status.success() {
        Ok(())
    } else {
        let detail = String::from_utf8_lossy(&result.stderr);
        Err(format!(
            "驱动安装未完成（{}）。{}",
            result.status,
            detail.trim()
        ))
    }
}
