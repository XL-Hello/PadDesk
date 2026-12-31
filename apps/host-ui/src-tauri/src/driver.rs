use std::{
    collections::BTreeSet,
    env, fs, io,
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
};

use paddesk_display::{VddBackend, VirtualDisplayBackend};
use paddesk_host::BackendProbeInfo;
use serde::Serialize;
use windows::{
    core::{w, PCWSTR, PWSTR},
    Win32::{
        Foundation::{CloseHandle, LocalFree, ERROR_ALREADY_EXISTS, HANDLE, HLOCAL, WAIT_OBJECT_0},
        Security::{
            Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorW,
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CreateDirectoryW, CreateFileW, FileAttributeTagInfo, GetFileInformationByHandleEx,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
            READ_CONTROL,
        },
        System::{
            Com::CoTaskMemFree,
            SystemInformation::GetSystemDirectoryW,
            Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE},
        },
        UI::{
            Shell::{
                FOLDERID_ProgramData, IsUserAnAdmin, SHGetKnownFolderPath, ShellExecuteExW,
                KF_FLAG_DEFAULT, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
            },
            WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, SW_HIDE, SW_SHOWNORMAL},
        },
    },
};

pub const ELEVATED_INSTALL: &str = "--install-vdd-elevated";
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

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: This wrapper owns the non-inherited handle returned by Win32.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct LocalAllocation(HLOCAL);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: The security API allocated this pointer with LocalAlloc.
        let _ = unsafe { LocalFree(Some(self.0)) };
    }
}

fn wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

fn system_directory() -> Result<PathBuf, String> {
    let mut path = [0; 260];
    // SAFETY: The length is taken from the live, writable buffer.
    let length = unsafe { GetSystemDirectoryW(Some(&mut path)) } as usize;
    if length == 0 || length >= path.len() {
        return Err("无法定位 Windows 系统目录".into());
    }
    Ok(std::ffi::OsString::from_wide(&path[..length]).into())
}

pub fn install() -> Result<(), String> {
    let exe = wide(env::current_exe().map_err(|error| error.to_string())?);
    let parameters = wide(ELEVATED_INSTALL);
    let directory = wide(system_directory()?);
    let mut launch = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        lpDirectory: PCWSTR(directory.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: All strings are NUL-terminated and live through the synchronous launch.
    unsafe { ShellExecuteExW(&mut launch) }
        .map_err(|error| format!("无法启动管理员驱动安装程序：{error}"))?;
    if launch.hProcess.is_invalid() {
        return Err("无法取得驱动安装进程".into());
    }
    let process = OwnedHandle(launch.hProcess);
    let mut code = 0;
    // SAFETY: The process handle remains valid through the wait and exit-code query.
    unsafe {
        if WaitForSingleObject(process.0, INFINITE) != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error().to_string());
        }
        GetExitCodeProcess(process.0, &mut code).map_err(|error| error.to_string())?;
    }
    if code == 0 {
        Ok(())
    } else {
        Err(format!("驱动安装未完成（退出代码 {code}）"))
    }
}

const STAGE_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

fn open_install_directory(path: &Path) -> Result<OwnedHandle, String> {
    let path_w = wide(path);
    let sddl = wide(STAGE_SDDL);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: The descriptor out pointer is writable and the input string is NUL-terminated.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .map_err(|error| error.to_string())?;
    let _descriptor = LocalAllocation(HLOCAL(descriptor.0));
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: The descriptor and path remain valid for this atomic directory creation.
    match unsafe { CreateDirectoryW(PCWSTR(path_w.as_ptr()), Some(&attributes)) } {
        Ok(()) => {}
        Err(error) if error.code() == ERROR_ALREADY_EXISTS.to_hresult() => {}
        Err(error) => return Err(format!("无法创建安全目录 {}：{error}", path.display())),
    }
    // SAFETY: The path buffer is valid. Open the directory itself and deny rename/delete while using it.
    let directory = OwnedHandle(
        unsafe {
            CreateFileW(
                PCWSTR(path_w.as_ptr()),
                READ_CONTROL.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .map_err(|error| format!("无法打开安全目录 {}：{error}", path.display()))?,
    );
    let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: The live directory handle and exact-size tag buffer are valid.
    unsafe {
        GetFileInformationByHandleEx(
            directory.0,
            FileAttributeTagInfo,
            (&mut tag as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    }
    .map_err(|error| error.to_string())?;
    if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(format!("安装目录包含重解析点：{}", path.display()));
    }
    let security = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut actual = PSECURITY_DESCRIPTOR::default();
    // SAFETY: The open directory handle identifies this exact object and the out pointer is writable.
    unsafe {
        GetSecurityInfo(
            directory.0,
            SE_FILE_OBJECT,
            security,
            None,
            None,
            None,
            None,
            Some(&mut actual),
        )
    }
    .ok()
    .map_err(|error| error.to_string())?;
    let _actual = LocalAllocation(HLOCAL(actual.0));
    let mut rendered = PWSTR::null();
    // SAFETY: The security descriptor remains owned here and the output points to a writable PWSTR.
    unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            actual,
            SDDL_REVISION_1,
            security,
            &mut rendered,
            None,
        )
    }
    .map_err(|error| error.to_string())?;
    let _rendered = LocalAllocation(HLOCAL(rendered.0.cast()));
    // SAFETY: Win32 returned a live NUL-terminated SDDL string.
    let rendered = unsafe { rendered.to_string() }.map_err(|error| error.to_string())?;
    if rendered.replacen("D:PAI(", "D:P(", 1) != STAGE_SDDL {
        return Err(format!("安装目录的所有者或权限不安全：{}", path.display()));
    }
    Ok(directory)
}

pub fn install_elevated() -> Result<(), String> {
    // SAFETY: Checks membership of the caller's current token and takes no pointers.
    if !unsafe { IsUserAnAdmin() }.as_bool() {
        return Err("请通过控制面板授权管理员权限".into());
    }
    // SAFETY: The known-folder ID is static. On success the shell allocates the NUL-terminated result.
    let program_data =
        unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramData, KF_FLAG_DEFAULT, None) }
            .map_err(|error| error.to_string())?;
    // SAFETY: Read the returned path while its allocation remains live, then free it once.
    let root = unsafe {
        let path = std::ffi::OsString::from_wide(program_data.as_wide());
        CoTaskMemFree(Some(program_data.0.cast()));
        PathBuf::from(path).join("PadDesk")
    };
    let _root_handle = open_install_directory(&root)?;
    let install_root = root.join("vdd-install");
    let _install_handle = open_install_directory(&install_root)?;
    let stage = tempfile::Builder::new()
        .prefix("stage-")
        .tempdir_in(install_root)
        .map_err(|error| error.to_string())?;
    for &(name, bytes) in DRIVER_FILES {
        fs::write(stage.path().join(name), bytes).map_err(|error| error.to_string())?;
    }

    let system = system_directory()?;
    let windows = system.parent().ok_or("无法定位 Windows 目录")?;
    let powershell = system.join(r"WindowsPowerShell\v1.0\powershell.exe");
    let result = Command::new(powershell)
        .creation_flags(CREATE_NO_WINDOW)
        .current_dir(stage.path())
        .env_clear()
        .env("SystemRoot", windows)
        .env("windir", windows)
        .env("PATH", &system)
        .env(
            "PSModulePath",
            system.join(r"WindowsPowerShell\v1.0\Modules"),
        )
        .env("TEMP", stage.path())
        .env("TMP", stage.path())
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(stage.path().join(SCRIPT))
        .args(["-Silent", "-NoElevate"])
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

pub fn open_display_settings() -> Result<(), String> {
    let mut launch = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        lpVerb: w!("open"),
        lpFile: w!("ms-settings:display"),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: Static UTF-16 NUL-terminated strings remain valid for the ShellExecuteExW call.
    unsafe { ShellExecuteExW(&mut launch) }
        .map_err(|error| format!("无法打开 Windows 系统屏幕设置：{error}"))
}

pub fn show_install_error(error: &str) {
    let message = wide(error);
    // SAFETY: Both strings are NUL-terminated and remain valid until the modal dialog closes.
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(message.as_ptr()),
            w!("PadDesk 驱动安装失败"),
            MB_ICONERROR,
        )
    };
}
