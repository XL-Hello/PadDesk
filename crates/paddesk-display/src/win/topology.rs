use super::{marker::DevicePaths, win_error};
use crate::{
    DisplayError, DisplayLayout, DisplayModeSpec, DisplayOutput, Orientation, RectI32,
    RelativePlacement, VirtualDisplayHandle,
};
use std::{
    collections::{HashMap, HashSet},
    mem::size_of,
};
use windows::Win32::{
    Devices::Display::*,
    Foundation::{ERROR_INSUFFICIENT_BUFFER, LUID, POINTL},
    Graphics::Gdi::{
        EnumDisplaySettingsExW, DEVMODEW, DISPLAYCONFIG_PATH_ACTIVE,
        DISPLAYCONFIG_PATH_MODE_IDX_INVALID, DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE,
        EDS_ROTATEDMODE, ENUM_CURRENT_SETTINGS,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct TargetKey((i32, u32), u32);

impl TargetKey {
    pub(super) fn from_handle(handle: &VirtualDisplayHandle) -> Self {
        Self(handle.adapter_luid, handle.target_id)
    }

    fn from_path(path: &DISPLAYCONFIG_PATH_INFO) -> Self {
        Self(luid(path.targetInfo.adapterId), path.targetInfo.id)
    }
}

fn luid(id: LUID) -> (i32, u32) {
    (id.HighPart, id.LowPart)
}

fn ccd_status(operation: &'static str, code: u32) -> Result<(), DisplayError> {
    if code == 0 {
        Ok(())
    } else {
        Err(win_error(
            operation,
            windows::core::Error::from_hresult(windows::core::HRESULT::from_win32(code)),
        ))
    }
}

#[derive(Clone)]
pub(super) struct Topology {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

fn query(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<Topology, DisplayError> {
    let flags = flags | QDC_VIRTUAL_MODE_AWARE;
    for _ in 0..8 {
        let (mut path_count, mut mode_count) = (0, 0);
        // SAFETY: Both counts are separate writable u32 values. These flags require no topology ID.
        let status =
            unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
        ccd_status("GetDisplayConfigBufferSizes", status.0)?;
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: Both vectors are initialized with the stated capacities and remain live for the call.
        let status = unsafe {
            QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        ccd_status("QueryDisplayConfig", status.0)?;
        paths.truncate(path_count as usize);
        modes.truncate(mode_count as usize);
        return Ok(Topology { paths, modes });
    }
    Err(DisplayError::State(
        "display topology changed repeatedly during query".into(),
    ))
}

fn utf16(chars: &[u16]) -> String {
    String::from_utf16_lossy(chars.split(|unit| *unit == 0).next().unwrap_or_default())
}

const _: () = {
    assert!(std::mem::offset_of!(DISPLAYCONFIG_ADAPTER_NAME, header) == 0);
    assert!(std::mem::offset_of!(DISPLAYCONFIG_TARGET_DEVICE_NAME, header) == 0);
    assert!(std::mem::offset_of!(DISPLAYCONFIG_SOURCE_DEVICE_NAME, header) == 0);
};

fn adapter_path(id: LUID) -> Result<String, DisplayError> {
    let mut name = DISPLAYCONFIG_ADAPTER_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
            adapterId: id,
            id: 0,
        },
        ..Default::default()
    };
    // SAFETY: The offset-zero header describes the entire writable repr(C) packet.
    // The raw pointer derives from the whole packet, which is exclusive for the call.
    let status = unsafe {
        DisplayConfigGetDeviceInfo((&raw mut name).cast::<DISPLAYCONFIG_DEVICE_INFO_HEADER>())
    };
    ccd_status("query display adapter name", status as u32)?;
    Ok(utf16(&name.adapterDevicePath))
}

fn target_names(path: &DISPLAYCONFIG_PATH_INFO) -> (String, String) {
    let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: The offset-zero header describes the entire writable repr(C) packet.
    // The raw pointer derives from the whole packet, which is exclusive for the call.
    let status = unsafe {
        DisplayConfigGetDeviceInfo((&raw mut name).cast::<DISPLAYCONFIG_DEVICE_INFO_HEADER>())
    };
    if status == 0 {
        (
            utf16(&name.monitorFriendlyDeviceName),
            utf16(&name.monitorDevicePath),
        )
    } else {
        (String::new(), String::new())
    }
}

fn source_name(path: &DISPLAYCONFIG_PATH_INFO) -> Result<String, DisplayError> {
    let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: The offset-zero header describes the entire writable repr(C) packet.
    // The raw pointer derives from the whole packet, which is exclusive for the call.
    let status = unsafe {
        DisplayConfigGetDeviceInfo((&raw mut name).cast::<DISPLAYCONFIG_DEVICE_INFO_HEADER>())
    };
    ccd_status("query GDI source name", status as u32)?;
    Ok(utf16(&name.viewGdiDeviceName))
}

fn is_mtt_vdd(adapter: &str, monitor: &str) -> bool {
    [adapter, monitor].iter().any(|path| {
        path.to_ascii_uppercase()
            .split('#')
            .any(|component| component == "MTTVDD")
    })
}

fn same_rate((rate, divisor): (u32, u32), (other_rate, other_divisor): (u32, u32)) -> bool {
    u64::from(rate) * u64::from(other_divisor) == u64::from(other_rate) * u64::from(divisor)
}

fn rotation(orientation: Orientation) -> DISPLAYCONFIG_ROTATION {
    match orientation {
        Orientation::Landscape => DISPLAYCONFIG_ROTATION_IDENTITY,
        Orientation::Portrait => DISPLAYCONFIG_ROTATION_ROTATE90,
        Orientation::Flipped => DISPLAYCONFIG_ROTATION_ROTATE180,
        Orientation::PortraitFlipped => DISPLAYCONFIG_ROTATION_ROTATE270,
    }
}

fn orientation(rotation: DISPLAYCONFIG_ROTATION) -> Orientation {
    match rotation {
        DISPLAYCONFIG_ROTATION_ROTATE90 => Orientation::Portrait,
        DISPLAYCONFIG_ROTATION_ROTATE180 => Orientation::Flipped,
        DISPLAYCONFIG_ROTATION_ROTATE270 => Orientation::PortraitFlipped,
        _ => Orientation::Landscape,
    }
}

fn source_id(path: &DISPLAYCONFIG_PATH_INFO) -> ((i32, u32), u32) {
    (luid(path.sourceInfo.adapterId), path.sourceInfo.id)
}

fn desktop_bounds(gdi_name: &str) -> Result<RectI32, DisplayError> {
    let name: Vec<_> = gdi_name.encode_utf16().chain([0]).collect();
    let device = windows::core::PCWSTR(name.as_ptr());
    let mut current = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: The NUL-terminated name and initialized DEVMODE remain live during the call.
    if !unsafe {
        EnumDisplaySettingsExW(device, ENUM_CURRENT_SETTINGS, &mut current, EDS_ROTATEDMODE)
    }
    .as_bool()
    {
        return Err(DisplayError::State(format!(
            "could not read current desktop bounds for {gdi_name}"
        )));
    }
    // SAFETY: EnumDisplaySettingsExW populates the display member (not the printer member).
    let position = unsafe { current.Anonymous1.Anonymous2.dmPosition };
    Ok(RectI32 {
        left: position.x,
        top: position.y,
        width: i32::try_from(current.dmPelsWidth).map_err(|_| DisplayError::InvalidBounds)?,
        height: i32::try_from(current.dmPelsHeight).map_err(|_| DisplayError::InvalidBounds)?,
    })
}

fn supports_virtual_mode(path: &DISPLAYCONFIG_PATH_INFO) -> bool {
    path.flags & DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE != 0
}

fn source_index(path: &DISPLAYCONFIG_PATH_INFO) -> u32 {
    // SAFETY: The union uses the two 16-bit fields when a virtual-aware query returns
    // DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE. The mode index is the upper half.
    unsafe {
        if supports_virtual_mode(path) {
            path.sourceInfo.Anonymous.Anonymous._bitfield >> 16
        } else {
            path.sourceInfo.Anonymous.modeInfoIdx
        }
    }
}

impl Topology {
    pub(super) fn active() -> Result<Self, DisplayError> {
        query(QDC_ONLY_ACTIVE_PATHS)
    }

    fn source_mode(
        &self,
        path: &DISPLAYCONFIG_PATH_INFO,
    ) -> Result<DISPLAYCONFIG_SOURCE_MODE, DisplayError> {
        let index = source_index(path) as usize;
        let mode = self
            .modes
            .get(index)
            .filter(|mode| {
                mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                    && (luid(mode.adapterId), mode.id) == source_id(path)
            })
            .ok_or_else(|| {
                DisplayError::State("active display path has no valid source mode".into())
            })?;
        // SAFETY: The tag and source identity were verified against the path above.
        Ok(unsafe { mode.Anonymous.sourceMode })
    }

    fn output(&self, path: &DISPLAYCONFIG_PATH_INFO) -> Result<DisplayOutput, DisplayError> {
        let (friendly_name, monitor_device_path) = target_names(path);
        let adapter_device_path = adapter_path(path.targetInfo.adapterId)?;
        let gdi_device_name = source_name(path)?;
        // CCD supplies the path and rotation, while GDI reports the resulting desktop
        // rectangle in pixels. For MttVDD at 90/270 degrees the source surface can
        // retain its unrotated dimensions.
        let bounds = desktop_bounds(&gdi_device_name)?;
        let mtt_vdd = is_mtt_vdd(&adapter_device_path, &monitor_device_path);
        let physical = !mtt_vdd
            && ![
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST,
            ]
            .contains(&path.targetInfo.outputTechnology);
        let TargetKey(adapter_luid, target_id) = TargetKey::from_path(path);
        Ok(DisplayOutput {
            handle: VirtualDisplayHandle {
                backend_id: if mtt_vdd {
                    "mtt-vdd"
                } else if physical {
                    "physical-mirror"
                } else {
                    "other-display"
                }
                .into(),
                adapter_luid,
                target_id,
                gdi_device_name,
                virtual_bounds: bounds,
            },
            friendly_name,
            monitor_device_path,
            adapter_device_path,
            primary: bounds.left == 0 && bounds.top == 0,
            physical,
            refresh_hz: (
                path.targetInfo.refreshRate.Numerator,
                path.targetInfo.refreshRate.Denominator,
            ),
            orientation: orientation(path.targetInfo.rotation),
        })
    }

    pub(super) fn outputs(&self) -> Result<Vec<DisplayOutput>, DisplayError> {
        self.paths.iter().map(|path| self.output(path)).collect()
    }

    fn apply(&self, flags: SET_DISPLAY_CONFIG_FLAGS) -> Result<(), DisplayError> {
        // SAFETY: The slices are valid for the whole synchronous call and indexes refer to these modes.
        let status = unsafe {
            SetDisplayConfig(
                Some(&self.paths),
                Some(&self.modes),
                flags | SDC_VIRTUAL_MODE_AWARE,
            )
        };
        ccd_status("SetDisplayConfig", status as u32)
    }

    pub(super) fn disable(mut self, target: TargetKey) -> Result<(), DisplayError> {
        self.paths
            .retain(|path| TargetKey::from_path(path) != target);
        if self.paths.is_empty() {
            return Err(DisplayError::State(
                "refusing to disable the last active display".into(),
            ));
        }
        self.restore()
    }

    pub(super) fn restore(&self) -> Result<(), DisplayError> {
        self.apply(SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_SAVE_TO_DATABASE)
    }

    pub(super) fn configure(
        &self,
        target: TargetKey,
        mode: &DisplayModeSpec,
        placement: RelativePlacement,
    ) -> Result<VirtualDisplayHandle, DisplayError> {
        self.configure_layout(target, mode, placement.into())
    }

    pub(super) fn configure_layout(
        &self,
        target: TargetKey,
        mode: &DisplayModeSpec,
        layout: DisplayLayout,
    ) -> Result<VirtualDisplayHandle, DisplayError> {
        let placement = layout.edge;
        let outputs = self.outputs()?;
        let primary = outputs
            .iter()
            .find(|output| output.primary && output.handle.backend_id != "mtt-vdd")
            .ok_or_else(|| {
                DisplayError::State(
                    "no non-MttVDD primary display; move the primary before configuring VDD".into(),
                )
            })?;
        let primary_key = TargetKey::from_handle(&primary.handle);
        let (width, height) = mode.desktop_size();
        let others: Vec<_> = outputs
            .iter()
            .filter(|output| !output.primary && TargetKey::from_handle(&output.handle) != target)
            .map(|output| output.handle.virtual_bounds)
            .collect();
        let bounds = layout.bounds(primary.handle.virtual_bounds, &others, width, height)?;
        if placement == RelativePlacement::Mirror
            && (width != bounds.width as u32 || height != bounds.height as u32)
        {
            return Err(DisplayError::State(
                "VDD mirror mode must match the primary desktop dimensions".into(),
            ));
        }

        let mut next = self.clone();
        next.paths
            .retain(|path| TargetKey::from_path(path) != target);
        let available = query(QDC_ALL_PATHS)?;
        let primary_path = self
            .paths
            .iter()
            .find(|path| TargetKey::from_path(path) == primary_key)
            .unwrap();
        let primary_source = source_id(primary_path);
        let mut paths = available.paths.iter().filter(|path| {
            TargetKey::from_path(path) == target && path.targetInfo.targetAvailable.as_bool()
        });

        let occupied: HashSet<_> = next.paths.iter().map(source_id).collect();
        let mut path = *paths
            .find(|path| {
                if placement == RelativePlacement::Mirror {
                    if supports_virtual_mode(primary_path) {
                        supports_virtual_mode(path) && !occupied.contains(&source_id(path))
                    } else {
                        !supports_virtual_mode(path) && source_id(path) == primary_source
                    }
                } else {
                    !occupied.contains(&source_id(path))
                }
            })
            .ok_or_else(|| {
                DisplayError::State(
                    "no compatible DisplayConfig source for the requested MttVDD placement".into(),
                )
            })?;

        let active_path = self
            .paths
            .iter()
            .find(|path| TargetKey::from_path(path) == target);
        let source_index = if source_id(&path) == primary_source {
            source_index(primary_path)
        } else {
            let source_mode = if placement == RelativePlacement::Mirror {
                self.source_mode(primary_path)?
            } else {
                DISPLAYCONFIG_SOURCE_MODE {
                    width,
                    height,
                    pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
                    position: POINTL {
                        x: bounds.left,
                        y: bounds.top,
                    },
                }
            };
            let entry = DISPLAYCONFIG_MODE_INFO {
                infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
                id: path.sourceInfo.id,
                adapterId: path.sourceInfo.adapterId,
                Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
                    sourceMode: source_mode,
                },
            };
            match active_path.filter(|active| source_id(active) == source_id(&path)) {
                Some(active) => {
                    // A source can only occur once in the submitted mode table.
                    self.source_mode(active)?;
                    let index = source_index(active);
                    next.modes[index as usize] = entry;
                    index
                }
                None => {
                    let index = next.modes.len() as u32;
                    next.modes.push(entry);
                    index
                }
            }
        };
        path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
        // Ask CCD to choose an advertised target timing. For virtual paths, also
        // invalidate the desktop image info so CCD recalculates it from the new source.
        if supports_virtual_mode(&path) {
            if source_index >= u32::from(u16::MAX) {
                return Err(DisplayError::State(
                    "DisplayConfig source mode table exceeds virtual-mode index range".into(),
                ));
            }
            path.sourceInfo.Anonymous.Anonymous = DISPLAYCONFIG_PATH_SOURCE_INFO_0_0 {
                _bitfield: (source_index << 16) | u32::from(u16::MAX),
            };
        } else {
            path.sourceInfo.Anonymous.modeInfoIdx = source_index;
        }
        path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        path.targetInfo.rotation = rotation(mode.orientation);
        path.targetInfo.scaling = DISPLAYCONFIG_SCALING_IDENTITY;
        path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
            Numerator: mode.refresh_hz,
            Denominator: 1,
        };
        path.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
        next.paths.push(path);

        next.apply(
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE,
        )?;
        let updated = Self::active()?.outputs()?;
        for previous in outputs
            .iter()
            .filter(|output| TargetKey::from_handle(&output.handle) != target)
        {
            let unchanged = updated.iter().any(|output| {
                TargetKey::from_handle(&output.handle) == TargetKey::from_handle(&previous.handle)
                    && output.handle.virtual_bounds == previous.handle.virtual_bounds
                    && output.orientation == previous.orientation
                    && same_rate(output.refresh_hz, previous.refresh_hz)
            });
            if !unchanged {
                return Err(DisplayError::State(format!(
                    "SetDisplayConfig changed the mode of existing display {}",
                    previous.handle.gdi_device_name
                )));
            }
        }

        let output = updated
            .into_iter()
            .find(|output| TargetKey::from_handle(&output.handle) == target)
            .ok_or_else(|| {
                DisplayError::State("MttVDD target is not active after SetDisplayConfig".into())
            })?;
        let (rate, denominator) = output.refresh_hz;
        if output.handle.virtual_bounds != bounds
            || output.orientation != mode.orientation
            || denominator == 0
            || rate.abs_diff(mode.refresh_hz.saturating_mul(denominator)) > denominator / 2
        {
            return Err(DisplayError::State(format!(
                "MttVDD readback is {:?} at {rate}/{denominator} Hz ({:?}); expected {bounds:?} at {} Hz ({:?})",
                output.handle.virtual_bounds, output.orientation, mode.refresh_hz, mode.orientation,
            )));
        }
        Ok(output.handle)
    }
}

pub(super) fn available_mtt_targets() -> Result<HashMap<TargetKey, DevicePaths>, DisplayError> {
    let all = query(QDC_ALL_PATHS)?;
    let mut targets = HashMap::new();
    let mut inspected = HashSet::new();
    for path in &all.paths {
        let key = TargetKey::from_path(path);
        if (path.targetInfo.targetAvailable.as_bool()
            || path.flags & DISPLAYCONFIG_PATH_ACTIVE != 0)
            && inspected.insert(key)
        {
            let adapter = adapter_path(path.targetInfo.adapterId)?;
            let (_, monitor) = target_names(path);
            if is_mtt_vdd(&adapter, &monitor) {
                targets.insert(key, DevicePaths { adapter, monitor });
            }
        }
    }
    Ok(targets)
}
