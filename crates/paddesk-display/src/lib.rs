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

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelativePlacement {
    RightOfPrimary,
    LeftOfPrimary,
    AbovePrimary,
    BelowPrimary,
    Mirror,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayLayout {
    pub edge: RelativePlacement,
    pub offset: i32,
    /// Previous virtual bounds relative to primary, when attached to another display.
    pub secondary_anchor: Option<RectI32>,
}

impl From<RelativePlacement> for DisplayLayout {
    fn from(edge: RelativePlacement) -> Self {
        Self {
            edge,
            offset: 0,
            secondary_anchor: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RectI32 {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl RectI32 {
    fn axis_overlap(self, other: Self) -> (i64, i64) {
        let overlap = |start: i32, length: i32, other_start: i32, other_length: i32| {
            (i64::from(start) + i64::from(length))
                .min(i64::from(other_start) + i64::from(other_length))
                - i64::from(start.max(other_start))
        };
        (
            overlap(self.left, self.width, other.left, other.width),
            overlap(self.top, self.height, other.top, other.height),
        )
    }

    fn touches(self, other: Self) -> bool {
        let (x, y) = self.axis_overlap(other);
        (x == 0 && y > 0) || (y == 0 && x > 0)
    }

    fn overlaps(self, other: Self) -> bool {
        let (x, y) = self.axis_overlap(other);
        x > 0 && y > 0
    }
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
        DisplayLayout::from(self).bounds(primary, other_displays, width, height)
    }
}

impl DisplayLayout {
    pub fn from_bounds(primary: RectI32, secondary: RectI32) -> Self {
        use RelativePlacement::*;
        if primary == secondary {
            return Mirror.into();
        }
        let (px, py) = (i64::from(primary.left), i64::from(primary.top));
        let (sx, sy) = (i64::from(secondary.left), i64::from(secondary.top));
        let (pr, pb) = (
            px + i64::from(primary.width),
            py + i64::from(primary.height),
        );
        let (sr, sb) = (
            sx + i64::from(secondary.width),
            sy + i64::from(secondary.height),
        );
        let x_overlap = pr.min(sr) - px.max(sx);
        let y_overlap = pb.min(sb) - py.max(sy);
        let (edge, _, _, offset) = [
            (RightOfPrimary, sx - pr, y_overlap, sy - py),
            (LeftOfPrimary, px - sr, y_overlap, sy - py),
            (AbovePrimary, py - sb, x_overlap, sx - px),
            (BelowPrimary, sy - pb, x_overlap, sx - px),
        ]
        .into_iter()
        .min_by_key(|&(_, gap, overlap, _)| {
            // Prefer an actual shared edge, then a facing edge, then the nearest edge.
            (gap != 0 || overlap <= 0, gap < 0, gap.abs(), -overlap)
        })
        .unwrap();
        Self {
            edge,
            offset: offset.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            secondary_anchor: None,
        }
    }

    pub fn from_desktop_bounds(
        primary: RectI32,
        other_displays: &[RectI32],
        secondary: RectI32,
    ) -> Self {
        let mut layout = Self::from_bounds(primary, secondary);
        if !secondary.touches(primary)
            && !secondary.overlaps(primary)
            && other_displays.iter().any(|other| secondary.touches(*other))
            && !other_displays
                .iter()
                .any(|other| secondary.overlaps(*other))
        {
            if let (Some(left), Some(top)) = (
                secondary.left.checked_sub(primary.left),
                secondary.top.checked_sub(primary.top),
            ) {
                layout.secondary_anchor = Some(RectI32 {
                    left,
                    top,
                    ..secondary
                });
            }
        }
        layout
    }

    fn anchored_bounds(
        self,
        primary: RectI32,
        other_displays: &[RectI32],
        width: u32,
        height: u32,
    ) -> Option<RectI32> {
        let saved = self.secondary_anchor?;
        let previous = RectI32 {
            left: primary.left.checked_add(saved.left)?,
            top: primary.top.checked_add(saved.top)?,
            ..saved
        };
        other_displays
            .iter()
            .filter(|neighbor| previous.touches(**neighbor))
            .filter_map(|neighbor| {
                Self::from_bounds(*neighbor, previous)
                    .bounds(*neighbor, &[], width, height)
                    .ok()
            })
            .find(|candidate| {
                !candidate.overlaps(primary)
                    && !other_displays
                        .iter()
                        .any(|other| candidate.overlaps(*other))
            })
    }

    pub fn bounds(
        self,
        primary: RectI32,
        other_displays: &[RectI32],
        width: u32,
        height: u32,
    ) -> Result<RectI32, DisplayError> {
        use RelativePlacement::*;
        if self.edge == Mirror {
            return Ok(primary);
        }
        if width == 0 || height == 0 || primary.width <= 0 || primary.height <= 0 {
            return Err(DisplayError::InvalidBounds);
        }
        if let Some(bounds) = self.anchored_bounds(primary, other_displays, width, height) {
            return Ok(bounds);
        }
        let (width, height) = (i64::from(width), i64::from(height));
        let (primary_left, primary_top) = (i64::from(primary.left), i64::from(primary.top));
        let (primary_width, primary_height) = (i64::from(primary.width), i64::from(primary.height));
        let offset = i64::from(self.offset);
        let aligned_left = primary_left + offset.clamp(1 - width, primary_width - 1);
        let aligned_top = primary_top + offset.clamp(1 - height, primary_height - 1);
        let (mut left, mut top) = match self.edge {
            RightOfPrimary => (primary_left + primary_width, aligned_top),
            LeftOfPrimary => (primary_left - width, aligned_top),
            AbovePrimary => (aligned_left, primary_top - height),
            BelowPrimary => (aligned_left, primary_top + primary_height),
            Mirror => unreachable!(),
        };

        while let Some(other) = other_displays.iter().find(|other| {
            let (x, y) = (i64::from(other.left), i64::from(other.top));
            left < x + i64::from(other.width)
                && x < left + width
                && top < y + i64::from(other.height)
                && y < top + height
        }) {
            // Each step moves outward and leaves the new rectangle touching the obstacle.
            match self.edge {
                RightOfPrimary => left = i64::from(other.left) + i64::from(other.width),
                LeftOfPrimary => left = i64::from(other.left) - width,
                AbovePrimary => top = i64::from(other.top) - height,
                BelowPrimary => top = i64::from(other.top) + i64::from(other.height),
                Mirror => unreachable!(),
            }
        }

        let checked = |value| i32::try_from(value).map_err(|_| DisplayError::InvalidBounds);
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

    fn attach_and_configure_layout(
        &mut self,
        mode: &DisplayModeSpec,
        layout: DisplayLayout,
    ) -> Result<VirtualDisplayHandle, DisplayError> {
        self.attach_and_configure(mode, layout.edge)
    }

    fn reconfigure_layout(
        &mut self,
        handle: &VirtualDisplayHandle,
        mode: &DisplayModeSpec,
        _layout: Option<DisplayLayout>,
    ) -> Result<VirtualDisplayHandle, DisplayError> {
        self.reconfigure(handle, mode)
    }

    fn current_layout(
        &self,
        _handle: &VirtualDisplayHandle,
    ) -> Result<Option<DisplayLayout>, DisplayError> {
        Ok(None)
    }

    fn refresh_handle(
        &self,
        handle: &VirtualDisplayHandle,
    ) -> Result<VirtualDisplayHandle, DisplayError> {
        Ok(handle.clone())
    }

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

    #[test]
    fn infers_edges_with_negative_and_partially_aligned_bounds() {
        let primary = RectI32 {
            left: -700,
            top: -500,
            ..PRIMARY
        };
        for (edge, offset, left, top) in [
            (RelativePlacement::LeftOfPrimary, -360, -2620, -860),
            (RelativePlacement::RightOfPrimary, 1599, 1860, 1099),
            (RelativePlacement::AbovePrimary, -1919, -2619, -1700),
            (RelativePlacement::BelowPrimary, 100, -600, 1100),
        ] {
            let secondary = RectI32 {
                left,
                top,
                width: 1920,
                height: 1200,
            };
            let expected = DisplayLayout {
                edge,
                offset,
                secondary_anchor: None,
            };
            assert_eq!(DisplayLayout::from_bounds(primary, secondary), expected);
            assert_eq!(
                expected.bounds(primary, &[], 1920, 1200).unwrap(),
                secondary
            );
        }
        assert_eq!(
            DisplayLayout::from_bounds(primary, primary),
            RelativePlacement::Mirror.into()
        );
    }

    #[test]
    fn infers_a_deterministic_edge_at_a_corner() {
        let secondary = RectI32 {
            left: -1920,
            top: -1200,
            width: 1920,
            height: 1200,
        };
        let layout = DisplayLayout::from_bounds(PRIMARY, secondary);
        assert_eq!(
            layout,
            DisplayLayout {
                edge: RelativePlacement::LeftOfPrimary,
                offset: -1200,
                secondary_anchor: None,
            }
        );
        assert_eq!(layout.bounds(PRIMARY, &[], 1920, 1200).unwrap().top, -1199);
    }

    #[test]
    fn clamps_alignment_to_leave_one_pixel_of_contact() {
        for (edge, offset, left, top) in [
            (RelativePlacement::LeftOfPrimary, i32::MIN, -1920, -1199),
            (RelativePlacement::RightOfPrimary, i32::MAX, 2560, 1599),
            (RelativePlacement::AbovePrimary, i32::MIN, -1919, -1200),
            (RelativePlacement::BelowPrimary, i32::MAX, 2559, 1600),
        ] {
            let bounds = DisplayLayout {
                edge,
                offset,
                secondary_anchor: None,
            }
            .bounds(PRIMARY, &[], 1920, 1200)
            .unwrap();
            assert_eq!((bounds.left, bounds.top), (left, top));
        }
    }

    #[test]
    fn shifts_past_a_chain_of_displays_without_changing_the_offset() {
        let first = RectI32 {
            left: -800,
            top: -100,
            width: 800,
            height: 600,
        };
        let second = RectI32 {
            left: -2400,
            top: -500,
            width: 1600,
            height: 900,
        };
        let layout = DisplayLayout {
            edge: RelativePlacement::LeftOfPrimary,
            offset: -360,
            secondary_anchor: None,
        };
        let bounds = layout.bounds(PRIMARY, &[second, first], 1200, 650).unwrap();
        assert_eq!(
            bounds,
            RectI32 {
                left: -3600,
                top: -360,
                width: 1200,
                height: 650
            }
        );
        assert_eq!(DisplayLayout::from_bounds(PRIMARY, bounds), layout);
    }

    #[test]
    fn automatic_layout_preserves_non_primary_attachment_until_neighbor_disappears() {
        let neighbor = RectI32 {
            left: -1280,
            top: -400,
            width: 1280,
            height: 1200,
        };
        let secondary = RectI32 {
            left: -1300,
            top: -1200,
            width: 1200,
            height: 800,
        };
        let layout = DisplayLayout::from_desktop_bounds(PRIMARY, &[neighbor], secondary);
        assert_eq!(
            layout.bounds(PRIMARY, &[neighbor], 1200, 800).unwrap(),
            secondary
        );
        let resized = layout.bounds(PRIMARY, &[neighbor], 1200, 600).unwrap();
        assert!(
            resized.touches(neighbor) && !resized.overlaps(neighbor) && !resized.overlaps(PRIMARY)
        );
        assert_eq!(resized.top, -1000);
        let fallback = layout.bounds(PRIMARY, &[], 1200, 800).unwrap();
        assert!(fallback.touches(PRIMARY) && !fallback.overlaps(PRIMARY));
    }
}
