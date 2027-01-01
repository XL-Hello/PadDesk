use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
};

use anyhow::{Context, Result};
use windows::Win32::System::SystemInformation::GetLocalTime;

const LOG_FILE_NAME: &str = "paddesk-host.log";
const PREV_LOG_FILE_NAME: &str = "paddesk-host.prev.log";
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

static LOG_ENABLED: AtomicBool = AtomicBool::new(false);
static LOGGER: OnceLock<Mutex<Option<FileSink>>> = OnceLock::new();

struct FileSink {
    path: PathBuf,
    writer: BufWriter<File>,
    written: u64,
}

fn sink_lock() -> &'static Mutex<Option<FileSink>> {
    LOGGER.get_or_init(|| Mutex::new(None))
}

/// Returns `<exe_dir>\paddesk-host.log` next to the running host executable.
pub fn default_log_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("locating current executable path")?;
    let dir = exe
        .parent()
        .context("resolving executable parent directory")?;
    Ok(dir.join(LOG_FILE_NAME))
}

pub fn is_file_logging_enabled() -> bool {
    LOG_ENABLED.load(Ordering::Relaxed)
}

pub fn active_log_path() -> Option<PathBuf> {
    let guard = sink_lock().lock().ok()?;
    guard.as_ref().map(|sink| sink.path.clone())
}

/// Enables or disables file logging. When enabled with `path == None`, writes
/// `paddesk-host.log` in the same directory as the running executable.
pub fn configure_file_logging(enabled: bool, path: Option<PathBuf>) -> Result<Option<PathBuf>> {
    let mut guard = sink_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !enabled {
        if let Some(mut sink) = guard.take() {
            let _ = write_formatted(&mut sink, "INFO", "logger", "file logging disabled");
            let _ = sink.writer.flush();
        }
        LOG_ENABLED.store(false, Ordering::Release);
        return Ok(None);
    }

    let target = match path {
        Some(path) => path,
        None => default_log_path()?,
    };
    if let Some(existing) = guard.as_ref() {
        if existing.path == target {
            LOG_ENABLED.store(true, Ordering::Release);
            return Ok(Some(target));
        }
    }
    if let Some(mut old) = guard.take() {
        let _ = old.writer.flush();
    }
    let mut sink = open_sink(target.clone())?;
    write_formatted(
        &mut sink,
        "INFO",
        "logger",
        &format!("file logging enabled: {}", target.display()),
    )?;
    sink.writer.flush()?;
    *guard = Some(sink);
    LOG_ENABLED.store(true, Ordering::Release);
    Ok(Some(target))
}

pub fn log_event(level: &str, module: &str, message: &str) {
    if !LOG_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let mut guard = sink_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(sink) = guard.as_mut() else {
        LOG_ENABLED.store(false, Ordering::Relaxed);
        return;
    };
    if sink.written >= MAX_LOG_BYTES {
        let path = sink.path.clone();
        let _ = sink.writer.flush();
        *guard = None;
        if let Ok(new_sink) = open_sink(path) {
            *guard = Some(new_sink);
        } else {
            LOG_ENABLED.store(false, Ordering::Relaxed);
            return;
        }
    }
    if let Some(sink) = guard.as_mut() {
        if write_formatted(sink, level, module, message).is_ok() {
            let _ = sink.writer.flush();
        }
    }
}

fn open_sink(path: PathBuf) -> Result<FileSink> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .with_context(|| format!("creating log directory {}", dir.display()))?;
    }
    rotate_if_oversized(&path)?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening log file {}", path.display()))?;
    let written = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    Ok(FileSink {
        path,
        writer: BufWriter::new(file),
        written,
    })
}

fn rotate_if_oversized(path: &Path) -> Result<()> {
    let Ok(meta) = fs::metadata(path) else {
        return Ok(());
    };
    if meta.len() < MAX_LOG_BYTES {
        return Ok(());
    }
    let prev = path.with_file_name(PREV_LOG_FILE_NAME);
    let _ = fs::remove_file(&prev);
    fs::rename(path, &prev).with_context(|| format!("rotating log file {}", path.display()))?;
    Ok(())
}

fn write_formatted(sink: &mut FileSink, level: &str, module: &str, message: &str) -> Result<()> {
    let stamp = local_timestamp();
    let sanitized = message.replace(['\r', '\n'], " | ");
    let line = format!("{stamp} [{level}] [{module}] {sanitized}\r\n");
    sink.writer.write_all(line.as_bytes())?;
    sink.written = sink.written.saturating_add(line.len() as u64);
    Ok(())
}

fn local_timestamp() -> String {
    // SAFETY: GetLocalTime writes a valid SYSTEMTIME struct by value.
    let now = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond, now.wMilliseconds
    )
}

#[macro_export]
macro_rules! diag_info {
    ($module:expr, $($arg:tt)+) => {{
        if $crate::is_file_logging_enabled() {
            $crate::log_event("INFO", $module, &format!($($arg)+));
        }
    }};
}

#[macro_export]
macro_rules! diag_warn {
    ($module:expr, $($arg:tt)+) => {{
        if $crate::is_file_logging_enabled() {
            $crate::log_event("WARN", $module, &format!($($arg)+));
        }
    }};
}

#[macro_export]
macro_rules! diag_error {
    ($module:expr, $($arg:tt)+) => {{
        if $crate::is_file_logging_enabled() {
            $crate::log_event("ERROR", $module, &format!($($arg)+));
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_logging_toggles_writes_and_rotates_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paddesk-host.log");
        let enabled = configure_file_logging(true, Some(path.clone())).unwrap();
        assert_eq!(enabled, Some(path.clone()));
        assert!(is_file_logging_enabled());
        assert_eq!(active_log_path(), Some(path.clone()));

        log_event("INFO", "test", "hello\nworld");
        let disabled = configure_file_logging(false, None).unwrap();
        assert_eq!(disabled, None);
        assert!(!is_file_logging_enabled());
        log_event("INFO", "test", "must-not-be-written");

        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("[INFO] [logger] file logging enabled:"));
        assert!(content.contains("[INFO] [test] hello | world"));
        assert!(content.contains("[INFO] [logger] file logging disabled"));
        assert!(!content.contains("must-not-be-written"));
    }
}
