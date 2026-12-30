//! ICC `'meta'` (`dictType` *HDR Image* registry) metadata parsing.

use crate::hagc::{DEFAULT_HDR_REFERENCE_WHITE_NITS, DEFAULT_MASTERING_DISPLAY_MAX_NITS};
use crate::profile::{self, IccProfile};
use crate::signatures::tag as tags;
use crate::tagtypes::TagObject;

/// HDR image metadata extracted from ICC `'meta'` (`dictType` *HDR Image* registry
/// entries per ICC.1 Clause 8.7.1.5 and the ICC `dictType` Metadata Registry).
///
/// Supports `CRWL`, `MDCV` (`max_nits, min_nits, h273_primaries`), `CLL`
/// (`max_nits, avg_nits, h273_primaries`), and `CCV`
/// (`max_nits, avg_nits, min_nits, h273_primaries`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct HdrImageMetadata {
    /// Content HDR Reference White Luminance (`"CRWL"`) in cd/m².
    /// Defaults to `203.0 cd/m²` when absent (ICC.1 §8.7.1.5 / BT.2408 / ISO 22028-5).
    pub content_reference_white_nits: Option<f32>,
    /// Mastering Display peak luminance (`"MDCV"` field 0) in cd/m².
    /// Defaults to `1000.0 cd/m²` when absent (ICC.1 §8.7.1.5 / BT.2408 / ISO 22028-5).
    pub mastering_display_max_nits: Option<f32>,
    /// Mastering Display minimum luminance (`"MDCV"` field 1) in cd/m² (`0.0` = unknown).
    pub mastering_display_min_nits: Option<f32>,
    /// Mastering Display ITU-T H.273 Table 2 colour primaries code (`"MDCV"` field 2).
    pub mastering_display_primaries: Option<u8>,
    /// Content Light Level maximum luminance (`"CLL"` field 0, MaxCLL) in cd/m².
    pub content_light_level_max_nits: Option<f32>,
    /// Content Light Level frame-average luminance (`"CLL"` field 1, MaxFALL) in cd/m².
    pub content_light_level_avg_nits: Option<f32>,
    /// Content Light Level ITU-T H.273 Table 2 colour primaries code (`"CLL"` field 2).
    pub content_light_level_primaries: Option<u8>,
    /// Content Color Volume maximum luminance (`"CCV"` field 0) in cd/m².
    pub content_color_volume_max_nits: Option<f32>,
    /// Content Color Volume average luminance (`"CCV"` field 1) in cd/m².
    pub content_color_volume_avg_nits: Option<f32>,
    /// Content Color Volume minimum luminance (`"CCV"` field 2) in cd/m².
    pub content_color_volume_min_nits: Option<f32>,
    /// Content Color Volume ITU-T H.273 Table 2 colour primaries code (`"CCV"` field 3).
    pub content_color_volume_primaries: Option<u8>,
}

impl HdrImageMetadata {
    /// Empty HDR metadata (all fields absent → defaults `203` / `1000 cd/m²`).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            content_reference_white_nits: None,
            mastering_display_max_nits: None,
            mastering_display_min_nits: None,
            mastering_display_primaries: None,
            content_light_level_max_nits: None,
            content_light_level_avg_nits: None,
            content_light_level_primaries: None,
            content_color_volume_max_nits: None,
            content_color_volume_avg_nits: None,
            content_color_volume_min_nits: None,
            content_color_volume_primaries: None,
        }
    }

    /// Set Content HDR Reference White Luminance (`"CRWL"`) in cd/m².
    #[must_use]
    pub const fn with_content_reference_white_nits(mut self, nits: f32) -> Self {
        self.content_reference_white_nits = Some(nits);
        self
    }

    /// Set Mastering Display peak luminance (`"MDCV"` field 0) in cd/m².
    #[must_use]
    pub const fn with_mastering_display_max_nits(mut self, nits: f32) -> Self {
        self.mastering_display_max_nits = Some(nits);
        self
    }

    /// Set full Mastering Display Color Volume (`"MDCV"`: max nits, min nits, H.273 primaries).
    #[must_use]
    pub const fn with_mastering_display(
        mut self,
        max_nits: f32,
        min_nits: f32,
        primaries: u8,
    ) -> Self {
        self.mastering_display_max_nits = Some(max_nits);
        self.mastering_display_min_nits = Some(min_nits);
        self.mastering_display_primaries = Some(primaries);
        self
    }

    /// Set Content Light Level (`"CLL"`: max nits, average nits, H.273 primaries).
    #[must_use]
    pub const fn with_content_light_level(
        mut self,
        max_nits: f32,
        avg_nits: f32,
        primaries: u8,
    ) -> Self {
        self.content_light_level_max_nits = Some(max_nits);
        self.content_light_level_avg_nits = Some(avg_nits);
        self.content_light_level_primaries = Some(primaries);
        self
    }

    /// Set Content Color Volume (`"CCV"`: max, average, min nits, H.273 primaries).
    #[must_use]
    pub const fn with_content_color_volume(
        mut self,
        max_nits: f32,
        avg_nits: f32,
        min_nits: f32,
        primaries: u8,
    ) -> Self {
        self.content_color_volume_max_nits = Some(max_nits);
        self.content_color_volume_avg_nits = Some(avg_nits);
        self.content_color_volume_min_nits = Some(min_nits);
        self.content_color_volume_primaries = Some(primaries);
        self
    }

    /// Effective HDR Reference White luminance (`CRWL` or `203.0 cd/m²`),
    /// clamped to `[1.0, 10_000.0] cd/m²` to guard against extreme untrusted metadata.
    #[must_use]
    pub fn effective_reference_white_nits(&self) -> f32 {
        self.content_reference_white_nits
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(DEFAULT_HDR_REFERENCE_WHITE_NITS)
            .clamp(1.0, 10_000.0)
    }

    /// Effective mastering display peak luminance (`MDCV` or `1000.0 cd/m²`),
    /// clamped to `[10.0, 100_000.0] cd/m²` to guard against extreme untrusted metadata.
    #[must_use]
    pub fn effective_mastering_max_nits(&self) -> f32 {
        self.mastering_display_max_nits
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(DEFAULT_MASTERING_DISPLAY_MAX_NITS)
            .clamp(10.0, 100_000.0)
    }

    /// Read `CRWL`, `MDCV`, `CLL`, and `CCV` entries from a frozen profile's
    /// `'meta'` (`dictType`) tag per the ICC `dictType` Metadata Registry.
    #[cfg_attr(has_optimize_attr, optimize(size))]
    pub(crate) fn from_profile(icc: &IccProfile) -> Self {
        let mut out = Self::default();
        let Some(TagObject::Dictionary(dict)) = profile::read_tag_frozen(icc, tags::SigMetaTag)
        else {
            return out;
        };
        fn split_tokens(val: &str) -> Vec<&str> {
            val.split(|c: char| c.is_ascii_whitespace() || c == ',' || c == ';')
                .filter(|s| !s.is_empty())
                .collect()
        }
        fn parse_pos_f32(s: &str) -> Option<f32> {
            s.parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0)
        }
        fn parse_u8(s: &str) -> Option<u8> {
            s.parse::<u8>().ok()
        }

        for entry in &dict.entries {
            let name: String = entry
                .name
                .iter()
                .filter_map(|&c| u32::try_from(c).ok().and_then(char::from_u32))
                .collect();
            let Some(raw_val) = entry.value.as_deref() else {
                continue;
            };
            let val: String = raw_val
                .iter()
                .filter_map(|&c| u32::try_from(c).ok().and_then(char::from_u32))
                .collect();
            if name.eq_ignore_ascii_case("CRWL") {
                if let Some(v) = parse_pos_f32(val.trim()) {
                    out.content_reference_white_nits = Some(v);
                }
            } else if name.eq_ignore_ascii_case("MDCV") {
                let toks = split_tokens(&val);
                if toks.len() == 3 {
                    out.mastering_display_max_nits = parse_pos_f32(toks[0]);
                    out.mastering_display_min_nits = parse_pos_f32(toks[1]);
                    out.mastering_display_primaries = parse_u8(toks[2]);
                } else if toks.len() == 1 {
                    out.mastering_display_max_nits = parse_pos_f32(toks[0]);
                } else if toks.len() >= 10 {
                    out.mastering_display_max_nits = parse_pos_f32(toks[8]);
                    out.mastering_display_min_nits = parse_pos_f32(toks[9]);
                }
            } else if name.eq_ignore_ascii_case("CLL") {
                let toks = split_tokens(&val);
                if toks.len() == 3 {
                    out.content_light_level_max_nits = parse_pos_f32(toks[0]);
                    out.content_light_level_avg_nits = parse_pos_f32(toks[1]);
                    out.content_light_level_primaries = parse_u8(toks[2]);
                }
            } else if name.eq_ignore_ascii_case("CCV") {
                let toks = split_tokens(&val);
                if toks.len() == 4 {
                    out.content_color_volume_max_nits = parse_pos_f32(toks[0]);
                    out.content_color_volume_avg_nits = parse_pos_f32(toks[1]);
                    out.content_color_volume_min_nits = parse_pos_f32(toks[2]);
                    out.content_color_volume_primaries = parse_u8(toks[3]);
                }
            }
        }
        out
    }
}
