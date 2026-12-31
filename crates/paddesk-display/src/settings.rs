use crate::DisplayError;
use roxmltree::{Document, Node};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct VddMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VddSettings {
    pub monitor_count: Option<u32>,
    pub gpu_name: Option<String>,
    pub modes: Vec<VddMode>,
    pub hardware_cursor: bool,
    pub alpha_cursor_support: bool,
}

fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children().find(|child| child.has_tag_name(name))
}

fn value<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    child(node, name)?.text().map(str::trim)
}

fn number(text: Option<&str>, name: &str) -> Result<u32, DisplayError> {
    text.and_then(|text| text.parse().ok())
        .ok_or_else(|| DisplayError::Settings(format!("missing or invalid <{name}>")))
}

impl VddSettings {
    pub fn read(path: &Path) -> Result<Self, DisplayError> {
        let bytes = std::fs::read(path).map_err(|source| DisplayError::File {
            action: "read VDD settings",
            path: path.to_owned(),
            source,
        })?;
        let xml = if let Some((bytes, little_endian)) = bytes
            .strip_prefix(&[0xff, 0xfe])
            .map(|bytes| (bytes, true))
            .or_else(|| {
                bytes
                    .strip_prefix(&[0xfe, 0xff])
                    .map(|bytes| (bytes, false))
            }) {
            let (words, remainder) = bytes.as_chunks::<2>();
            if !remainder.is_empty() {
                return Err(DisplayError::Settings("truncated UTF-16 XML".into()));
            }
            let units = words
                .iter()
                .copied()
                .map(if little_endian {
                    u16::from_le_bytes
                } else {
                    u16::from_be_bytes
                })
                .collect::<Vec<_>>();
            String::from_utf16(&units).map_err(|error| DisplayError::Settings(error.to_string()))?
        } else {
            String::from_utf8(bytes).map_err(|error| DisplayError::Settings(error.to_string()))?
        };
        Self::parse(&xml)
    }

    pub fn parse(xml: &str) -> Result<Self, DisplayError> {
        let doc =
            Document::parse(xml).map_err(|error| DisplayError::Settings(error.to_string()))?;
        let root = doc.root_element();
        if !root.has_tag_name("vdd_settings") {
            return Err(DisplayError::Settings("expected <vdd_settings>".into()));
        }

        let mut global_rates = Vec::new();
        if let Some(global) = child(root, "global") {
            for rate in global
                .children()
                .filter(|node| node.has_tag_name("g_refresh_rate"))
            {
                global_rates.push(number(rate.text().map(str::trim), "g_refresh_rate")?);
            }
        }

        let mut modes = Vec::new();
        if let Some(resolutions) = child(root, "resolutions") {
            for res in resolutions
                .children()
                .filter(|node| node.has_tag_name("resolution"))
            {
                let width = number(value(res, "width"), "width")?;
                let height = number(value(res, "height"), "height")?;
                let refresh_hz = number(value(res, "refresh_rate"), "refresh_rate")?;
                modes.extend(
                    std::iter::once(refresh_hz)
                        .chain(global_rates.iter().copied())
                        .map(|refresh_hz| VddMode {
                            width,
                            height,
                            refresh_hz,
                        }),
                );
            }
        }
        modes.sort_unstable();
        modes.dedup();

        let monitor_count = child(root, "monitors")
            .and_then(|node| value(node, "count"))
            .map(|count| number(Some(count), "count"))
            .transpose()?;
        let cursor = child(root, "cursor");
        let cursor_flag = |name| {
            cursor
                .and_then(|node| value(node, name))
                .is_some_and(|flag| flag.eq_ignore_ascii_case("true"))
        };
        Ok(Self {
            monitor_count,
            gpu_name: child(root, "gpu")
                .and_then(|node| value(node, "friendlyname"))
                .map(str::to_owned),
            modes,
            hardware_cursor: cursor_flag("HardwareCursor"),
            alpha_cursor_support: cursor_flag("AlphaCursorSupport"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_pad_presets_and_merges_global_rates() {
        let config =
            VddSettings::parse(include_str!("../../../drivers/vdd/vdd_settings.xml")).unwrap();
        assert_eq!(config.monitor_count, Some(1));
        assert!(config.hardware_cursor && config.alpha_cursor_support);
        for (width, height) in [(1920, 1200), (2880, 1800), (2160, 1350)] {
            for refresh_hz in [60, 90, 120, 144] {
                assert!(config.modes.contains(&VddMode {
                    width,
                    height,
                    refresh_hz
                }));
            }
        }
    }

    #[test]
    fn rejects_invalid_mode() {
        assert!(VddSettings::parse(
            "<vdd_settings><resolutions><resolution><width>bad</width></resolution></resolutions></vdd_settings>"
        ).is_err());
    }
}
