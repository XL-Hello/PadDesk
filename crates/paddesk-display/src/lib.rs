//! Display topology control for the PadDesk Windows host.

use std::path::PathBuf;

mod settings;
pub use settings::{VddMode, VddSettings};

#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::{display_outputs, DriverCommand, PhysicalMirrorBackend, VddBackend};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Orientation {
    #[default]
    Landscape,
    Portrait,
    Flipped,
    PortraitFlipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayModeSpec {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub orientation: Orientation,
    /// Recommended Windows DPI scaling. Display topology does not set per-monitor DPI.
    pub scale_percent: u32,
}

impl DisplayModeSpec {
    #[cfg(windows)]
    fn desktop_size(&self) -> (u32, u32) {
        match self.orientation {
            Orientation::Landscape | Orientation::Flipped => (self.width, self.height),
            Orientation::Portrait | Orientation::PortraitFlipped => (self.height, self.width),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelativePlacement {
    RightOfPrimary,
    LeftOfPrimary,
    AbovePrimary,
    BelowPrimary,
    Mirror,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectI32 {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl RelativePlacement {
    /// Finds the closest free position along the selected edge of the primary.
    /// Mirror shares the primary desktop rectangle.
    pub fn bounds(
        self,
        primary: RectI32,
        other_displays: &[RectI32],
        width: u32,
        height: u32,
    ) -> Result<RectI32, DisplayError> {
        if self == Self::Mirror {
            return Ok(primary);
        }
        let (width, height) = (i64::from(width), i64::from(height));
        let (primary_left, primary_top) = (i64::from(primary.left), i64::from(primary.top));
        let (mut left, mut top) = match self {
            Self::RightOfPrimary => (primary_left + i64::from(primary.width), primary_top),
            Self::LeftOfPrimary => (primary_left - width, primary_top),
            Self::AbovePrimary => (primary_left, primary_top - height),
            Self::BelowPrimary => (primary_left, primary_top + i64::from(primary.height)),
            Self::Mirror => unreachable!(),
        };

        while let Some(other) = other_displays.iter().find(|other| {
            let (x, y) = (i64::from(other.left), i64::from(other.top));
            left < x + i64::from(other.width)
                && x < left + width
                && top < y + i64::from(other.height)
                && y < top + height
        }) {
            match self {
                Self::RightOfPrimary => left = i64::from(other.left) + i64::from(other.width),
                Self::LeftOfPrimary => left = i64::from(other.left) - width,
                Self::AbovePrimary => top = i64::from(other.top) - height,
                Self::BelowPrimary => top = i64::from(other.top) + i64::from(other.height),
                Self::Mirror => unreachable!(),
            }
        }

        let checked = |value| i32::try_from(value).map_err(|_| DisplayError::InvalidBounds);
        if width == 0 || height == 0 {
            return Err(DisplayError::InvalidBounds);
        }
        checked(left + width)?;
        checked(top + height)?;
        Ok(RectI32 {
            left: checked(left)?,
            top: checked(top)?,
            width: checked(width)?,
            height: checked(height)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualDisplayHandle {
    pub backend_id: String,
    pub adapter_luid: (i32, u32),
    pub target_id: u32,
    pub gdi_device_name: String,
    pub virtual_bounds: RectI32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayOutput {
    pub handle: VirtualDisplayHandle,
    pub friendly_name: String,
    pub monitor_device_path: String,
    pub adapter_device_path: String,
    pub primary: bool,
    pub physical: bool,
    pub refresh_hz: (u32, u32),
    pub orientation: Orientation,
}

#[derive(Debug, Clone)]
pub struct BackendProbeInfo {
    pub backend_id: &'static str,
    pub available: bool,
    /// Driver release this backend implements.
    pub supported_driver_version: Option<&'static str>,
    pub installed_driver_version: Option<String>,
    pub pipe_path: Option<&'static str>,
    pub pipe_status: Option<String>,
    pub settings_path: Option<PathBuf>,
    pub settings: Option<VddSettings>,
    pub settings_error: Option<String>,
    pub outputs: Vec<DisplayOutput>,
}

#[derive(Debug, thiserror::Error)]
pub enum DisplayError {
    #[error("{0}")]
    State(String),
    #[error("display bounds are empty or exceed the virtual desktop coordinate range")]
    InvalidBounds,
    #[error("invalid VDD settings: {0}")]
    Settings(String),
    #[error("{action} ({path}): {source}")]
    File {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[cfg(windows)]
    #[error("{action}: {source}")]
    Windows {
        action: &'static str,
        #[source]
        source: windows::core::Error,
    },
}

pub trait VirtualDisplayBackend: Send + Sync {
    fn probe(&self) -> Result<BackendProbeInfo, DisplayError>;

    fn attach_and_configure(
        &mut self,
        mode: &DisplayModeSpec,
        placement: RelativePlacement,
    ) -> Result<VirtualDisplayHandle, DisplayError>;

    fn reconfigure(
        &mut self,
        handle: &VirtualDisplayHandle,
        mode: &DisplayModeSpec,
    ) -> Result<VirtualDisplayHandle, DisplayError>;

    fn detach_and_reclaim(&mut self, handle: &VirtualDisplayHandle) -> Result<(), DisplayError>;

    fn reclaim_pending(&mut self) -> Result<(), DisplayError> {
        Ok(())
    }

    fn cleanup_orphans(&mut self) -> Result<usize, DisplayError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIMARY: RectI32 = RectI32 {
        left: 0,
        top: 0,
        width: 2560,
        height: 1600,
    };

    #[test]
    fn extends_in_all_four_directions() {
        for (placement, left, top) in [
            (RelativePlacement::RightOfPrimary, 2560, 0),
            (RelativePlacement::LeftOfPrimary, -1920, 0),
            (RelativePlacement::AbovePrimary, 0, -1200),
            (RelativePlacement::BelowPrimary, 0, 1600),
        ] {
            assert_eq!(
                placement.bounds(PRIMARY, &[], 1920, 1200).unwrap(),
                RectI32 {
                    left,
                    top,
                    width: 1920,
                    height: 1200
                }
            );
        }
    }

    #[test]
    fn skips_other_desktops_on_requested_side() {
        let occupied = RectI32 {
            left: -1280,
            top: -200,
            width: 1280,
            height: 1024,
        };
        assert_eq!(
            RelativePlacement::LeftOfPrimary
                .bounds(PRIMARY, &[occupied], 1920, 1200)
                .unwrap()
                .left,
            -3200
        );
    }

    #[test]
    fn rejects_invalid_dimensions() {
        assert!(RelativePlacement::RightOfPrimary
            .bounds(PRIMARY, &[], 0, 1200)
            .is_err());
        assert!(RelativePlacement::RightOfPrimary
            .bounds(PRIMARY, &[], i32::MAX as u32, 1200)
            .is_err());
    }
}
