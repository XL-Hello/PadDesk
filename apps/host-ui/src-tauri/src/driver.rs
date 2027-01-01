use std::{
    borrow::Cow,
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    fs, io,
    io::Write,
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::{Component, Path, PathBuf, Prefix},
    process::{Command, Output},
    time::{Duration, Instant},
};

use paddesk_display::{VddBackend, VirtualDisplayBackend};
use paddesk_host::BackendProbeInfo;
use serde::Serialize;
use windows::{
    core::{w, GUID, PCWSTR, PWSTR},
    Win32::{
        Foundation::{
            CloseHandle, LocalFree, ERROR_ALREADY_EXISTS, ERROR_CANCELLED, GENERIC_WRITE, HANDLE,
            HLOCAL, STILL_ACTIVE, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Globalization::{MultiByteToWideChar, CP_OEMCP},
        Security::{
            Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            GetTokenInformation, TokenUser, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        },
        Storage::FileSystem::{
            CreateDirectoryW, CreateFileW, FileAttributeTagInfo, GetFileInformationByHandleEx,
            MoveFileExW, ReadFile, WriteFile, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_SHARE_WRITE, MOVE_FILE_FLAGS, OPEN_EXISTING, PIPE_ACCESS_INBOUND,
            READ_CONTROL, SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT,
        },
        System::{
            Com::{
                CoCreateGuid, CoInitializeEx, CoTaskMemFree, CoUninitialize,
                COINIT_APARTMENTTHREADED,
            },
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
                GetNamedPipeClientProcessId, SetNamedPipeHandleState, PIPE_NOWAIT,
                PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE,
            },
            Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_SUBKEY_WOW6464KEY},
            SystemInformation::GetSystemDirectoryW,
            Threading::{
                GetCurrentProcess, GetExitCodeProcess, GetProcessId, OpenProcessToken,
                WaitForSingleObject,
            },
        },
        UI::{
            Shell::{
                FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_ProgramData, IsUserAnAdmin,
                SHGetKnownFolderPath, ShellExecuteExW, KF_FLAG_DEFAULT, SEE_MASK_NOASYNC,
                SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
            },
            WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, SW_HIDE, SW_SHOWNORMAL},
        },
    },
};

#[derive(Clone, Copy)]
pub enum InstallMode {
    Silent,
    Interactive,
    Repair,
}

impl InstallMode {
    const SILENT_ARG: &str = "--install-vdd-elevated";
    const INTERACTIVE_ARG: &str = "--install-vdd-interactive";
    const REPAIR_ARG: &str = "--repair-vdd-elevated";

    pub fn from_arg(arg: &OsStr) -> Option<Self> {
        match arg.to_str()? {
            Self::SILENT_ARG => Some(Self::Silent),
            Self::INTERACTIVE_ARG => Some(Self::Interactive),
            Self::REPAIR_ARG => Some(Self::Repair),
            _ => None,
        }
    }

    fn elevation_arg(self) -> &'static str {
        match self {
            Self::Silent => Self::SILENT_ARG,
            Self::Interactive => Self::INTERACTIVE_ARG,
            Self::Repair => Self::REPAIR_ARG,
        }
    }

    fn script_args(self) -> &'static [&'static str] {
        match self {
            Self::Silent => &["-NoElevate", "-Silent", "-AllowInteractiveFallback"],
            Self::Interactive => &["-NoElevate"],
            Self::Repair => &["-NoElevate", "-Silent", "-Repair"],
        }
    }
}

const STATUS_PIPE_PREFIX: &str = r"\\.\pipe\PadDeskVddStatus-";
const STATUS_LIMIT: usize = 8 * 1024;
const SCRIPT: &str = "install-vdd.ps1";
const INSTALL_SCRIPT: &[u8] = include_bytes!("../../../../drivers/vdd/install-vdd.ps1");
const DRIVER_FILES: &[(&str, &[u8])] = &[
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

const EXPORT_FILES: &[(&str, &[u8])] = &[
    (
        "README.md",
        concat!(
            "# PadDesk MttVDD 26.12.3.103 (Windows x64)\r\n\r\n",
            "本包包含由 SignPath Foundation 签名的 MttVDD 驱动包和独立的 PadDesk 配置文件。\r\n",
            "请按「手动安装说明.txt」通过设备管理器或 PadDesk 控制面板安装。\r\n\r\n",
            "## MIT License\r\n\r\n",
            include_str!("../../../../drivers/vdd/LICENSE"),
        ).as_bytes(),
    ),
    (
        "手动安装说明.txt",
        "\u{feff}PadDesk MttVDD 手动安装\r\n\r\n\
         1. 打开设备管理器，选择「操作 → 添加过时硬件」，手动选择「显示适配器 → 从磁盘安装」，\
         然后选择本目录的 MttVDD.inf。\r\n\
         2. 也可在 PadDesk Host 控制面板中选择「静默安装驱动」或「交互式安装」。\r\n\
         3. 也可自行安装官方 Virtual Display Driver。通过设备管理器或官方方式安装后，\
         请以管理员身份将本包的 vdd_settings.xml 复制到 C:\\VirtualDisplayDriver\\，或按需编辑该目录中的配置。\
         请保持目录和配置由管理员管理，普通用户只读。\r\n\r\n\
         如果 Windows 显示 SignPath Foundation 发布者确认，请核对发布者后确认安装。\
         Windows 提示重启时，请重启电脑。安装或更改配置后，在 PadDesk 中点击「重新检测」。\r\n"
            .as_bytes(),
    ),
];

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum InstallStatus {
    Ready,
    RebootRequired,
    PendingPipe,
    Cancelled,
    Failed,
    InProgress,
}

#[derive(Clone, Serialize)]
pub struct InstallResult {
    pub status: InstallStatus,
    pub detail: Option<String>,
}

impl InstallResult {
    fn from_exit(code: u32, detail: Option<String>) -> Self {
        let status = match code {
            0 => InstallStatus::Ready,
            2 => InstallStatus::RebootRequired,
            3 => InstallStatus::PendingPipe,
            4 => InstallStatus::Cancelled,
            _ => InstallStatus::Failed,
        };
        let detail = detail.or_else(|| {
            (status == InstallStatus::Failed).then(|| format!("驱动安装未完成（退出代码 {code}）"))
        });
        Self { status, detail }
    }

    pub fn failed(detail: String) -> Self {
        Self {
            status: InstallStatus::Failed,
            detail: Some(detail),
        }
    }

    pub fn in_progress(detail: String) -> Self {
        Self {
            status: InstallStatus::InProgress,
            detail: Some(detail),
        }
    }

    pub fn verify_readiness(mut self, diagnostics: &Diagnostics) -> Self {
        if self.status == InstallStatus::Ready {
            if diagnostics.reboot_pending {
                self.status = InstallStatus::RebootRequired;
            } else if !diagnostics.is_ready() {
                self.status = InstallStatus::PendingPipe;
            }
        }
        self
    }
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Diagnostics {
    available: bool,
    reboot_pending: bool,
    installed_version: Option<String>,
    supported_version: Option<&'static str>,
    pipe_connected: Option<bool>,
    pipe_status: Option<String>,
    pipe_guidance: Option<String>,
    resolution_count: Option<usize>,
    detail: Option<String>,
}

impl Diagnostics {
    pub fn is_ready(&self) -> bool {
        self.available && !self.reboot_pending
    }
    pub fn from_probe(info: Option<&BackendProbeInfo>, error: Option<String>) -> Self {
        let reboot_pending = pending_reboot();
        let Some(info) = info else {
            return Self {
                reboot_pending,
                detail: error,
                ..Self::default()
            };
        };
        let pipe_connected = info
            .pipe_status
            .as_deref()
            .map(|status| status.eq_ignore_ascii_case("PING sent, reply: PONG"));
        let pipe_busy = info.pipe_status.as_ref().is_some_and(|status| {
            let status = status.to_ascii_lowercase();
            status.contains("0x800700e7") || status.contains("busy")
        });
        let pipe_problem = if pipe_busy {
            Some("MttVDD 控制管道持续繁忙（0x800700E7），驱动可能已卡住。")
        } else if info.installed_driver_version.is_some() && pipe_connected != Some(true) {
            Some("MttVDD 已安装，但控制管道未就绪，驱动可能已卡住。")
        } else {
            None
        };
        Self {
            available: info.available,
            reboot_pending,
            installed_version: info.installed_driver_version.clone(),
            supported_version: info.supported_driver_version,
            pipe_connected,
            pipe_status: info.pipe_status.clone(),
            pipe_guidance: pipe_problem.map(|problem| {
                format!("{problem}点击「重启并修复驱动」可切换到 D3D11 SwapChain 并重启虚拟显示设备。也可将「显示后端」暂时切换为「物理屏镜像」。")
            }),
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

fn pending_reboot() -> bool {
    let mut pending = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: The key/value names are static and the writable data buffer matches its size.
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\PadDesk.VddReboot"),
            w!("Pending"),
            RRF_RT_REG_DWORD | RRF_SUBKEY_WOW6464KEY,
            None,
            Some((&mut pending as *mut u32).cast()),
            Some(&mut size),
        )
    }
    .is_ok()
        && pending == 1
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

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

fn system_directory() -> Result<PathBuf, String> {
    let mut path = [0; 260];
    // SAFETY: The length is taken from the live, writable buffer.
    let length = unsafe { GetSystemDirectoryW(Some(&mut path)) } as usize;
    if length == 0 || length >= path.len() {
        return Err("无法定位 Windows 系统目录".into());
    }
    Ok(OsString::from_wide(&path[..length]).into())
}

fn known_folder(id: &GUID) -> Result<PathBuf, String> {
    // SAFETY: The folder ID is valid. On success the shell allocates a NUL-terminated result.
    let path = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }
        .map_err(|error| error.to_string())?;
    // SAFETY: Read the returned path while its allocation remains live, then free it once.
    let path = unsafe {
        let copy = OsString::from_wide(path.as_wide());
        CoTaskMemFree(Some(path.0.cast()));
        PathBuf::from(copy)
    };
    if !path.is_absolute() {
        return Err(format!(
            "Windows 返回的目录不是绝对路径：{}",
            path.display()
        ));
    }
    Ok(path)
}

fn valid_status_pipe(name: &str) -> bool {
    name.strip_prefix(STATUS_PIPE_PREFIX).is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn current_user_sid() -> windows::core::Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: The process pseudo-handle is valid and the token output is writable.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)? };
    let token = OwnedHandle(token);
    let mut size = 0;
    // SAFETY: A null buffer with zero length queries the required size.
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut size) };
    if (size as usize) < size_of::<TOKEN_USER>() {
        return Err(windows::core::Error::from_thread());
    }
    let mut user = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    let mut sid = PWSTR::null();
    // SAFETY: The aligned buffer is at least the requested size. The returned TOKEN_USER
    // and its SID remain live until ConvertSidToStringSidW has made its own allocation.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(user.as_mut_ptr().cast()),
            size,
            &mut size,
        )?;
        let user = &*user.as_ptr().cast::<TOKEN_USER>();
        ConvertSidToStringSidW(user.User.Sid, &mut sid)?;
    }
    let _allocation = LocalAllocation(HLOCAL(sid.0.cast()));
    // SAFETY: The converted SID is a live, NUL-terminated string.
    unsafe { sid.to_string() }.map_err(Into::into)
}

fn security_descriptor(sddl: &str) -> windows::core::Result<LocalAllocation> {
    let sddl = wide(sddl);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: The descriptor out pointer is writable and the input is NUL-terminated.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
    }
    Ok(LocalAllocation(HLOCAL(descriptor.0)))
}

impl LocalAllocation {
    fn security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0 .0,
            bInheritHandle: false.into(),
        }
    }
}

struct StatusPipe {
    name: String,
    handle: OwnedHandle,
}

impl StatusPipe {
    fn create() -> Result<Self, windows::core::Error> {
        // SAFETY: CoCreateGuid takes no caller-owned pointers or COM apartment state.
        let nonce = unsafe { CoCreateGuid()? }.to_u128();
        let name = format!("{STATUS_PIPE_PREFIX}{nonce:032x}");
        let name_w = wide(&name);
        let user_sid = current_user_sid()?;
        let descriptor =
            security_descriptor(&format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{user_sid})"))?;
        let attributes = descriptor.security_attributes();
        // SAFETY: The NUL-terminated name, attributes and descriptor live through creation.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(name_w.as_ptr()),
                PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_MESSAGE
                    | PIPE_READMODE_MESSAGE
                    | PIPE_NOWAIT
                    | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                STATUS_LIMIT as u32,
                0,
                Some(&attributes),
            )
        };
        if handle.is_invalid() {
            return Err(windows::core::Error::from_thread());
        }
        Ok(Self {
            name,
            handle: OwnedHandle(handle),
        })
    }

    fn read_detail(&self, expected_pid: u32) -> Option<String> {
        let mut pid = 0;
        // SAFETY: The server handle is live and the PID output is writable.
        unsafe { GetNamedPipeClientProcessId(self.handle.0, &mut pid) }.ok()?;
        if pid != expected_pid {
            // SAFETY: Reject this connection without reading its data. The handle stays live.
            let _ = unsafe { DisconnectNamedPipe(self.handle.0) };
            // SAFETY: In PIPE_NOWAIT mode this puts the disconnected instance back into
            // listening state without waiting for another writer.
            let _ = unsafe { ConnectNamedPipe(self.handle.0, None) };
            return None;
        }
        let mut bytes = [0; STATUS_LIMIT];
        let mut len = 0;
        // SAFETY: The live message-mode pipe is nonblocking and both outputs remain writable
        // through this synchronous read. An oversized message is rejected by ReadFile.
        unsafe { ReadFile(self.handle.0, Some(&mut bytes), Some(&mut len), None) }.ok()?;
        let message = std::str::from_utf8(&bytes[..len as usize]).ok()?.trim();
        (!message.is_empty()).then(|| message.to_owned())
    }
}

fn truncate_diagnostic(text: &str, limit: usize, tail: bool) -> String {
    const OMITTED: &str = "\n…（已截断）\n";
    if text.len() <= limit {
        return text.to_owned();
    }
    let remaining = limit - OMITTED.len();
    if tail {
        let start = text.ceil_char_boundary(text.len() - remaining);
        format!("{OMITTED}{}", &text[start..])
    } else {
        let end = text.floor_char_boundary(remaining);
        format!("{}{OMITTED}", &text[..end])
    }
}

fn write_install_detail(pipe: &str, detail: &str) -> Option<()> {
    if !valid_status_pipe(pipe) {
        return None;
    }
    let name = wide(pipe);
    // SAFETY: The pipe name is validated and remains NUL-terminated for the call. Anonymous
    // SQOS prevents the unprivileged server from impersonating this elevated client.
    let handle = OwnedHandle(unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            GENERIC_WRITE.0,
            Default::default(),
            None,
            OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
            None,
        )
        .ok()?
    });
    let bytes = truncate_diagnostic(detail, STATUS_LIMIT, false);
    let mut written = 0;
    // SAFETY: The live pipe handle is write-only. Set nonblocking mode so a server that
    // stops reading cannot stall the worker. The data and byte count outlive the write.
    unsafe {
        SetNamedPipeHandleState(handle.0, Some(&PIPE_NOWAIT), None, None).ok()?;
        WriteFile(handle.0, Some(bytes.as_bytes()), Some(&mut written), None).ok()?;
    }
    (written as usize == bytes.len()).then_some(())
}

pub fn install(mode: InstallMode, on_slow_install: impl FnOnce()) -> InstallResult {
    launch_installer(mode, on_slow_install).unwrap_or_else(InstallResult::failed)
}

fn launch_installer(
    mode: InstallMode,
    on_slow_install: impl FnOnce(),
) -> Result<InstallResult, String> {
    let exe = wide(env::current_exe().map_err(|error| error.to_string())?);
    let status =
        StatusPipe::create().map_err(|error| format!("无法创建驱动安装状态管道：{error}"))?;
    let parameters = wide(format!("{} {}", mode.elevation_arg(), status.name));
    let directory = wide(system_directory()?);
    let mut launch = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        lpDirectory: PCWSTR(directory.as_ptr()),
        nShow: match mode {
            InstallMode::Silent | InstallMode::Repair => SW_HIDE.0,
            InstallMode::Interactive => SW_SHOWNORMAL.0,
        },
        ..Default::default()
    };
    // SAFETY: All strings are NUL-terminated and live through the synchronous launch.
    if let Err(error) = unsafe { ShellExecuteExW(&mut launch) } {
        if error.code() == ERROR_CANCELLED.to_hresult() {
            return Ok(InstallResult::from_exit(4, None));
        }
        return Err(format!("无法启动管理员驱动安装程序：{error}"));
    }
    if launch.hProcess.is_invalid() {
        return Err("Windows 未返回有效的驱动安装进程句柄。请重新检测后重试。".into());
    }
    let process = OwnedHandle(launch.hProcess);
    // SAFETY: The shell returned this live handle for the elevated process.
    let pid = unsafe { GetProcessId(process.0) };
    let mut code = 0;
    let mut detail = None;
    let mut on_slow_install = Some(on_slow_install);
    let slow_deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if detail.is_none() && pid != 0 {
            detail = status.read_detail(pid);
        }
        // SAFETY: The process handle stays live throughout this bounded wait.
        match unsafe { WaitForSingleObject(process.0, 200) } {
            WAIT_OBJECT_0 => break,
            WAIT_TIMEOUT => {
                if Instant::now() >= slow_deadline {
                    let Some(notify) = on_slow_install.take() else {
                        continue;
                    };
                    // SAFETY: The live process handle and exit-code output are valid.
                    unsafe { GetExitCodeProcess(process.0, &mut code) }
                        .map_err(|error| format!("无法读取驱动安装进程状态：{error}"))?;
                    if code == STILL_ACTIVE.0 as u32 {
                        notify();
                    }
                }
            }
            _ => {
                return Err(format!(
                    "等待驱动安装进程失败，请重新检测后重试：{}",
                    io::Error::last_os_error()
                ));
            }
        }
    }
    // SAFETY: The process has exited and the code output is writable.
    unsafe { GetExitCodeProcess(process.0, &mut code) }.map_err(|error| error.to_string())?;
    // The worker writes before exit. A short, independent deadline covers the final pipe
    // read while ensuring absent or rejected diagnostics cannot stall the process result.
    let deadline = Instant::now() + Duration::from_millis(300);
    while detail.is_none() && pid != 0 && code != 0 && Instant::now() < deadline {
        detail = status.read_detail(pid);
        if detail.is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    if detail.is_none() && pid != 0 {
        detail = status.read_detail(pid);
    }
    Ok(InstallResult::from_exit(code, detail))
}

const STAGE_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

fn open_install_directory(path: &Path) -> Result<OwnedHandle, String> {
    let path_w = wide(path);
    let descriptor = security_descriptor(STAGE_SDDL).map_err(|error| error.to_string())?;
    let attributes = descriptor.security_attributes();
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

fn installer_environment(
    system: &Path,
    stage: &Path,
) -> Result<[(&'static str, OsString); 9], String> {
    let windows = system.parent().ok_or("无法定位 Windows 目录")?;
    let drive = match windows.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                format!("{}:", char::from(letter))
            }
            _ => "C:".into(),
        },
        _ => "C:".into(),
    };
    Ok([
        ("SystemRoot", windows.into()),
        ("windir", windows.into()),
        ("SystemDrive", drive.into()),
        ("ComSpec", system.join("cmd.exe").into_os_string()),
        ("PATHEXT", ".COM;.EXE;.BAT;.CMD".into()),
        ("PATH", system.into()),
        (
            "PSModulePath",
            system
                .join(r"WindowsPowerShell\v1.0\Modules")
                .into_os_string(),
        ),
        ("TEMP", stage.into()),
        ("TMP", stage.into()),
    ])
}

fn output_text(bytes: &[u8]) -> Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Cow::Borrowed(text.trim_start_matches('\u{feff}'));
    }
    let mut decoded = vec![0; bytes.len()];
    // SAFETY: Both slices are valid through the conversion. One UTF-16 unit per byte is
    // sufficient for the Windows OEM code page and the API checks the destination length.
    let written =
        unsafe { MultiByteToWideChar(CP_OEMCP, Default::default(), bytes, Some(&mut decoded)) };
    if written > 0 {
        String::from_utf16_lossy(&decoded[..written as usize]).into()
    } else {
        String::from_utf8_lossy(bytes)
    }
}

fn summarize_install_error(output: &Output) -> String {
    let clean = |bytes: &[u8]| {
        output_text(bytes)
            .replace("\r\n", "\n")
            .chars()
            .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
            .collect::<String>()
    };
    let stderr = clean(&output.stderr);
    let stdout = clean(&output.stdout);
    let mut summary = match output.status.code() {
        Some(code) => format!("驱动安装未完成（退出代码 {code}）"),
        None => "驱动安装进程异常结束".into(),
    };
    let stderr = stderr.trim();
    let stdout = stdout.trim();
    let remaining = STATUS_LIMIT - summary.len() - 2;
    let stderr_limit = if stdout.is_empty() {
        remaining
    } else {
        remaining * 2 / 3
    };
    if !stderr.is_empty() {
        summary.push('\n');
        summary.push_str(&truncate_diagnostic(stderr, stderr_limit, false));
    }
    if !stdout.is_empty() {
        let remaining = STATUS_LIMIT - summary.len() - 1;
        summary.push('\n');
        summary.push_str(&truncate_diagnostic(stdout, remaining, true));
    }
    summary
}

pub fn install_elevated(mode: InstallMode) -> Result<(u32, Option<String>), String> {
    // SAFETY: Checks membership of the caller's current token and takes no pointers.
    if !unsafe { IsUserAnAdmin() }.as_bool() {
        return Err("请通过控制面板授权管理员权限".into());
    }
    let root = known_folder(&FOLDERID_ProgramData)?.join("PadDesk");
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
    fs::write(stage.path().join(SCRIPT), INSTALL_SCRIPT).map_err(|error| error.to_string())?;

    let system = system_directory()?;
    let powershell = system.join(r"WindowsPowerShell\v1.0\powershell.exe");
    let mut command = Command::new(powershell);
    command
        .creation_flags(CREATE_NO_WINDOW)
        .current_dir(stage.path())
        .env_clear()
        .envs(installer_environment(&system, stage.path())?)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(stage.path().join(SCRIPT))
        .args(mode.script_args());
    let result = command
        .output()
        .map_err(|error| format!("无法启动驱动安装程序：{error}"))?;
    let code = result.status.code().unwrap_or(1) as u32;
    let detail = match code {
        0 | 2..=4 => {
            let stdout = output_text(&result.stdout);
            let last = stdout.lines().last();
            let detail = stdout
                .lines()
                .filter(|line| {
                    line.starts_with("运行配置：")
                        || line.starts_with("设备重启失败：")
                        || line.starts_with("虚拟显示设备已重启")
                        || line.starts_with("未能记录待重启标记：")
                        || (code != 0 && Some(*line) == last)
                })
                .collect::<Vec<_>>()
                .join("\n");
            (!detail.is_empty()).then_some(detail)
        }
        _ => Some(summarize_install_error(&result)),
    };
    Ok((code, detail))
}

fn write_export_files(dir: &Path) -> io::Result<()> {
    for &(name, bytes) in DRIVER_FILES.iter().chain(EXPORT_FILES) {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(name))?
            .write_all(bytes)?;
    }
    Ok(())
}

fn open_export_directory(path: &Path) -> io::Result<OwnedHandle> {
    let path_w = wide(path);
    // SAFETY: The path is NUL-terminated. Open the directory itself, deny deletion/renaming,
    // and query its attributes without traversing a reparse point at this component.
    let handle = OwnedHandle(
        unsafe {
            CreateFileW(
                PCWSTR(path_w.as_ptr()),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .map_err(io::Error::other)?,
    );
    let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: The handle is live and the tag output buffer has the required size.
    unsafe {
        GetFileInformationByHandleEx(
            handle.0,
            FileAttributeTagInfo,
            (&mut tag as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    }
    .map_err(io::Error::other)?;
    if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0
    {
        return Err(io::Error::other(format!(
            "驱动包导出路径含有重解析点或文件：{}",
            path.display()
        )));
    }
    Ok(handle)
}

fn lock_export_path(path: &Path) -> io::Result<Vec<OwnedHandle>> {
    if !path.is_absolute()
        || !matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(
            prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(..) | Prefix::VerbatimUNC(..)
        ))
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err(io::Error::other("无法安全定位驱动包导出路径"));
    }
    let ancestors: Vec<_> = path.ancestors().filter(|entry| entry.has_root()).collect();
    ancestors
        .into_iter()
        .rev()
        .map(open_export_directory)
        .collect()
}

fn export_to(parent: &Path, name: &str) -> io::Result<PathBuf> {
    let _parent = lock_export_path(parent)?;
    let staging = tempfile::Builder::new()
        .prefix(".PadDesk-MttVDD-staging-")
        .tempdir_in(parent)?;
    {
        let _staging = open_export_directory(staging.path())?;
        write_export_files(staging.path())?;
    }
    let source = wide(staging.path());
    for number in 0..100 {
        let path = parent.join(if number == 0 {
            name.to_owned()
        } else {
            format!("{name}-{number}")
        });
        let destination = wide(&path);
        // SAFETY: Both paths are live and NUL-terminated. With zero flags this same-directory
        // rename publishes the complete directory without replacing an existing entry.
        match unsafe {
            MoveFileExW(
                PCWSTR(source.as_ptr()),
                PCWSTR(destination.as_ptr()),
                MOVE_FILE_FLAGS(0),
            )
        } {
            Ok(()) => {
                let _ = staging.keep();
                return Ok(path);
            }
            Err(_) if fs::symlink_metadata(&path).is_ok() => {}
            Err(error) => return Err(io::Error::other(error)),
        }
    }
    Err(io::Error::other(
        "驱动包导出目录已达到 100 个，请整理原有导出目录",
    ))
}

#[derive(Serialize)]
pub struct PackageExport {
    path: String,
    warning: Option<String>,
}

pub fn export_package() -> Result<PackageExport, String> {
    // SAFETY: Checks membership of the caller's token without borrowing pointers.
    if unsafe { IsUserAnAdmin() }.as_bool() {
        return Err(
            "无法使用普通用户权限导出驱动包。请以普通用户方式打开 PadDesk 控制面板后重试。".into(),
        );
    }
    let path = match known_folder(&FOLDERID_Desktop) {
        Ok(desktop) => {
            export_to(&desktop, "PadDesk-MttVDD-26.12.3.103").map_err(|error| error.to_string())
        }
        Err(error) => Err(error),
    }
    .or_else(|desktop_error| {
        let local_appdata = known_folder(&FOLDERID_LocalAppData)?;
        let _local = lock_export_path(&local_appdata).map_err(|error| error.to_string())?;
        let parent = local_appdata.join("PadDesk");
        match fs::create_dir(&parent) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
        export_to(&parent, "driver-package").map_err(|error| {
            format!("无法导出驱动包。桌面：{desktop_error}；本地应用数据：{error}")
        })
    })?;
    let folder = path.clone();
    let warning = std::thread::Builder::new()
        .name("driver-package-explorer".into())
        .spawn(move || open_export_folder(&folder))
        .map_err(|error| error.to_string())
        .and_then(|thread| {
            thread
                .join()
                .map_err(|_| "文件夹打开线程异常退出".to_owned())?
        })
        .err()
        .map(|error| format!("无法打开资源管理器：{error}"));
    Ok(PackageExport {
        path: path.display().to_string(),
        warning,
    })
}

fn open_export_folder(path: &Path) -> Result<(), String> {
    let _path = lock_export_path(path).map_err(|error| error.to_string())?;
    struct StaApartment;
    impl Drop for StaApartment {
        fn drop(&mut self) {
            // SAFETY: This scope owns one successful COM initialization on this thread.
            unsafe { CoUninitialize() };
        }
    }
    // SAFETY: The caller runs this on a dedicated thread and passes no reserved pointer.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() }
        .map_err(|error| error.to_string())?;
    let _apartment = StaApartment;
    let path_w = wide(path);
    let mut launch = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: w!("open"),
        lpFile: PCWSTR(path_w.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: The path and static verb remain live and NUL-terminated through the launch.
    unsafe { ShellExecuteExW(&mut launch) }.map_err(|error| error.to_string())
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

pub fn report_install_result(pipe: Option<&OsStr>, code: u32, detail: Option<&str>) {
    if let Some(pipe) = pipe {
        if let (Some(pipe), Some(detail)) = (pipe.to_str(), detail) {
            let _ = write_install_detail(pipe, detail);
        }
        return;
    }
    if code == 0 {
        return;
    }
    let message = wide(detail.unwrap_or("驱动安装未完成，请在 PadDesk 中重新检测。"));
    // SAFETY: Both strings are NUL-terminated and remain valid until the modal dialog closes.
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(message.as_ptr()),
            w!("PadDesk 驱动安装"),
            MB_ICONERROR,
        )
    };
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, os::windows::process::ExitStatusExt, process::ExitStatus};

    use super::*;

    #[test]
    fn repair_mode_round_trips_through_elevated_args() {
        let arg = InstallMode::Repair.elevation_arg();
        assert_eq!(arg, "--repair-vdd-elevated");
        let mode = InstallMode::from_arg(OsStr::new(arg)).unwrap();
        assert!(matches!(mode, InstallMode::Repair));
        assert_eq!(mode.script_args(), ["-NoElevate", "-Silent", "-Repair"]);
        assert!(InstallMode::from_arg(OsStr::new("-Repair")).is_none());
    }

    #[test]
    fn diagnostics_explain_busy_and_unready_pipes() {
        let mut probe = BackendProbeInfo {
            backend_id: "vdd",
            available: false,
            supported_driver_version: None,
            installed_driver_version: None,
            pipe_path: None,
            pipe_status: None,
            settings_path: None,
            settings: None,
            settings_error: None,
            outputs: Vec::new(),
        };
        for status in ["open failed (0x800700e7)", "MttVDD control pipe is BUSY"] {
            probe.pipe_status = Some(status.into());
            let diagnostics = Diagnostics::from_probe(Some(&probe), None);
            assert_eq!(diagnostics.pipe_connected, Some(false));
            assert_eq!(diagnostics.pipe_status.as_deref(), Some(status));
            let guidance = diagnostics.pipe_guidance.unwrap();
            for expected in [
                "0x800700E7",
                "重启并修复驱动",
                "D3D11 SwapChain",
                "物理屏镜像",
            ] {
                assert!(guidance.contains(expected));
            }
        }

        probe.pipe_status = Some("PING sent; driver supplied no reply".into());
        assert!(Diagnostics::from_probe(Some(&probe), None)
            .pipe_guidance
            .is_none());
        probe.installed_driver_version = Some("26.12.3.103".into());
        assert!(Diagnostics::from_probe(Some(&probe), None)
            .pipe_guidance
            .unwrap()
            .contains("控制管道未就绪"));
        probe.pipe_status = Some("PING sent, reply: PONG".into());
        let diagnostics = Diagnostics::from_probe(Some(&probe), None);
        assert_eq!(diagnostics.pipe_connected, Some(true));
        assert!(diagnostics.pipe_guidance.is_none());
    }

    #[test]
    fn installer_environment_uses_system_paths_and_secure_temp_directory() {
        let system = Path::new(r"D:\Windows\System32");
        let stage = Path::new(r"D:\ProgramData\PadDesk\vdd-install\stage-test");
        let environment = BTreeMap::from(installer_environment(system, stage).unwrap());
        let expected = [
            ("SystemRoot", r"D:\Windows"),
            ("windir", r"D:\Windows"),
            ("SystemDrive", "D:"),
            ("ComSpec", r"D:\Windows\System32\cmd.exe"),
            ("PATHEXT", ".COM;.EXE;.BAT;.CMD"),
            ("PATH", r"D:\Windows\System32"),
            (
                "PSModulePath",
                r"D:\Windows\System32\WindowsPowerShell\v1.0\Modules",
            ),
            ("TEMP", stage.to_str().unwrap()),
            ("TMP", stage.to_str().unwrap()),
        ];
        assert_eq!(environment.len(), expected.len());
        for (name, value) in expected {
            assert_eq!(environment.get(name).unwrap(), value);
        }
    }

    #[test]
    fn status_pipe_only_accepts_an_exact_local_name() {
        let suffix = "0123456789abcdef0123456789abcdef";
        assert!(valid_status_pipe(&format!("{STATUS_PIPE_PREFIX}{suffix}")));
        for name in [
            format!("{STATUS_PIPE_PREFIX}{}", suffix.to_uppercase()),
            format!("{STATUS_PIPE_PREFIX}{suffix}0"),
            format!("{STATUS_PIPE_PREFIX}{}", &suffix[1..]),
            format!("{STATUS_PIPE_PREFIX}{suffix}\\test"),
            format!("{STATUS_PIPE_PREFIX}{suffix}\0"),
            format!(r"\\remote\pipe\PadDeskVddStatus-{suffix}"),
            format!("C:\\{suffix}"),
        ] {
            assert!(!valid_status_pipe(&name), "{name:?}");
        }
    }

    #[test]
    fn status_pipe_reads_bounded_utf8_after_writer_exits() {
        let pipe = StatusPipe::create().unwrap();
        assert!(valid_status_pipe(&pipe.name));
        let error = format!("驱动安装失败\n{}", "诊".repeat(STATUS_LIMIT));
        assert_eq!(write_install_detail(&pipe.name, &error), Some(()));
        let received = pipe.read_detail(std::process::id()).unwrap();
        assert!(received.len() <= STATUS_LIMIT);
        assert!(received.starts_with("驱动安装失败\n"));
        assert!(received.ends_with("（已截断）"));
    }

    #[test]
    fn status_pipe_rejects_a_writer_with_the_wrong_process_id() {
        let pipe = StatusPipe::create().unwrap();
        assert_eq!(write_install_detail(&pipe.name, "wrong writer"), Some(()));
        assert!(pipe.read_detail(std::process::id() + 1).is_none());
        assert_eq!(
            write_install_detail(&pipe.name, "expected writer"),
            Some(())
        );
        assert_eq!(
            pipe.read_detail(std::process::id()).as_deref(),
            Some("expected writer")
        );
    }

    #[test]
    fn installation_status_preserves_reboot_and_requires_a_ready_probe_for_success() {
        let no_pipe = Diagnostics::default();
        let ready_pipe = Diagnostics {
            available: true,
            pipe_connected: Some(true),
            ..Diagnostics::default()
        };
        let invalid_config = Diagnostics {
            pipe_connected: Some(true),
            ..Diagnostics::default()
        };
        let reboot_pending = Diagnostics {
            available: true,
            pipe_connected: Some(true),
            reboot_pending: true,
            ..Diagnostics::default()
        };
        for (exit_code, expected) in [
            (0, InstallStatus::PendingPipe),
            (2, InstallStatus::RebootRequired),
            (3, InstallStatus::PendingPipe),
            (4, InstallStatus::Cancelled),
            (1, InstallStatus::Failed),
        ] {
            assert!(
                InstallResult::from_exit(exit_code, None)
                    .verify_readiness(&no_pipe)
                    .status
                    == expected
            );
        }
        assert!(
            InstallResult::from_exit(2, None)
                .verify_readiness(&ready_pipe)
                .status
                == InstallStatus::RebootRequired
        );
        assert!(
            InstallResult::from_exit(0, None)
                .verify_readiness(&ready_pipe)
                .status
                == InstallStatus::Ready
        );
        assert!(
            InstallResult::from_exit(0, None)
                .verify_readiness(&invalid_config)
                .status
                == InstallStatus::PendingPipe
        );
        assert!(
            InstallResult::from_exit(0, None)
                .verify_readiness(&reboot_pending)
                .status
                == InstallStatus::RebootRequired
        );
    }

    #[test]
    fn export_contains_driver_files_and_preserves_existing_export() {
        let parent = tempfile::tempdir().unwrap();
        let path = export_to(parent.path(), "driver-package").unwrap();
        assert_eq!(path, parent.path().join("driver-package"));
        for name in [
            "MttVDD.inf",
            "MttVDD.dll",
            "MttVDD.cat",
            "vdd_settings.xml",
            "README.md",
            "手动安装说明.txt",
        ] {
            assert!(path.join(name).is_file(), "{name}");
        }
        assert_eq!(fs::read_dir(&path).unwrap().count(), 6);
        assert!(write_export_files(&path).is_err());
        for &(name, expected) in DRIVER_FILES.iter().chain(EXPORT_FILES) {
            assert_eq!(fs::read(path.join(name)).unwrap(), expected, "{name}");
        }
        fs::write(path.join("vdd_settings.xml"), "custom config").unwrap();
        let second = export_to(parent.path(), "driver-package").unwrap();
        assert_ne!(second, path);
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 2);
        assert_eq!(
            fs::read(path.join("vdd_settings.xml")).unwrap(),
            b"custom config"
        );
    }

    #[test]
    fn error_summary_keeps_stderr_and_stdout_details_within_the_pipe_limit() {
        let output = Output {
            status: ExitStatus::from_raw(3),
            stderr: format!("具体错误 0xE0000243\r\n{}", "错".repeat(STATUS_LIMIT)).into_bytes(),
            stdout: format!("{}\r\n管道未就绪\r\n", "诊".repeat(STATUS_LIMIT)).into_bytes(),
        };
        let summary = summarize_install_error(&output);
        assert!(summary.len() <= STATUS_LIMIT);
        assert!(summary.starts_with("驱动安装未完成（退出代码 3）\n具体错误 0xE0000243\n"));
        assert!(summary.ends_with("管道未就绪"));
        assert!(!summary.contains('\r'));
    }
}
