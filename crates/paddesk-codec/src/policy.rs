use serde::{Deserialize, Serialize};

use crate::CodecId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodecTier {
    DiscreteGpu,
    IntegratedGpu,
    CpuSoftware,
}

impl CodecTier {
    pub const fn label(self) -> &'static str {
        match self {
            Self::DiscreteGpu => "GPU 独显",
            Self::IntegratedGpu => "CPU 核显",
            Self::CpuSoftware => "CPU 软件",
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccelerationPriority {
    #[default]
    GpuFirst,
    CpuHardwareFirst,
    SoftwareOnly,
}

impl AccelerationPriority {
    pub const fn tiers(self) -> &'static [CodecTier] {
        use CodecTier::*;
        match self {
            Self::GpuFirst => &[DiscreteGpu, IntegratedGpu, CpuSoftware],
            Self::CpuHardwareFirst => &[IntegratedGpu, DiscreteGpu, CpuSoftware],
            Self::SoftwareOnly => &[CpuSoftware],
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodecPreference {
    #[default]
    AutoHevcFirst,
    H264First,
}

impl CodecPreference {
    pub const fn codecs(self) -> [CodecId; 2] {
        match self {
            Self::AutoHevcFirst => [CodecId::Hevc, CodecId::H264],
            Self::H264First => [CodecId::H264, CodecId::Hevc],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CodecPolicy {
    pub acceleration_priority: AccelerationPriority,
    pub codec_preference: CodecPreference,
    pub auto_fallback: bool,
}

impl Default for CodecPolicy {
    fn default() -> Self {
        Self {
            acceleration_priority: AccelerationPriority::default(),
            codec_preference: CodecPreference::default(),
            auto_fallback: true,
        }
    }
}

pub type AdapterLuid = (i32, u32);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterEncoderInfo {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub luid: AdapterLuid,
    pub tier: CodecTier,
    pub codecs: Vec<CodecId>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemCodecCapabilities {
    pub adapters: Vec<AdapterEncoderInfo>,
    pub software_codecs: Vec<CodecId>,
}

impl SystemCodecCapabilities {
    pub fn available_codecs(&self, policy: CodecPolicy) -> Vec<CodecId> {
        // The peer's offer and the capture adapter are unknown here. Each
        // advertised codec must have a legal path for a peer offering only it.
        policy
            .codec_preference
            .codecs()
            .into_iter()
            .filter(|codec| !plan_encoder_candidates(None, self, policy, &[*codec]).is_empty())
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderCandidate {
    pub adapter_luid: Option<AdapterLuid>,
    pub tier: CodecTier,
    pub codec: CodecId,
}

/// Each bucket is tried in order: capture adapter, eligible hardware tiers,
/// then software. Preserve DXGI enumeration order among peers of a tier.
pub fn plan_encoder_candidates(
    capture_luid: Option<AdapterLuid>,
    caps: &SystemCodecCapabilities,
    policy: CodecPolicy,
    client_codecs: &[CodecId],
) -> Vec<EncoderCandidate> {
    let codecs = policy.codec_preference.codecs();
    let codecs = codecs
        .into_iter()
        .filter(|codec| client_codecs.contains(codec));
    let mut candidates = Vec::new();

    let add_hardware = |candidates: &mut Vec<_>, tier: Option<CodecTier>, same_card| {
        for codec in codecs.clone() {
            candidates.extend(
                caps.adapters
                    .iter()
                    .filter(|adapter| {
                        adapter.tier != CodecTier::CpuSoftware
                            && tier.is_none_or(|tier| adapter.tier == tier)
                            && (Some(adapter.luid) == capture_luid) == same_card
                            && adapter.codecs.contains(&codec)
                    })
                    .map(|adapter| EncoderCandidate {
                        adapter_luid: Some(adapter.luid),
                        tier: adapter.tier,
                        codec,
                    }),
            );
        }
    };
    if policy.acceleration_priority != AccelerationPriority::SoftwareOnly {
        add_hardware(&mut candidates, None, true);
        if !policy.auto_fallback && !candidates.is_empty() {
            candidates.truncate(1);
            return candidates;
        }
        for &tier in policy.acceleration_priority.tiers() {
            if tier == CodecTier::CpuSoftware {
                break;
            }
            add_hardware(&mut candidates, Some(tier), false);
            if !policy.auto_fallback && !candidates.is_empty() {
                let preferred = candidates[0].codec;
                candidates.retain(|candidate| candidate.codec == preferred);
                return candidates;
            }
        }
    }
    let software = codecs
        .filter(|codec| caps.software_codecs.contains(codec))
        .map(|codec| EncoderCandidate {
            adapter_luid: None,
            tier: CodecTier::CpuSoftware,
            codec,
        });
    candidates.extend(software.take(if policy.auto_fallback { 2 } else { 1 }));
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;
    use CodecId::{Hevc, H264};
    use CodecTier::*;

    const DGPU: Option<AdapterLuid> = Some((0, 1));
    const IGPU: Option<AdapterLuid> = Some((-1, 2));

    fn adapter(luid: AdapterLuid, tier: CodecTier, codecs: &[CodecId]) -> AdapterEncoderInfo {
        AdapterEncoderInfo {
            name: format!("{tier:?}"),
            vendor_id: 0,
            device_id: luid.1,
            luid,
            tier,
            codecs: codecs.to_vec(),
        }
    }

    fn caps() -> SystemCodecCapabilities {
        SystemCodecCapabilities {
            adapters: vec![
                adapter((-1, 2), IntegratedGpu, &[Hevc, H264]),
                adapter((0, 1), DiscreteGpu, &[H264, Hevc]),
            ],
            software_codecs: vec![H264],
        }
    }

    fn plan(
        capture: Option<AdapterLuid>,
        caps: &SystemCodecCapabilities,
        policy: CodecPolicy,
        client: &[CodecId],
    ) -> Vec<(Option<AdapterLuid>, CodecId)> {
        plan_encoder_candidates(capture, caps, policy, client)
            .into_iter()
            .map(|candidate| (candidate.adapter_luid, candidate.codec))
            .collect()
    }

    #[test]
    fn same_card_precedes_global_priority_and_codec_preference() {
        let caps = caps();
        let mut policy = CodecPolicy::default();
        assert_eq!(
            plan(IGPU, &caps, policy, &[Hevc, H264]),
            [
                (IGPU, Hevc),
                (IGPU, H264),
                (DGPU, Hevc),
                (DGPU, H264),
                (None, H264)
            ]
        );
        policy.acceleration_priority = AccelerationPriority::CpuHardwareFirst;
        policy.codec_preference = CodecPreference::H264First;
        assert_eq!(
            plan(DGPU, &caps, policy, &[Hevc, H264]),
            [
                (DGPU, H264),
                (DGPU, Hevc),
                (IGPU, H264),
                (IGPU, Hevc),
                (None, H264)
            ]
        );
        assert_eq!(
            plan(None, &caps, policy, &[H264]),
            [(IGPU, H264), (DGPU, H264), (None, H264)]
        );
        policy.acceleration_priority = AccelerationPriority::GpuFirst;
        assert_eq!(
            plan(None, &caps, policy, &[H264]),
            [(DGPU, H264), (IGPU, H264), (None, H264)]
        );
    }

    #[test]
    fn absent_or_incompatible_capture_adapter_follows_global_order() {
        let mut caps = caps();
        caps.adapters[0].codecs = vec![Hevc];
        let policy = CodecPolicy::default();
        assert_eq!(
            plan(IGPU, &caps, policy, &[H264]),
            [(DGPU, H264), (None, H264)]
        );
        caps.adapters.pop();
        assert_eq!(plan(DGPU, &caps, policy, &[Hevc]), [(IGPU, Hevc)]);
        caps.adapters.clear();
        assert_eq!(plan(None, &caps, policy, &[Hevc, H264]), [(None, H264)]);
        assert!(plan(None, &caps, policy, &[Hevc]).is_empty());
        assert!(plan(None, &caps, policy, &[]).is_empty());
    }

    #[test]
    fn fallback_disabled_keeps_one_codec_in_the_first_eligible_bucket() {
        let mut caps = caps();
        caps.adapters.push(adapter((0, 3), DiscreteGpu, &[Hevc]));
        caps.adapters.push(adapter((0, 4), DiscreteGpu, &[H264]));
        let mut policy = CodecPolicy {
            auto_fallback: false,
            ..CodecPolicy::default()
        };
        assert_eq!(plan(IGPU, &caps, policy, &[H264, Hevc]), [(IGPU, Hevc)]);
        assert_eq!(plan(DGPU, &caps, policy, &[H264]), [(DGPU, H264)]);
        assert_eq!(
            plan(None, &caps, policy, &[H264, Hevc]),
            [(DGPU, Hevc), (Some((0, 3)), Hevc)]
        );
        assert_eq!(caps.available_codecs(policy), [Hevc, H264]);
        policy.codec_preference = CodecPreference::H264First;
        assert_eq!(
            plan(None, &caps, policy, &[H264, Hevc]),
            [(DGPU, H264), (Some((0, 4)), H264)]
        );
    }

    #[test]
    fn mixed_gpus_advertise_both_formats_without_cross_tier_fallback() {
        let caps = SystemCodecCapabilities {
            adapters: vec![
                adapter(DGPU.unwrap(), DiscreteGpu, &[Hevc]),
                adapter(IGPU.unwrap(), IntegratedGpu, &[H264]),
            ],
            software_codecs: vec![H264],
        };
        let policy = CodecPolicy {
            auto_fallback: false,
            ..CodecPolicy::default()
        };
        assert_eq!(caps.available_codecs(policy), [Hevc, H264]);
        assert_eq!(plan(None, &caps, policy, &[H264]), [(IGPU, H264)]);
        assert_eq!(plan(None, &caps, policy, &[Hevc]), [(DGPU, Hevc)]);
        assert_eq!(plan(None, &caps, policy, &[Hevc, H264]), [(DGPU, Hevc)]);
        assert_eq!(plan(IGPU, &caps, policy, &[Hevc, H264]), [(IGPU, H264)]);
        assert_eq!(plan(DGPU, &caps, policy, &[H264]), [(IGPU, H264)]);
    }

    #[test]
    fn software_only_obeys_preference_and_never_plans_hardware() {
        let mut caps = caps();
        let mut policy = CodecPolicy {
            acceleration_priority: AccelerationPriority::SoftwareOnly,
            ..CodecPolicy::default()
        };
        assert_eq!(plan(DGPU, &caps, policy, &[H264, Hevc]), [(None, H264)]);
        caps.software_codecs.push(Hevc);
        assert_eq!(
            plan(DGPU, &caps, policy, &[H264, Hevc]),
            [(None, Hevc), (None, H264)]
        );
        policy.codec_preference = CodecPreference::H264First;
        assert_eq!(
            plan(DGPU, &caps, policy, &[H264, Hevc]),
            [(None, H264), (None, Hevc)]
        );
        policy.auto_fallback = false;
        assert_eq!(plan(DGPU, &caps, policy, &[H264, Hevc]), [(None, H264)]);
        assert_eq!(plan(DGPU, &caps, policy, &[Hevc]), [(None, Hevc)]);
    }
}
