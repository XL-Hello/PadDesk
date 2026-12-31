mod marker;
mod pipe;
mod topology;
mod version;

pub use pipe::DriverCommand;

use self::{
    marker::{Marker, MarkerStore},
    topology::{available_mtt_targets, TargetKey, Topology},
};
use crate::{
    BackendProbeInfo, DisplayError, DisplayModeSpec, DisplayOutput, RelativePlacement, VddMode,
    VddSettings, VirtualDisplayBackend, VirtualDisplayHandle,
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use windows::Win32::Foundation::{CloseHandle, HANDLE};

const VDD: &str = "mtt-vdd";
const PHYSICAL: &str = "physical-mirror";
const TOPOLOGY_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

struct OwnedWinHandle(HANDLE);

impl Drop for OwnedWinHandle {
    fn drop(&mut self) {
        // SAFETY: This wrapper owns one valid, independently opened kernel handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn win_error(action: &'static str, source: windows::core::Error) -> DisplayError {
    DisplayError::Windows { action, source }
}

pub fn display_outputs() -> Result<Vec<DisplayOutput>, DisplayError> {
    Topology::active()?.outputs()
}

#[derive(Debug)]
struct Session {
    marker: Marker,
    target: TargetKey,
    placement: RelativePlacement,
}

#[derive(Debug)]
pub struct VddBackend {
    settings_path: PathBuf,
    session: Option<Session>,
}

impl Default for VddBackend {
    fn default() -> Self {
        Self::new(r"C:\VirtualDisplayDriver\vdd_settings.xml")
    }
}

impl VddBackend {
    pub fn new(settings_path: impl Into<PathBuf>) -> Self {
        Self {
            settings_path: settings_path.into(),
            session: None,
        }
    }

    /// Executes one driver command. A response is optional and depends on the driver.
    /// Session management should use the backend trait to handle crash recovery.
    pub fn send_driver_command(
        &self,
        command: DriverCommand<'_>,
    ) -> Result<Option<String>, DisplayError> {
        pipe::send(command)
    }

    fn validate_mode(&self, mode: &DisplayModeSpec) -> Result<(), DisplayError> {
        let requested = VddMode {
            width: mode.width,
            height: mode.height,
            refresh_hz: mode.refresh_hz,
        };
        if mode.width == 0 || mode.height == 0 || mode.refresh_hz == 0 {
            return Err(DisplayError::State(
                "VDD width, height and refresh must be positive".into(),
            ));
        }
        let settings = VddSettings::read(&self.settings_path)?;
        if !settings.modes.contains(&requested) {
            return Err(DisplayError::Settings(format!(
                "{} does not advertise {}x{} at {} Hz",
                self.settings_path.display(),
                mode.width,
                mode.height,
                mode.refresh_hz,
            )));
        }
        Ok(())
    }

    fn reclaim(&self, target_id: Option<u32>) -> Result<usize, DisplayError> {
        let current = Topology::active()?;
        let outputs = current.outputs()?;
        let active: Vec<_> = outputs
            .iter()
            .filter(|output| output.handle.backend_id == VDD)
            .collect();
        let output = match active.as_slice() {
            [] => return Ok(0),
            [output] => output,
            _ => {
                return Err(DisplayError::State(
                    "refusing to reclaim multiple active MttVDD targets".into(),
                ))
            }
        };
        let key = TargetKey::from_handle(&output.handle);
        if target_id.is_some_and(|expected| expected != key.id()) {
            return Err(DisplayError::State(
                "MttVDD target changed since attach".into(),
            ));
        }
        if output.primary
            && !outputs
                .iter()
                .any(|output| output.primary && output.handle.backend_id != VDD)
        {
            return Err(DisplayError::State(
                "refusing to reclaim the primary MttVDD desktop".into(),
            ));
        }

        // Disabling the CCD path avoids SETDISPLAYCOUNT 0 restarting this driver and
        // re-enumerating an active connector under a new adapter LUID.
        current.disable(key)?;
        if display_outputs()?
            .iter()
            .any(|output| output.handle.backend_id == VDD)
        {
            return Err(DisplayError::State(
                "MttVDD target remains active after reclaim".into(),
            ));
        }
        Ok(1)
    }

    fn session_for(&self, handle: &VirtualDisplayHandle) -> Result<&Session, DisplayError> {
        self.session
            .as_ref()
            .filter(|session| {
                handle.backend_id == VDD && session.target == TargetKey::from_handle(handle)
            })
            .ok_or_else(|| {
                DisplayError::State("display handle does not identify this VDD session".into())
            })
    }
}

impl VirtualDisplayBackend for VddBackend {
    fn probe(&self) -> Result<BackendProbeInfo, DisplayError> {
        let (available, pipe_status) = match pipe::ping() {
            Ok(Some(response)) => (
                response.eq_ignore_ascii_case("PONG"),
                format!("PING sent, reply: {response}"),
            ),
            Ok(None) => (false, "PING sent; driver supplied no reply".into()),
            Err(error) => (false, error.to_string()),
        };
        let (settings, settings_error) = match VddSettings::read(&self.settings_path) {
            Ok(settings) => (Some(settings), None),
            Err(error) => (None, Some(error.to_string())),
        };
        Ok(BackendProbeInfo {
            backend_id: VDD,
            available: available && settings.is_some(),
            supported_driver_version: Some("26.12.3.103"),
            installed_driver_version: version::installed(),
            pipe_path: Some(pipe::PATH),
            pipe_status: Some(pipe_status),
            settings_path: Some(self.settings_path.clone()),
            settings,
            settings_error,
            outputs: display_outputs()?,
        })
    }

    fn attach_and_configure(
        &mut self,
        mode: &DisplayModeSpec,
        placement: RelativePlacement,
    ) -> Result<VirtualDisplayHandle, DisplayError> {
        if self.session.is_some() {
            return Err(DisplayError::State(
                "this backend already owns an active VDD session".into(),
            ));
        }
        self.validate_mode(mode)?;
        let store = MarkerStore::local()?;
        let _guard = store.guard()?;
        if store.read()?.is_some() {
            return Err(DisplayError::State(
                "a VDD crash marker already exists; check cleanup_orphans".into(),
            ));
        }
        let initial = Topology::active()?;
        let initial_outputs = initial.outputs()?;
        if !initial_outputs
            .iter()
            .any(|output| output.primary && output.handle.backend_id != VDD)
        {
            return Err(DisplayError::State(
                "a non-MttVDD primary desktop is required".into(),
            ));
        }
        let available = available_mtt_targets()?;
        if available.len() > 1 {
            return Err(DisplayError::State(
                "multiple MttVDD targets are present; one target is required".into(),
            ));
        }
        let mut selected = available.into_iter().next();
        let mut marker = Marker::current(selected.map(TargetKey::id))?;
        store.write(&marker)?;

        let result = (|| {
            if selected.is_none() {
                self.send_driver_command(DriverCommand::SetDisplayCount(1))?;
                let deadline = Instant::now() + TOPOLOGY_TIMEOUT;
                loop {
                    let targets = available_mtt_targets()?;
                    if targets.len() > 1 {
                        return Err(DisplayError::State(
                            "driver exposed multiple MttVDD targets".into(),
                        ));
                    }
                    selected = targets.into_iter().next();
                    if selected.is_some() {
                        break;
                    }
                    if Instant::now() >= deadline {
                        return Err(DisplayError::State(
                            "MttVDD target did not appear within 3 seconds".into(),
                        ));
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
            }
            let target = selected.expect("target has been selected");
            if marker.target_id.is_none() {
                marker.target_id = Some(target.id());
                store.write(&marker)?;
            }
            Topology::active()?.configure(target, mode, placement)
        })();

        match result {
            Ok(handle) => {
                self.session = Some(Session {
                    marker,
                    target: TargetKey::from_handle(&handle),
                    placement,
                });
                Ok(handle)
            }
            Err(error) => {
                let rollback = if initial_outputs
                    .iter()
                    .any(|output| output.handle.backend_id == VDD)
                {
                    initial.restore().map(|()| 0)
                } else {
                    self.reclaim(selected.map(TargetKey::id))
                };
                match rollback.and_then(|_| store.remove()) {
                    Ok(()) => Err(error),
                    Err(cleanup_error) => Err(DisplayError::State(format!(
                        "{error}; VDD rollback failed: {cleanup_error}"
                    ))),
                }
            }
        }
    }

    fn reconfigure(
        &mut self,
        handle: &VirtualDisplayHandle,
        mode: &DisplayModeSpec,
    ) -> Result<VirtualDisplayHandle, DisplayError> {
        let session = self.session_for(handle)?;
        self.validate_mode(mode)?;
        let store = MarkerStore::local()?;
        let _guard = store.guard()?;
        if store.read()?.as_ref() != Some(&session.marker) {
            return Err(DisplayError::State(
                "VDD session marker changed since attach".into(),
            ));
        }
        let initial = Topology::active()?;
        match initial.configure(session.target, mode, session.placement) {
            Ok(handle) => Ok(handle),
            Err(error) => match initial.restore() {
                Ok(()) => Err(error),
                Err(restore) => Err(DisplayError::State(format!(
                    "{error}; VDD reconfiguration rollback failed: {restore}"
                ))),
            },
        }
    }

    fn detach_and_reclaim(&mut self, handle: &VirtualDisplayHandle) -> Result<(), DisplayError> {
        let session = self.session_for(handle)?;
        let store = MarkerStore::local()?;
        let _guard = store.guard()?;
        if store.read()?.as_ref() != Some(&session.marker) {
            return Err(DisplayError::State(
                "VDD session marker changed since attach".into(),
            ));
        }
        self.reclaim(Some(session.target.id()))?;
        store.remove()?;
        self.session = None;
        Ok(())
    }

    fn cleanup_orphans(&mut self) -> Result<usize, DisplayError> {
        let store = MarkerStore::local()?;
        let _guard = store.guard()?;
        let Some(marker) = store.read()? else {
            return Ok(0);
        };
        if marker.is_live()? {
            return Ok(0);
        }
        let reclaimed = self.reclaim(marker.target_id)?;
        store.remove()?;
        Ok(reclaimed)
    }
}

#[derive(Debug, Default)]
pub struct PhysicalMirrorBackend {
    gdi_device_name: Option<String>,
}

impl PhysicalMirrorBackend {
    pub fn for_display(gdi_device_name: impl Into<String>) -> Self {
        Self {
            gdi_device_name: Some(gdi_device_name.into()),
        }
    }

    fn selected(&self, output: &DisplayOutput) -> bool {
        output.physical
            && self
                .gdi_device_name
                .as_ref()
                .map_or(output.primary, |name| {
                    output.handle.gdi_device_name.eq_ignore_ascii_case(name)
                })
    }
}

impl VirtualDisplayBackend for PhysicalMirrorBackend {
    fn probe(&self) -> Result<BackendProbeInfo, DisplayError> {
        let outputs: Vec<_> = display_outputs()?
            .into_iter()
            .filter(|output| output.physical)
            .collect();
        Ok(BackendProbeInfo {
            backend_id: PHYSICAL,
            available: outputs.iter().any(|output| self.selected(output)),
            supported_driver_version: None,
            installed_driver_version: None,
            pipe_path: None,
            pipe_status: None,
            settings_path: None,
            settings: None,
            settings_error: None,
            outputs,
        })
    }

    fn attach_and_configure(
        &mut self,
        _mode: &DisplayModeSpec,
        _placement: RelativePlacement,
    ) -> Result<VirtualDisplayHandle, DisplayError> {
        self.probe()?
            .outputs
            .into_iter()
            .find(|output| self.selected(output))
            .map(|output| output.handle)
            .ok_or_else(|| {
                DisplayError::State("requested active physical display was not found".into())
            })
    }

    fn reconfigure(
        &mut self,
        handle: &VirtualDisplayHandle,
        _mode: &DisplayModeSpec,
    ) -> Result<VirtualDisplayHandle, DisplayError> {
        display_outputs()?
            .into_iter()
            .find(|output| {
                output.physical
                    && handle.backend_id == PHYSICAL
                    && TargetKey::from_handle(&output.handle) == TargetKey::from_handle(handle)
            })
            .map(|output| output.handle)
            .ok_or_else(|| DisplayError::State("physical display is no longer active".into()))
    }

    fn detach_and_reclaim(&mut self, _handle: &VirtualDisplayHandle) -> Result<(), DisplayError> {
        Ok(())
    }

    fn cleanup_orphans(&mut self) -> Result<usize, DisplayError> {
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_probe_lists_only_physical_outputs_and_honors_selection() {
        let probe = PhysicalMirrorBackend::default().probe().unwrap();
        assert_eq!(probe.backend_id, PHYSICAL);
        assert_eq!(
            probe.available,
            probe.outputs.iter().any(|output| output.primary)
        );
        assert!(probe
            .outputs
            .iter()
            .all(|output| output.physical && output.handle.backend_id == PHYSICAL));
        let missing = PhysicalMirrorBackend::for_display(r"\\.\DISPLAY2147483647")
            .probe()
            .unwrap();
        assert!(!missing.available);
        if let Some(output) = probe.outputs.first() {
            let selected = PhysicalMirrorBackend::for_display(&output.handle.gdi_device_name)
                .probe()
                .unwrap();
            assert!(selected.available);
        }
    }
}
