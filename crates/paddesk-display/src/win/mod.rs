mod marker;
mod pipe;
mod topology;
mod version;

pub use pipe::DriverCommand;

use self::{
    marker::{LeaseStage, Marker, MarkerStore},
    topology::{available_mtt_targets, TargetKey, Topology},
};
use crate::{
    BackendProbeInfo, DisplayError, DisplayLayout, DisplayModeSpec, DisplayOutput,
    RelativePlacement, VddMode, VddSettings, VirtualDisplayBackend, VirtualDisplayHandle,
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

struct Session {
    marker: Marker,
    target: Option<TargetKey>,
    rollback: Option<Topology>,
    layout: DisplayLayout,
}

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

    /// Recover a marker left by this process after its display controller has stopped.
    /// The caller must serialize this operation with all controller starts in this process.
    pub fn cleanup_orphans_after_shutdown(&mut self) -> Result<usize, DisplayError> {
        self.cleanup_markers(true)
    }

    fn cleanup_markers(&mut self, controller_stopped: bool) -> Result<usize, DisplayError> {
        let store = MarkerStore::local()?;
        let _guard = store.guard()?;
        let Some(marker) = store.read()? else {
            return Ok(0);
        };
        if marker.is_live()? && !(controller_stopped && marker.belongs_to_current_process()?) {
            return Ok(0);
        }
        let reclaimed = Self::reclaim(&marker)?;
        store.remove()?;
        Ok(reclaimed)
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

    fn reclaim(marker: &Marker) -> Result<usize, DisplayError> {
        let current = Topology::active()?;
        let outputs = current.outputs()?;
        let Some(key) = reclaim_target(marker, &outputs)? else {
            if marker.stage == LeaseStage::Enabling && available_mtt_targets()?.is_empty() {
                return Err(DisplayError::State(
                    "MttVDD enable outcome is unknown; marker retained. Verify or restart the driver before retrying recovery.".into(),
                ));
            }
            return Ok(0);
        };
        current.disable(key)?;
        if reclaim_target(marker, &display_outputs()?)?.is_some() {
            return Err(DisplayError::State(
                "MttVDD target remains active after reclaim".into(),
            ));
        }
        Ok(1)
    }

    fn rollback(&mut self, store: &MarkerStore) -> Result<(), DisplayError> {
        let session = self.session.as_ref().expect("pending VDD lease");
        if store.read()?.as_ref() != Some(&session.marker) {
            return Err(DisplayError::State("pending VDD marker changed".into()));
        }
        complete_rollback(&mut self.session, |session| {
            if let Some(initial) = &session.rollback {
                initial.restore()?;
            } else {
                Self::reclaim(&session.marker)?;
            }
            store.remove()
        })
    }

    fn session_for(&self, handle: &VirtualDisplayHandle) -> Result<&Session, DisplayError> {
        self.session
            .as_ref()
            .filter(|session| {
                handle.backend_id == VDD && session.target == Some(TargetKey::from_handle(handle))
            })
            .ok_or_else(|| {
                DisplayError::State("display handle does not identify this VDD session".into())
            })
    }
}

fn complete_rollback<T>(
    pending: &mut Option<T>,
    rollback: impl FnOnce(&T) -> Result<(), DisplayError>,
) -> Result<(), DisplayError> {
    if let Some(lease) = pending {
        rollback(lease)?;
        *pending = None;
    }
    Ok(())
}

fn vdd_output(
    outputs: &[DisplayOutput],
    handle: &VirtualDisplayHandle,
) -> Result<VirtualDisplayHandle, DisplayError> {
    outputs
        .iter()
        .find(|output| {
            output.handle.backend_id == VDD
                && TargetKey::from_handle(&output.handle) == TargetKey::from_handle(handle)
        })
        .map(|output| output.handle.clone())
        .ok_or_else(|| DisplayError::State("MttVDD display is no longer active".into()))
}

fn live_layout(
    outputs: &[DisplayOutput],
    handle: &VirtualDisplayHandle,
) -> Result<DisplayLayout, DisplayError> {
    let primary = outputs
        .iter()
        .find(|output| output.primary && output.handle.backend_id != VDD)
        .ok_or_else(|| DisplayError::State("no non-MttVDD primary display".into()))?;
    let others: Vec<_> = outputs
        .iter()
        .filter(|output| {
            !output.primary
                && TargetKey::from_handle(&output.handle) != TargetKey::from_handle(handle)
        })
        .map(|output| output.handle.virtual_bounds)
        .collect();
    Ok(DisplayLayout::from_desktop_bounds(
        primary.handle.virtual_bounds,
        &others,
        vdd_output(outputs, handle)?.virtual_bounds,
    ))
}

fn reclaim_target(
    marker: &Marker,
    outputs: &[DisplayOutput],
) -> Result<Option<TargetKey>, DisplayError> {
    let mut candidates = outputs
        .iter()
        .filter(|output| output.handle.backend_id == VDD);
    let Some(output) = candidates.next() else {
        return Ok(None);
    };
    let matches = marker.paths.as_ref().is_none_or(|paths| {
        (!paths.monitor.is_empty()
            && paths
                .monitor
                .eq_ignore_ascii_case(&output.monitor_device_path))
            || (!paths.adapter.is_empty()
                && paths
                    .adapter
                    .eq_ignore_ascii_case(&output.adapter_device_path))
    });
    if candidates.next().is_some()
        || output.primary
        || !matches
        || !outputs
            .iter()
            .any(|output| output.primary && output.handle.backend_id != VDD)
    {
        return Err(DisplayError::State(
            "Cannot identify a unique non-primary MttVDD target for recovery. Check Windows Display Settings and disconnect extra MttVDD targets, then retry. The crash marker was retained.".into(),
        ));
    }
    Ok(Some(TargetKey::from_handle(&output.handle)))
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
        self.attach_and_configure_layout(mode, placement.into())
    }

    fn attach_and_configure_layout(
        &mut self,
        mode: &DisplayModeSpec,
        layout: DisplayLayout,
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
        let mut marker = Marker::current(selected.as_ref().map(|(_, paths)| paths.clone()))?;
        store.write(&marker)?;
        self.session = Some(Session {
            marker: marker.clone(),
            target: None,
            rollback: initial_outputs
                .iter()
                .any(|output| output.handle.backend_id == VDD)
                .then_some(initial),
            layout,
        });

        let result = (|| {
            if selected.is_none() {
                marker.stage = LeaseStage::Enabling;
                store.write(&marker)?;
                self.session.as_mut().unwrap().marker = marker.clone();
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
            let (target, paths) = selected.expect("target has been selected");
            marker.paths = Some(paths);
            marker.stage = LeaseStage::Attaching;
            store.write(&marker)?;
            self.session.as_mut().unwrap().marker = marker.clone();

            let topology = Topology::active()?;
            let layout = self.session.as_ref().unwrap().layout;
            let handle = if layout.offset == 0 {
                topology.configure(target, mode, layout.edge)?
            } else {
                topology.configure_layout(target, mode, layout)?
            };
            marker.stage = LeaseStage::Active;
            store.write(&marker)?;
            let session = self.session.as_mut().unwrap();
            session.marker = marker;
            session.target = Some(TargetKey::from_handle(&handle));
            session.rollback = None;
            Ok(handle)
        })();

        match result {
            Ok(handle) => Ok(handle),
            Err(error) => match self.rollback(&store) {
                Ok(()) => Err(error),
                Err(cleanup_error) => Err(DisplayError::State(format!(
                    "{error}; VDD rollback failed: {cleanup_error}"
                ))),
            },
        }
    }

    fn reconfigure(
        &mut self,
        handle: &VirtualDisplayHandle,
        mode: &DisplayModeSpec,
    ) -> Result<VirtualDisplayHandle, DisplayError> {
        self.reconfigure_layout(handle, mode, None)
    }

    fn reconfigure_layout(
        &mut self,
        handle: &VirtualDisplayHandle,
        mode: &DisplayModeSpec,
        layout: Option<DisplayLayout>,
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
        let layout = match layout {
            Some(layout) => layout,
            None => live_layout(&initial.outputs()?, handle)?,
        };
        match initial.configure_layout(TargetKey::from_handle(handle), mode, layout) {
            Ok(handle) => {
                self.session.as_mut().unwrap().layout = layout;
                Ok(handle)
            }
            Err(error) => match initial.restore() {
                Ok(()) => Err(error),
                Err(restore) => Err(DisplayError::State(format!(
                    "{error}; VDD reconfiguration rollback failed: {restore}"
                ))),
            },
        }
    }

    fn current_layout(
        &self,
        handle: &VirtualDisplayHandle,
    ) -> Result<Option<DisplayLayout>, DisplayError> {
        self.session_for(handle)?;
        live_layout(&display_outputs()?, handle).map(Some)
    }

    fn refresh_handle(
        &self,
        handle: &VirtualDisplayHandle,
    ) -> Result<VirtualDisplayHandle, DisplayError> {
        self.session_for(handle)?;
        vdd_output(&display_outputs()?, handle)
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
        Self::reclaim(&session.marker)?;
        store.remove()?;
        self.session = None;
        Ok(())
    }

    fn reclaim_pending(&mut self) -> Result<(), DisplayError> {
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.target.is_none())
        {
            let store = MarkerStore::local()?;
            let _guard = store.guard()?;
            self.rollback(&store)?;
        }
        Ok(())
    }

    fn cleanup_orphans(&mut self) -> Result<usize, DisplayError> {
        self.cleanup_markers(false)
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
        self.refresh_handle(handle)
    }

    fn refresh_handle(
        &self,
        handle: &VirtualDisplayHandle,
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
    fn orphan_reclaim_resolves_reenumerated_target_and_rejects_ambiguity() {
        let paths = marker::DevicePaths {
            adapter: "mttvdd-adapter".into(),
            monitor: "monitor".into(),
        };
        let marker = Marker::current(Some(paths.clone())).unwrap();
        let output = |id, primary, backend: &str| DisplayOutput {
            handle: VirtualDisplayHandle {
                backend_id: backend.into(),
                adapter_luid: (0, id),
                target_id: id,
                gdi_device_name: String::new(),
                virtual_bounds: crate::RectI32 {
                    left: 0,
                    top: 0,
                    width: 1,
                    height: 1,
                },
            },
            friendly_name: String::new(),
            monitor_device_path: paths.monitor.clone(),
            adapter_device_path: paths.adapter.clone(),
            primary,
            physical: primary,
            refresh_hz: (60, 1),
            orientation: crate::Orientation::Landscape,
        };
        let before = output(9, false, VDD);
        let after = output(36, false, VDD);
        let expected = TargetKey::from_handle(&after.handle);
        assert_ne!(TargetKey::from_handle(&before.handle), expected);
        let mut outputs = vec![output(1, true, PHYSICAL), after];
        assert_eq!(reclaim_target(&marker, &outputs).unwrap(), Some(expected));
        outputs.push(before);
        assert!(reclaim_target(&marker, &outputs).is_err());
    }

    #[test]
    fn failed_attach_rollback_keeps_lease_for_retry() {
        let mut pending = Some("attach failed");
        assert!(complete_rollback(&mut pending, |_| Err(DisplayError::State(
            "temporary topology failure".into()
        )))
        .is_err());
        assert!(pending.is_some());
        complete_rollback(&mut pending, |_| Ok(())).unwrap();
        assert!(pending.is_none());
    }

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
