use super::{win_error, OwnedWinHandle};
use crate::DisplayError;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};
use windows::Win32::{
    Foundation::{ERROR_INVALID_PARAMETER, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, WaitForSingleObject,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    },
};

const TARGET: &str = r"ROOT\MTTVDD";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct DevicePaths {
    pub(super) adapter: String,
    pub(super) monitor: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum LeaseStage {
    #[default]
    Attaching,
    Enabling,
    Active,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Marker {
    pid: u32,
    created: u64,
    target: String,
    #[serde(default)]
    pub(super) paths: Option<DevicePaths>,
    #[serde(default)]
    pub(super) stage: LeaseStage,
}

impl Marker {
    pub(super) fn current(paths: Option<DevicePaths>) -> Result<Self, DisplayError> {
        // SAFETY: The pseudo-handle refers to the live current process and must not be closed.
        let handle = unsafe { GetCurrentProcess() };
        Ok(Self {
            pid: std::process::id(),
            created: process_creation(handle)?,
            target: TARGET.into(),
            paths,
            stage: LeaseStage::Attaching,
        })
    }

    pub(super) fn is_live(&self) -> Result<bool, DisplayError> {
        // SAFETY: The store validates the PID, or it comes from the current process. No handle inheritance is requested.
        let handle = match unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                self.pid,
            )
        } {
            Ok(handle) => OwnedWinHandle(handle),
            Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => return Ok(false),
            Err(error) => return Err(win_error("inspect crash marker PID", error)),
        };
        // SAFETY: The process handle is valid until after this zero-timeout wait.
        match unsafe { WaitForSingleObject(handle.0, 0) } {
            WAIT_OBJECT_0 => Ok(false),
            WAIT_TIMEOUT => Ok(process_creation(handle.0)? == self.created),
            _ => Err(win_error(
                "check crash marker PID",
                windows::core::Error::from_thread(),
            )),
        }
    }

    pub(super) fn belongs_to_current_process(&self) -> Result<bool, DisplayError> {
        Ok(self.pid == std::process::id() && self.created == Self::current(None)?.created)
    }
}

fn process_creation(handle: HANDLE) -> Result<u64, DisplayError> {
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: The caller supplies a live process handle. Each FILETIME is writable and distinct.
    unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }
        .map_err(|error| win_error("query process creation time", error))?;
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn file_error(action: &'static str, path: &Path, source: io::Error) -> DisplayError {
    DisplayError::File {
        action,
        path: path.into(),
        source,
    }
}

pub(super) struct MarkerStore(PathBuf);

impl MarkerStore {
    pub(super) fn local() -> Result<Self, DisplayError> {
        let local = std::env::var_os("LOCALAPPDATA")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                DisplayError::State("LOCALAPPDATA is required for VDD crash recovery".into())
            })?;
        Ok(Self(
            PathBuf::from(local)
                .join("PadDesk")
                .join("active_session.lock"),
        ))
    }

    /// Serializes marker inspection and display mutations across PadDesk processes.
    pub(super) fn guard(&self) -> Result<File, DisplayError> {
        let dir = self.0.parent().expect("marker has a parent");
        fs::create_dir_all(dir)
            .map_err(|error| file_error("create marker directory", dir, error))?;
        let lock = self.0.with_extension("guard");
        let guard = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock)
            .map_err(|error| file_error("open marker guard", &lock, error))?;
        guard
            .try_lock()
            .map_err(|error| file_error("acquire VDD operation lock", &lock, error.into()))?;
        Ok(guard)
    }

    pub(super) fn read(&self) -> Result<Option<Marker>, DisplayError> {
        let bytes = match fs::read(&self.0) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(file_error("read crash marker", &self.0, error)),
        };
        let marker: Marker = serde_json::from_slice(&bytes)
            .map_err(|error| file_error("decode crash marker", &self.0, error.into()))?;
        if marker.pid == 0 || marker.target != TARGET {
            return Err(DisplayError::State(format!(
                "invalid VDD crash marker {}",
                self.0.display()
            )));
        }
        Ok(Some(marker))
    }

    pub(super) fn write(&self, marker: &Marker) -> Result<(), DisplayError> {
        let staged = self.0.with_extension("tmp");
        let mut file = File::create(&staged)
            .map_err(|error| file_error("create crash marker", &staged, error))?;
        serde_json::to_writer(&mut file, marker)
            .map_err(|error| file_error("serialize crash marker", &staged, error.into()))?;
        file.flush()
            .and_then(|()| file.sync_all())
            .map_err(|error| file_error("flush crash marker", &staged, error))?;
        drop(file);
        fs::rename(&staged, &self.0)
            .map_err(|error| file_error("publish crash marker", &self.0, error))
    }

    pub(super) fn remove(&self) -> Result<(), DisplayError> {
        fs::remove_file(&self.0).map_err(|error| file_error("remove crash marker", &self.0, error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;

    #[test]
    fn marker_serialization_and_pid_reuse() {
        let marker = Marker::current(Some(DevicePaths {
            adapter: "adapter".into(),
            monitor: "monitor".into(),
        }))
        .unwrap();
        let read: Marker = serde_json::from_slice(&serde_json::to_vec(&marker).unwrap()).unwrap();
        assert_eq!(marker, read);
        assert!(read.is_live().unwrap());
        let mismatched_creation = Marker {
            created: marker.created - 1,
            ..marker
        };
        assert!(!mismatched_creation.is_live().unwrap());
    }

    #[test]
    fn detects_exited_owner() {
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "exit 0"])
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .spawn()
            .unwrap();
        let pid = child.id();
        assert!(child.wait().unwrap().success());
        let marker = Marker {
            pid,
            created: 0,
            target: TARGET.into(),
            paths: None,
            stage: LeaseStage::Attaching,
        };
        assert!(!marker.is_live().unwrap());
    }
}
