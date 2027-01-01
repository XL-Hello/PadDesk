use super::{win_error, OwnedWinHandle};
use crate::DisplayError;
use std::time::{Duration, Instant};
use windows::{
    core::{w, HRESULT},
    Win32::{
        Foundation::{
            ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_HANDLE_EOF, ERROR_IO_PENDING,
            ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE,
            WAIT_TIMEOUT,
        },
        Storage::FileSystem::{
            CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_MODE, OPEN_EXISTING,
            SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
        System::{
            Threading::CreateEventW,
            IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED},
        },
    },
};

pub(super) const PATH: &str = r"\\.\pipe\MTTVirtualDisplayPipe";
const OPEN_TIMEOUT: Duration = Duration::from_secs(1);
const IO_TIMEOUT_MS: u32 = 750;
const MAX_REPLY: usize = 64 * 1024;

#[derive(Debug, Clone, Copy)]
pub enum DriverCommand<'a> {
    Ping,
    SetDisplayCount(u32),
    ReloadDriver,
    SetGpu(&'a str),
    GetSettings,
}

pub(super) fn ping() -> Result<Option<String>, DisplayError> {
    // The server can disconnect before the client starts reading the reply.
    // Retrying a read-only PING uses a fresh pipe instance each time.
    for _ in 0..2 {
        if let Some(reply) = send(DriverCommand::Ping)? {
            return Ok(Some(reply));
        }
    }
    send(DriverCommand::Ping)
}

pub(super) fn send(command: DriverCommand<'_>) -> Result<Option<String>, DisplayError> {
    let text = match command {
        DriverCommand::Ping => "PING".into(),
        DriverCommand::SetDisplayCount(count) => format!("SETDISPLAYCOUNT {count}"),
        DriverCommand::ReloadDriver => "RELOAD_DRIVER".into(),
        DriverCommand::SetGpu(name)
            if !name.trim().is_empty() && !name.contains(['\0', '\r', '\n']) =>
        {
            format!("SETGPU {name}")
        }
        DriverCommand::SetGpu(_) => {
            return Err(DisplayError::State("invalid driver GPU name".into()));
        }
        DriverCommand::GetSettings => "GETSETTINGS".into(),
    };
    let request: Vec<_> = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let pipe = open()?;

    let written = transfer(&pipe, Buffer::Write(&request))
        .map_err(|error| win_error("write MttVDD pipe command", error))?;
    if written != request.len() {
        return Err(DisplayError::State("incomplete MttVDD pipe command".into()));
    }

    let mut reply = Vec::new();
    let mut buffer = [0; 4096];
    let started = Instant::now();
    while reply.len() < MAX_REPLY && started.elapsed() < Duration::from_millis(IO_TIMEOUT_MS.into())
    {
        match transfer(&pipe, Buffer::Read(&mut buffer)) {
            Ok(0) => break,
            Ok(count) => reply.extend_from_slice(&buffer[..count]),
            Err(error)
                if [
                    ERROR_BROKEN_PIPE.to_hresult(),
                    ERROR_PIPE_NOT_CONNECTED.to_hresult(),
                    ERROR_NO_DATA.to_hresult(),
                    ERROR_HANDLE_EOF.to_hresult(),
                    HRESULT::from_win32(WAIT_TIMEOUT.0),
                ]
                .contains(&error.code()) =>
            {
                break;
            }
            Err(error) => return Err(win_error("read MttVDD pipe reply", error)),
        }
    }
    if reply.is_empty() {
        return Ok(None);
    }

    // Driver replies may contain NUL-terminated wide text or ASCII.
    let (words, remainder) = reply.as_chunks::<2>();
    let response = if remainder.is_empty() && words.iter().any(|pair| pair[1] == 0) {
        let words: Vec<_> = words.iter().copied().map(u16::from_le_bytes).collect();
        String::from_utf16_lossy(&words)
    } else {
        String::from_utf8_lossy(&reply).into_owned()
    };
    Ok(Some(response.trim_end_matches('\0').trim().to_owned()))
}

fn open() -> Result<OwnedWinHandle, DisplayError> {
    let deadline = Instant::now() + OPEN_TIMEOUT;
    loop {
        // SAFETY: The path is a static NUL-terminated string. No security or template pointers are supplied.
        match unsafe {
            CreateFileW(
                w!(r"\\.\pipe\MTTVirtualDisplayPipe"),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT,
                None,
            )
        } {
            Ok(handle) => return Ok(OwnedWinHandle(handle)),
            Err(error)
                if [
                    ERROR_PIPE_BUSY.to_hresult(),
                    ERROR_FILE_NOT_FOUND.to_hresult(),
                ]
                .contains(&error.code())
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(25))
            }
            Err(error) if error.code() == ERROR_PIPE_BUSY.to_hresult() => {
                return Err(DisplayError::State(
                    "MttVDD control pipe is still busy (0x800700E7) and may be wedged. Restart or repair the virtual display driver, or temporarily switch to the physical mirror backend."
                        .into(),
                ));
            }
            Err(error) => return Err(win_error("open MttVDD pipe", error)),
        }
    }
}

enum Buffer<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

fn transfer(pipe: &OwnedWinHandle, buffer: Buffer<'_>) -> windows::core::Result<usize> {
    // SAFETY: The unnamed event has no borrowed security attributes and is uniquely owned.
    let event = OwnedWinHandle(unsafe { CreateEventW(None, true, false, None)? });
    let mut overlapped = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    let mut count = 0;
    // SAFETY: The buffer, event and OVERLAPPED remain valid until completion. This function
    // submits one operation at a time and drains it before releasing the borrowed buffer.
    unsafe {
        let submit = match buffer {
            Buffer::Read(bytes) => ReadFile(pipe.0, Some(bytes), None, Some(&mut overlapped)),
            Buffer::Write(bytes) => WriteFile(pipe.0, Some(bytes), None, Some(&mut overlapped)),
        };
        if let Err(error) = submit {
            if error.code() != ERROR_IO_PENDING.to_hresult() {
                return Err(error);
            }
        }

        if let Err(error) =
            GetOverlappedResultEx(pipe.0, &overlapped, &mut count, IO_TIMEOUT_MS, false)
        {
            // A local named-pipe I/O is cancellable. Wait for completion even if cancellation
            // races with normal completion so the kernel can no longer access the stack or buffer.
            let _ = CancelIoEx(pipe.0, Some(&overlapped));
            let _ = GetOverlappedResult(pipe.0, &overlapped, &mut count, true);
            return Err(error);
        }
    }
    Ok(count as usize)
}
