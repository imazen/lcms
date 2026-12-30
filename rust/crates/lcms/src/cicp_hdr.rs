//! ICC.1 CICP-in-ICC, 44-byte custom primaries (`2026-10-19`), and Clause 8.7.1
//! High Dynamic Range (HDR) ColorSpace Profile (`2026-12-03`) pipeline support.
//!
//! Licensed under MIT OR Apache-2.0 (H.273 primary/transfer tables derived from
//! `imazen/zenpixels` and HLG OOTF / HAGC relicensed from `imazen/zentone` by
//! the copyright holder).

#![forbid(unsafe_code)]

use crate::fixed::s15_fixed16_to_double;
use crate::hagc::{
    DEFAULT_HDR_REFERENCE_WHITE_NITS, DEFAULT_MASTERING_DISPLAY_MAX_NITS, HagcMetadata,
    HagcTonemapper, MAX_HDR_HEADROOM_STOPS, SIG_HAGC_TAG,
};
use crate::lut::{MAX_ENCODEABLE_XYZ, Pipeline, Stage, StageData, StageLoc, pipeline_alloc};
use crate::math::{exp, ln, log2, log10, pow};
use crate::profile::{self, IccProfile};
use crate::signatures::colorspace as cs;
use crate::signatures::profileclass as pc;
use crate::signatures::tag as tags;
use crate::tagtypes::{TagObject, VideoSignal};

const INP_ADJ: f64 = 1.0 / MAX_ENCODEABLE_XYZ;
const OUTP_ADJ: f64 = MAX_ENCODEABLE_XYZ;

/// ICC.1:2022 Annex E.3 linear Bradford cone-response matrix.
const M_BFD: [[f64; 3]; 3] = [
    [0.8951000, 0.2664000, -0.1614000],
    [-0.7502000, 1.7135000, 0.0367000],
    [0.0389000, -0.0685000, 1.0296000],
];

/// ICC.1:2022 §7.2.16 D50 PCS adopted white.
const D50_XYZ: [f64; 3] = [0.9642, 1.0000, 0.8249];

/// How [`PlanOptions`](crate::api::PlanOptions) handles an embedded ICC `'cicp'` tag
/// during pixel transforms.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum CicpPolicy {
    /// Ignore `'cicp'` during transforms and follow classic Clause 8.10.2 tag
    /// precedence (100% Little CMS 2.20 parity; HDR-unaware fallback).
    #[default]
    Ignore,
    /// Strict ICC.1 + Dec 2026 HDR ColorSpace Profiles amendment (Clause 8.7.1):
    /// execute the normative `'cicp'` (+ tone-mapping) chain only on conforming
    /// HDR ColorSpace Profiles (`'spac'`, RGB, XYZ PCS, valid HDR `'cicp'` or `'HAGC'`).
    /// Input and Display profiles stay on Clause 8.10.2.
    HdrColorSpaceOnly,
    /// Prefer `'cicp'` on both HDR ColorSpace Profiles and RGB Input/Display profiles
    /// whenever `'cicp'` is valid and carries recognized primaries (including the
    /// 44-byte `ColourPrimaries == 2` custom chromaticities) and transfer function.
    /// Falls back to Clause 8.10.2 when `'cicp'` is absent or unsupported.
    PreferCicp,
}

/// Tone-mapping policy applied in step `b` of ICC.1 Clause 8.7.1.3 when a CICP
/// HDR pipeline is active.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub enum HdrToneMap {
    /// Identity pass-through (ICC.1 §8.7.1.3 NOTE 5): emit unbounded display-linear
    /// `PCSXYZ` where `Y = 1.0` represents HDR Reference White (`CRWL`, default
    /// `203 cd/m²`). Automatically tone-maps to `0.0` stops (SDR) when linking
    /// into a `PCSLab`-connected destination profile.
    #[default]
    None,
    /// Adapt display-linear HDR RGB to a target display headroom in log2 stops
    /// (`0.0` = SDR, `1.0` = 2× diffuse white, `2.3004` ≈ 1000 nits at 203-nit white).
    ///
    /// Uses the profile's `'HAGC'` tag (SMPTE ST 2094-50:2026) when present
    /// (§8.7.1.4(a)), otherwise applies the ISO 22028-5 / ST 2094-50 Clause C.3.8
    /// Reference White Tone Mapping Operator parameterized by `CRWL` / `MDCV`
    /// metadata (defaults `203` / `1000 cd/m²`, §8.7.1.4(b)).
    TargetHeadroom {
        /// Target headroom above HDR Reference White, in log2 stops (`0.0..=6.0`).
        stops: f32,
    },
    /// Force the backward-compatible `AToB0Tag` / `BToA0Tag` SDR fallback even
    /// when `CicpPolicy` would otherwise execute `'cicp'`.
    FallbackTags,
}

/// Parsed ICC `'cicp'` tag data including optional 44-byte custom chromaticities
/// (ICC.1 Amendment `2026-10-19`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CicpInfo {
    /// The four ITU-T H.273 code point bytes.
    pub signal: VideoSignal,
    /// Optional eight CIE 1931 `(x, y)` coordinates `[xR, yR, xG, yG, xB, yB, xw, yw]`
    /// from the 44-byte extended `cicpType` (`ColourPrimaries == 2`).
    pub chromaticities: Option<[f64; 8]>,
}

impl CicpInfo {
    /// Construct a standard 12-byte CICP descriptor.
    #[must_use]
    pub const fn new(signal: VideoSignal) -> Self {
        Self {
            signal,
            chromaticities: None,
        }
    }

    /// Construct a 44-byte extended CICP descriptor (`ColourPrimaries == 2`) with
    /// custom CIE 1931 `(x, y)` coordinates `[xR, yR, xG, yG, xB, yB, xw, yw]`.
    #[must_use]
    pub const fn with_chromaticities(mut signal: VideoSignal, chromaticities: [f64; 8]) -> Self {
        signal.colour_primaries = 2;
        Self {
            signal,
            chromaticities: Some(chromaticities),
        }
    }

    /// Whether `transfer_characteristics` is one of the HDR/linear values
    /// admitted by ICC.1 §8.7.1.2 without `'HAGC'` (`8` Linear, `16` PQ, `18` HLG).
    #[must_use]
    pub const fn is_hdr_transfer(&self) -> bool {
        matches!(self.signal.transfer_characteristics, 8 | 16 | 18)
    }

    /// Resolve CIE 1931 `(x, y)` coordinates `[xR, yR, xG, yG, xB, yB, xw, yw]`
    /// from either ITU-T H.273 Table 2 or the 44-byte custom chromaticity extension.
    ///
    /// Returns `None` for `ColourPrimaries == 10` (CIE XYZ, which has no RGB
    /// primary triangle — use [`Self::to_xyz_d50_matrix`]) or unrecognized codes.
    #[must_use]
    pub const fn primaries_xy(&self) -> Option<[f64; 8]> {
        if self.signal.colour_primaries == 2 {
            return self.chromaticities;
        }
        primaries_xy_from_h273(self.signal.colour_primaries)
    }

    /// Compute the 3×3 D50-adapted `RGB → PCSXYZ` matrix per Annex 1 of the
    /// ICC.1 `cicpType` amendment (`2026-10-19`).
    #[must_use]
    pub fn to_xyz_d50_matrix(&self) -> Option<[[f64; 3]; 3]> {
        if self.signal.colour_primaries == 10 {
            // H.273 code 10: CIE 1931 XYZ with Illuminant E (1/3, 1/3).
            return bradford_adapt_to_d50(1.0 / 3.0, 1.0 / 3.0);
        }
        let xy = self.primaries_xy()?;
        primaries_to_xyz_d50_matrix(xy)
    }

    /// Compute the native-white RGB→Y luminance weights (row 1 of `M_native`).
    #[must_use]
    pub fn native_luma_weights(&self) -> Option<[f64; 3]> {
        if self.signal.colour_primaries == 10 {
            return Some([0.0, 1.0, 0.0]);
        }
        let xy = self.primaries_xy()?;
        let m = primaries_to_native_matrix(xy)?;
        Some(m[1])
    }

    /// Compute the Bradford chromatic adaptation matrix from the CICP white point
    /// to D50 (used for `'chad'` when authoring ICC profiles).
    #[must_use]
    pub fn bradford_to_d50(&self) -> Option<[[f64; 3]; 3]> {
        if self.signal.colour_primaries == 10 {
            return bradford_adapt_to_d50(1.0 / 3.0, 1.0 / 3.0);
        }
        let xy = self.primaries_xy()?;
        bradford_adapt_to_d50(xy[6], xy[7])
    }
}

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

    /// Effective HDR Reference White luminance (`CRWL` or `203.0 cd/m²`).
    #[must_use]
    pub fn effective_reference_white_nits(&self) -> f32 {
        self.content_reference_white_nits
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(DEFAULT_HDR_REFERENCE_WHITE_NITS)
    }

    /// Effective mastering display peak luminance (`MDCV` or `1000.0 cd/m²`).
    #[must_use]
    pub fn effective_mastering_max_nits(&self) -> f32 {
        self.mastering_display_max_nits
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(DEFAULT_MASTERING_DISPLAY_MAX_NITS)
    }

    /// Read `CRWL`, `MDCV`, `CLL`, and `CCV` entries from a frozen profile's
    /// `'meta'` (`dictType`) tag per the ICC `dictType` Metadata Registry.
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
                // ICC Registry: "Floating point number, floating point number, 8-bit number"
                // = (max_nits, min_nits, h273_primaries); 0.0 means unknown.
                let toks = split_tokens(&val);
                if toks.len() == 3 {
                    out.mastering_display_max_nits = parse_pos_f32(toks[0]);
                    out.mastering_display_min_nits = parse_pos_f32(toks[1]);
                    out.mastering_display_primaries = parse_u8(toks[2]);
                } else if toks.len() == 1 {
                    // Lenient fallback for single-number max luminance.
                    out.mastering_display_max_nits = parse_pos_f32(toks[0]);
                } else if toks.len() >= 10 {
                    // Lenient fallback for 10-field SMPTE ST 2086 tuple.
                    out.mastering_display_max_nits = parse_pos_f32(toks[8]);
                    out.mastering_display_min_nits = parse_pos_f32(toks[9]);
                }
            } else if name.eq_ignore_ascii_case("CLL") {
                // ICC Registry: (max_nits, avg_nits, h273_primaries); 0.0 means unknown.
                let toks = split_tokens(&val);
                if toks.len() == 3 {
                    out.content_light_level_max_nits = parse_pos_f32(toks[0]);
                    out.content_light_level_avg_nits = parse_pos_f32(toks[1]);
                    out.content_light_level_primaries = parse_u8(toks[2]);
                }
            } else if name.eq_ignore_ascii_case("CCV") {
                // ICC Registry: (max_nits, avg_nits, min_nits, h273_primaries); 0.0 means unknown.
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

/// ITU-T H.273 Table 2 colour primary chromaticity coordinates `[xR, yR, xG, yG, xB, yB, xw, yw]`.
#[must_use]
pub const fn primaries_xy_from_h273(code: u8) -> Option<[f64; 8]> {
    match code {
        1 => Some([0.640, 0.330, 0.300, 0.600, 0.150, 0.060, 0.3127, 0.3290]), // BT.709 / sRGB
        4 => Some([0.670, 0.330, 0.210, 0.710, 0.140, 0.080, 0.3100, 0.3160]), // BT.470M
        5 => Some([0.640, 0.330, 0.290, 0.600, 0.150, 0.060, 0.3127, 0.3290]), // BT.470BG / 601-625
        6 | 7 => Some([0.630, 0.340, 0.310, 0.595, 0.155, 0.070, 0.3127, 0.3290]), // BT.601-525 / SMPTE 240
        8 => Some([0.681, 0.319, 0.243, 0.692, 0.145, 0.049, 0.3100, 0.3160]),     // Generic film
        9 => Some([0.708, 0.292, 0.170, 0.797, 0.131, 0.046, 0.3127, 0.3290]), // BT.2020 / BT.2100
        11 => Some([0.680, 0.320, 0.265, 0.690, 0.150, 0.060, 0.3140, 0.3510]), // DCI-P3 (SMPTE RP 431-2)
        12 => Some([0.680, 0.320, 0.265, 0.690, 0.150, 0.060, 0.3127, 0.3290]), // Display P3 (EG 432-1)
        22 => Some([0.630, 0.340, 0.295, 0.605, 0.155, 0.077, 0.3127, 0.3290]), // EBU Tech 3213
        _ => None,
    }
}

/// Whether `code` is a supported ITU-T H.273 Table 3 transfer characteristic.
#[must_use]
pub const fn is_supported_transfer(code: u8) -> bool {
    matches!(
        code,
        1 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15 | 16 | 17 | 18
    )
}

// ---------------------------------------------------------------------------
// Annex 1 (2026-10-19 cicpType amendment) 3×3 matrix derivation
// ---------------------------------------------------------------------------

#[inline]
fn xy_to_xyz(x: f64, y: f64) -> Option<[f64; 3]> {
    if !x.is_finite() || !y.is_finite() || y == 0.0 {
        return None;
    }
    Some([x / y, 1.0, (1.0 - x - y) / y])
}

pub(crate) fn mat3_mul(a: [[f64; 3]; 3], b: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut out = [[0.0f64; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            out[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
        }
    }
    out
}

#[inline]
fn mat3_vec(a: [[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        a[0][0] * v[0] + a[0][1] * v[1] + a[0][2] * v[2],
        a[1][0] * v[0] + a[1][1] * v[1] + a[1][2] * v[2],
        a[2][0] * v[0] + a[2][1] * v[1] + a[2][2] * v[2],
    ]
}

pub(crate) fn mat3_inv(m: [[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
    let [a, b, c] = m[0];
    let [d, e, f] = m[1];
    let [g, h, i] = m[2];
    let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
    if !det.is_finite() || det.abs() < 1e-18 {
        return None;
    }
    let inv = 1.0 / det;
    Some([
        [
            (e * i - f * h) * inv,
            (c * h - b * i) * inv,
            (b * f - c * e) * inv,
        ],
        [
            (f * g - d * i) * inv,
            (a * i - c * g) * inv,
            (c * d - a * f) * inv,
        ],
        [
            (d * h - e * g) * inv,
            (b * g - a * h) * inv,
            (a * e - b * d) * inv,
        ],
    ])
}

/// Step 1 of Annex 1: CIE 1931 `(x, y)` coordinates → native-white `RGB → XYZ` matrix.
pub(crate) fn primaries_to_native_matrix(xy: [f64; 8]) -> Option<[[f64; 3]; 3]> {
    let r = xy_to_xyz(xy[0], xy[1])?;
    let g = xy_to_xyz(xy[2], xy[3])?;
    let b = xy_to_xyz(xy[4], xy[5])?;
    let w = xy_to_xyz(xy[6], xy[7])?;
    let p = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
    let p_inv = mat3_inv(p)?;
    let s = mat3_vec(p_inv, w);
    Some([
        [p[0][0] * s[0], p[0][1] * s[1], p[0][2] * s[2]],
        [p[1][0] * s[0], p[1][1] * s[1], p[1][2] * s[2]],
        [p[2][0] * s[0], p[2][1] * s[1], p[2][2] * s[2]],
    ])
}

/// Step 2 of Annex 1: linear Bradford adaptation matrix from `(xw, yw)` to D50.
pub(crate) fn bradford_adapt_to_d50(xw: f64, yw: f64) -> Option<[[f64; 3]; 3]> {
    let ws = xy_to_xyz(xw, yw)?;
    let rho_src = mat3_vec(M_BFD, ws);
    if rho_src.iter().any(|&v| !v.is_finite() || v.abs() < 1e-18) {
        return None;
    }
    let rho_dst = mat3_vec(M_BFD, D50_XYZ);
    let diag = [
        [rho_dst[0] / rho_src[0], 0.0, 0.0],
        [0.0, rho_dst[1] / rho_src[1], 0.0],
        [0.0, 0.0, rho_dst[2] / rho_src[2]],
    ];
    let bfd_inv = mat3_inv(M_BFD)?;
    Some(mat3_mul(bfd_inv, mat3_mul(diag, M_BFD)))
}

/// Steps 1–3 of Annex 1: CIE 1931 `(x, y)` coordinates → D50-adapted `RGB → PCSXYZ` matrix.
pub(crate) fn primaries_to_xyz_d50_matrix(xy: [f64; 8]) -> Option<[[f64; 3]; 3]> {
    let m_native = primaries_to_native_matrix(xy)?;
    let m_adapt = bradford_adapt_to_d50(xy[6], xy[7])?;
    Some(mat3_mul(m_adapt, m_native))
}

// ---------------------------------------------------------------------------
// ITU-T H.273 Table 3 Transfer Functions + BT.2100 HLG OOTF
// ---------------------------------------------------------------------------

// SMPTE ST 2084 PQ constants.
const PQ_M1: f64 = 2610.0 / 16384.0;
const PQ_M2: f64 = 2523.0 / 4096.0 * 128.0;
const PQ_C1: f64 = 3424.0 / 4096.0;
const PQ_C2: f64 = 2413.0 / 4096.0 * 32.0;
const PQ_C3: f64 = 2392.0 / 4096.0 * 32.0;

// ARIB STD-B67 / BT.2100 HLG OETF constants.
const HLG_A: f64 = 0.178_832_77;
const HLG_B: f64 = 1.0 - 4.0 * HLG_A;
const HLG_C: f64 = 0.559_910_73;

// ITU-R BT.2020 / BT.709 12-bit exact constants (H.273 Table 3).
const BT_ALPHA: f64 = 1.099_296_826_809_44;
const BT_BETA: f64 = 0.018_053_968_510_807;

#[inline]
pub(crate) fn pq_eotf(v: f64) -> f64 {
    if v <= 0.0 {
        return 0.0;
    }
    let vp = pow(v, 1.0 / PQ_M2);
    let num = (vp - PQ_C1).max(0.0);
    let den = (PQ_C2 - PQ_C3 * vp).max(1e-12);
    pow(num / den, 1.0 / PQ_M1)
}

#[inline]
pub(crate) fn pq_oetf(y: f64) -> f64 {
    if y <= 0.0 {
        return 0.0;
    }
    let ym = pow(y, PQ_M1);
    pow((PQ_C1 + PQ_C2 * ym) / (1.0 + PQ_C3 * ym), PQ_M2)
}

#[inline]
fn hlg_inv_oetf(v: f64) -> f64 {
    if v <= 0.0 {
        0.0
    } else if v <= 0.5 {
        (v * v) / 3.0
    } else {
        (exp((v - HLG_C) / HLG_A) + HLG_B) / 12.0
    }
}

#[inline]
fn hlg_oetf(e: f64) -> f64 {
    if e <= 0.0 {
        0.0
    } else if e <= 1.0 / 12.0 {
        (3.0 * e).sqrt()
    } else {
        HLG_A * ln(12.0 * e - HLG_B) + HLG_C
    }
}

#[inline]
fn hlg_system_gamma(lw_nits: f64) -> f64 {
    1.2 + 0.42 * log10((lw_nits / 1000.0).max(1e-6))
}

#[inline]
fn srgb_eotf(v: f64) -> f64 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        pow((v + 0.055) / 1.055, 2.4)
    }
}

#[inline]
fn srgb_oetf(l: f64) -> f64 {
    if l <= 0.003_130_8 {
        12.92 * l
    } else {
        1.055 * pow(l, 1.0 / 2.4) - 0.055
    }
}

#[inline]
fn bt709_eotf(v: f64) -> f64 {
    let knee = 4.5 * BT_BETA;
    if v < knee {
        v / 4.5
    } else {
        pow((v + (BT_ALPHA - 1.0)) / BT_ALPHA, 1.0 / 0.45)
    }
}

#[inline]
fn bt709_oetf(l: f64) -> f64 {
    if l < BT_BETA {
        4.5 * l
    } else {
        BT_ALPHA * pow(l, 0.45) - (BT_ALPHA - 1.0)
    }
}

/// Decode one scalar sample from H.273 transfer code `tc` (non-HLG).
#[inline]
pub(crate) fn transfer_decode_scalar(tc: u8, v: f64, crwl_nits: f64) -> f64 {
    match tc {
        8 => v, // Linear
        13 => {
            if v < 0.0 {
                -srgb_eotf(-v)
            } else {
                srgb_eotf(v)
            }
        }
        1 | 6 | 14 | 15 => {
            if v < 0.0 {
                0.0
            } else {
                bt709_eotf(v)
            }
        }
        11 => {
            // IEC 61966-2-4 (extended-gamut signed BT.709)
            if v < 0.0 {
                -bt709_eotf(-v)
            } else {
                bt709_eotf(v)
            }
        }
        4 => {
            if v <= 0.0 {
                0.0
            } else {
                pow(v, 2.2)
            }
        }
        5 => {
            if v <= 0.0 {
                0.0
            } else {
                pow(v, 2.8)
            }
        }
        7 => {
            // SMPTE 240M
            if v <= 0.0 {
                0.0
            } else if v < 0.0913 {
                v / 4.0
            } else {
                pow((v + 0.1115) / 1.1115, 1.0 / 0.45)
            }
        }
        9 => {
            // Log 100:1
            if v <= 0.0 {
                0.0
            } else {
                pow(10.0, 2.0 * (v - 1.0))
            }
        }
        10 => {
            // Log 100*sqrt(10):1
            if v <= 0.0 {
                0.0
            } else {
                pow(10.0, 2.5 * (v - 1.0))
            }
        }
        12 => {
            // BT.1361
            if v < -0.25 {
                0.0
            } else if v < 0.0 {
                -pow((-4.0 * v + 0.099) / 1.099, 1.0 / 0.45) / 4.0
            } else {
                bt709_eotf(v)
            }
        }
        16 => pq_eotf(v) * (10_000.0 / crwl_nits), // SMPTE ST 2084 PQ → CRWL-normalized linear
        17 => {
            // SMPTE ST 428-1
            if v <= 0.0 {
                0.0
            } else {
                (52.37 / 48.0) * pow(v, 2.6)
            }
        }
        _ => v,
    }
}

/// Encode one scalar linear sample to H.273 transfer code `tc` (non-HLG).
#[inline]
pub(crate) fn transfer_encode_scalar(tc: u8, l: f64, crwl_nits: f64) -> f64 {
    match tc {
        8 => l,
        13 => {
            if l < 0.0 {
                -srgb_oetf(-l)
            } else {
                srgb_oetf(l)
            }
        }
        1 | 6 | 14 | 15 => {
            if l <= 0.0 {
                0.0
            } else {
                bt709_oetf(l)
            }
        }
        11 => {
            if l < 0.0 {
                -bt709_oetf(-l)
            } else {
                bt709_oetf(l)
            }
        }
        4 => {
            if l <= 0.0 {
                0.0
            } else {
                pow(l, 1.0 / 2.2)
            }
        }
        5 => {
            if l <= 0.0 {
                0.0
            } else {
                pow(l, 1.0 / 2.8)
            }
        }
        7 => {
            if l <= 0.0 {
                0.0
            } else if l < 0.0228 {
                4.0 * l
            } else {
                1.1115 * pow(l, 0.45) - 0.1115
            }
        }
        9 => {
            if l < 0.01 {
                0.0
            } else {
                1.0 + log10(l) / 2.0
            }
        }
        10 => {
            if l < 0.003_162_277_660_168_379_5 {
                0.0
            } else {
                1.0 + log10(l) / 2.5
            }
        }
        12 => {
            if l < 0.0 {
                -(1.099 * pow(-4.0 * l, 0.45) - 0.099) / 4.0
            } else {
                bt709_oetf(l)
            }
        }
        16 => pq_oetf(l * (crwl_nits / 10_000.0)),
        17 => {
            if l <= 0.0 {
                0.0
            } else {
                pow(l * (48.0 / 52.37), 1.0 / 2.6)
            }
        }
        _ => l,
    }
}

/// Decode an RGB triple via H.273 transfer `tc` (including cross-channel HLG OOTF).
#[inline]
pub(crate) fn transfer_decode_rgb(
    tc: u8,
    rgb: [f64; 3],
    crwl_nits: f64,
    lw_nits: f64,
    luma: [f64; 3],
) -> [f64; 3] {
    if tc == 18 {
        // ICC.1 §8.7.1.3 Figure HDR.2: Inverse OETF → 3-channel BT.2100 OOTF → scale to CRWL.
        let s = [
            hlg_inv_oetf(rgb[0]),
            hlg_inv_oetf(rgb[1]),
            hlg_inv_oetf(rgb[2]),
        ];
        let ys = luma[0] * s[0] + luma[1] * s[1] + luma[2] * s[2];
        if ys <= 0.0 {
            return [0.0, 0.0, 0.0];
        }
        let gamma = hlg_system_gamma(lw_nits);
        let scale = pow(ys, gamma - 1.0) * (lw_nits / crwl_nits);
        [s[0] * scale, s[1] * scale, s[2] * scale]
    } else {
        [
            transfer_decode_scalar(tc, rgb[0], crwl_nits),
            transfer_decode_scalar(tc, rgb[1], crwl_nits),
            transfer_decode_scalar(tc, rgb[2], crwl_nits),
        ]
    }
}

/// Encode an RGB triple via H.273 transfer `tc` (including cross-channel inverse HLG OOTF).
#[inline]
pub(crate) fn transfer_encode_rgb(
    tc: u8,
    rgb: [f64; 3],
    crwl_nits: f64,
    lw_nits: f64,
    luma: [f64; 3],
) -> [f64; 3] {
    if tc == 18 {
        let inv_peak = crwl_nits / lw_nits;
        let d = [
            (rgb[0] * inv_peak).max(0.0),
            (rgb[1] * inv_peak).max(0.0),
            (rgb[2] * inv_peak).max(0.0),
        ];
        let yd = luma[0] * d[0] + luma[1] * d[1] + luma[2] * d[2];
        if yd <= 0.0 {
            return [0.0, 0.0, 0.0];
        }
        let gamma = hlg_system_gamma(lw_nits);
        let scale = pow(yd, (1.0 - gamma) / gamma);
        [
            hlg_oetf(d[0] * scale),
            hlg_oetf(d[1] * scale),
            hlg_oetf(d[2] * scale),
        ]
    } else {
        [
            transfer_encode_scalar(tc, rgb[0], crwl_nits),
            transfer_encode_scalar(tc, rgb[1], crwl_nits),
            transfer_encode_scalar(tc, rgb[2], crwl_nits),
        ]
    }
}

// ---------------------------------------------------------------------------
// Profile inspection helpers
// ---------------------------------------------------------------------------

fn raw_tag_slice(icc: &IccProfile, idx: usize) -> Option<&[u8]> {
    if let Some(ref b) = icc.tag_raw[idx] {
        return Some(b.as_slice());
    }
    if let Some(io) = icc.io.as_ref()
        && let crate::io::IoStream::Mem(mem) = &io.stream
    {
        let off = icc.tag_offsets[idx] as usize;
        let size = icc.tag_sizes[idx] as usize;
        return mem.block.get(off..off.checked_add(size)?);
    }
    None
}

/// Read `CicpInfo` from an `IccProfile`, preserving 44-byte custom chromaticities
/// when present regardless of whether the profile was opened in `SpecExact` or
/// `Lcms2Exact`.
pub(crate) fn read_profile_cicp_info(icc: &IccProfile) -> Option<CicpInfo> {
    let idx = profile::search_tag(icc, tags::SigcicpTag, true);
    if idx < 0 {
        return None;
    }
    let i = idx as usize;
    if let Some(bytes) = raw_tag_slice(icc, i)
        && bytes.get(..8) == Some(b"cicp\0\0\0\0")
        && matches!(bytes.len(), 12 | 44)
    {
        let signal = VideoSignal {
            colour_primaries: bytes[8],
            transfer_characteristics: bytes[9],
            matrix_coefficients: bytes[10],
            video_full_range_flag: bytes[11],
        };
        if signal.video_full_range_flag > 1 {
            return None;
        }
        let chromaticities = if bytes.len() == 44 {
            if signal.colour_primaries != 2 {
                return None;
            }
            let mut coords = [0.0f64; 8];
            for k in 0..8 {
                let raw = i32::from_be_bytes([
                    bytes[12 + 4 * k],
                    bytes[13 + 4 * k],
                    bytes[14 + 4 * k],
                    bytes[15 + 4 * k],
                ]);
                coords[k] = s15_fixed16_to_double(raw);
            }
            Some(coords)
        } else {
            None
        };
        return Some(CicpInfo {
            signal,
            chromaticities,
        });
    }

    let TagObject::VideoSignal(signal) = profile::read_tag_frozen(icc, tags::SigcicpTag)? else {
        return None;
    };
    if signal.video_full_range_flag > 1 {
        return None;
    }
    let chromaticities = crate::spec::cicp_chromaticities(icc)
        .map(|arr| std::array::from_fn(|k| s15_fixed16_to_double(arr[k])));
    Some(CicpInfo {
        signal: *signal,
        chromaticities,
    })
}

/// Read `'HAGC'` (`headroomAdaptiveGainCurveTag`) from an `IccProfile`.
pub(crate) fn read_profile_hagc(icc: &IccProfile) -> Option<HagcMetadata> {
    let idx = profile::search_tag(icc, SIG_HAGC_TAG, true);
    if idx < 0 {
        return None;
    }
    let bytes = raw_tag_slice(icc, idx as usize)?;
    HagcMetadata::from_icc_tag_bytes(bytes).ok()
}

/// Check ICC.1 Clause 8.7.1.2 criteria for an HDR ColorSpace Profile:
/// - Profile class = `ColorSpace` (`'spac'`)
/// - Data color space = `RGB` (`'RGB '`)
/// - PCS = `XYZ` (`'XYZ '`)
/// - Valid `'cicp'` tag (`MatrixCoefficients == 0`) with `TransferCharacteristics ∈ {8, 16, 18}`
///   OR `'HAGC'` tag present with any supported H.273 RGB transfer.
pub(crate) fn is_hdr_colorspace_profile(icc: &IccProfile) -> bool {
    if icc.device_class != pc::SigColorSpaceClass
        || icc.color_space != cs::SigRgbData
        || icc.pcs != cs::SigXYZData
    {
        return false;
    }
    let Some(info) = read_profile_cicp_info(icc) else {
        return false;
    };
    if info.signal.matrix_coefficients != 0 {
        return false;
    }
    if info.to_xyz_d50_matrix().is_none()
        || !is_supported_transfer(info.signal.transfer_characteristics)
    {
        return false;
    }
    info.is_hdr_transfer() || read_profile_hagc(icc).is_some()
}

/// Check full ICC.1 Clause 8.7.1 required-tag conformance for an HDR ColorSpace Profile:
/// - [`is_hdr_colorspace_profile`] holds
/// - Both required SDR fallback tags (`AToB0Tag`, `BToA0Tag`) are present
/// - `chromaticAdaptationTag` (`'chad'`) is present whenever the `'cicp'` white point
///   differs from PCS D50 (`(0.3457, 0.3585)`).
pub(crate) fn has_hdr_colorspace_required_tags(icc: &IccProfile) -> bool {
    if !is_hdr_colorspace_profile(icc) {
        return false;
    }
    if profile::search_tag(icc, tags::SigAToB0Tag, true) < 0
        || profile::search_tag(icc, tags::SigBToA0Tag, true) < 0
    {
        return false;
    }
    if let Some(info) = read_profile_cicp_info(icc) {
        let non_d50_white = if info.signal.colour_primaries == 10 {
            true
        } else if let Some(xy) = info.primaries_xy() {
            (xy[6] - 0.3457).abs() > 1e-3 || (xy[7] - 0.3585).abs() > 1e-3
        } else {
            false
        };
        if non_d50_white && profile::search_tag(icc, tags::SigChromaticAdaptationTag, true) < 0 {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Pipeline Stage (`StageData::CicpEval`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct CompiledToneMap {
    /// Optional 3×3 matrix converting `cicp` linear RGB → HAGC gain application RGB.
    to_gain_space: Option<[[f64; 3]; 3]>,
    mapper: HagcTonemapper,
}

/// Direction of a [`CicpStage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CicpStageDir {
    /// Device RGB → internal `PCSXYZ` (`physical XYZ * INP_ADJ`).
    Input,
    /// Internal `PCSXYZ` (`physical XYZ * INP_ADJ`) → Device RGB.
    Output,
}

/// Pipeline stage executing an ICC.1 `'cicp'` (+ optional `'HAGC'` / RWTMO) transform.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct CicpStage {
    dir: CicpStageDir,
    transfer: u8,
    crwl_nits: f64,
    lw_nits: f64,
    luma: [f64; 3],
    /// Narrow-range scaling `(black, scale)` where:
    /// - Input: `(v - black) * inv_range`
    /// - Output: `v * range + black`
    narrow: Option<(f64, f64)>,
    tone_map: Option<CompiledToneMap>,
    /// Final matrix:
    /// - Input: `M_D50 * INP_ADJ` (from gain space if `to_gain_space` is `Some`, else from `cicp` space)
    /// - Output: `M_D50^-1 * OUTP_ADJ`
    matrix: [[f64; 3]; 3],
}

impl CicpStage {
    pub(crate) fn eval(&self, input: &[f32], output: &mut [f32]) {
        match self.dir {
            CicpStageDir::Input => {
                let mut rgb = [input[0] as f64, input[1] as f64, input[2] as f64];
                if let Some((black, inv_range)) = self.narrow {
                    rgb[0] = (rgb[0] - black) * inv_range;
                    rgb[1] = (rgb[1] - black) * inv_range;
                    rgb[2] = (rgb[2] - black) * inv_range;
                }
                let mut lin = transfer_decode_rgb(
                    self.transfer,
                    rgb,
                    self.crwl_nits,
                    self.lw_nits,
                    self.luma,
                );
                if let Some(tm) = &self.tone_map {
                    if let Some(m) = tm.to_gain_space {
                        lin = mat3_vec(m, lin);
                    }
                    let mapped = tm
                        .mapper
                        .map_rgb([lin[0] as f32, lin[1] as f32, lin[2] as f32]);
                    lin = [mapped[0] as f64, mapped[1] as f64, mapped[2] as f64];
                }
                let pcs = mat3_vec(self.matrix, lin);
                output[0] = pcs[0] as f32;
                output[1] = pcs[1] as f32;
                output[2] = pcs[2] as f32;
            }
            CicpStageDir::Output => {
                let pcs = [input[0] as f64, input[1] as f64, input[2] as f64];
                let lin = mat3_vec(self.matrix, pcs);
                let mut enc = transfer_encode_rgb(
                    self.transfer,
                    lin,
                    self.crwl_nits,
                    self.lw_nits,
                    self.luma,
                );
                if let Some((black, range)) = self.narrow {
                    enc[0] = enc[0] * range + black;
                    enc[1] = enc[1] * range + black;
                    enc[2] = enc[2] * range + black;
                }
                output[0] = enc[0] as f32;
                output[1] = enc[1] as f32;
                output[2] = enc[2] as f32;
            }
        }
    }
}

/// Narrow-range parameters for H.273 RGB (`black = 16/255`, `range = 219/255`,
/// or exact 16-bit `4096/65535`, `56064/65535` when `is_16bit`).
fn narrow_range_params(is_input: bool, is_16bit: bool) -> (f64, f64) {
    let (black, range) = if is_16bit {
        (4096.0 / 65535.0, 56064.0 / 65535.0)
    } else {
        (16.0 / 255.0, 219.0 / 255.0)
    };
    if is_input {
        (black, 1.0 / range)
    } else {
        (black, range)
    }
}

/// Try to build a CICP-driven **Input** pipeline (`Device RGB → PCS`) for `icc`
/// under `(policy, tone_map)`. Returns `None` to fall back to Clause 8.10.2.
pub(crate) fn try_build_cicp_input_pipeline(
    icc: &mut IccProfile,
    policy: CicpPolicy,
    tone_map: HdrToneMap,
    force_sdr_for_lab_dst: bool,
    is_16bit_input: bool,
) -> Option<Pipeline> {
    if policy == CicpPolicy::Ignore || tone_map == HdrToneMap::FallbackTags {
        return None;
    }
    if icc.color_space != cs::SigRgbData {
        return None;
    }
    let is_hdr_cs = is_hdr_colorspace_profile(icc);
    if policy == CicpPolicy::HdrColorSpaceOnly && !is_hdr_cs {
        return None;
    }
    let info = read_profile_cicp_info(icc)?;
    if info.signal.matrix_coefficients != 0 {
        return None;
    }
    if !is_supported_transfer(info.signal.transfer_characteristics) {
        return None;
    }
    let m_d50 = info.to_xyz_d50_matrix()?;
    let luma = info.native_luma_weights()?;

    let meta = HdrImageMetadata::from_profile(icc);
    let hagc = read_profile_hagc(icc);

    let crwl_nits = hagc
        .as_ref()
        .map(|h| h.hdr_reference_white())
        .or(meta.content_reference_white_nits)
        .unwrap_or(DEFAULT_HDR_REFERENCE_WHITE_NITS) as f64;
    let lw_nits = meta.effective_mastering_max_nits() as f64;

    let effective_target_stops: Option<f32> = match tone_map {
        HdrToneMap::FallbackTags => return None,
        HdrToneMap::None => {
            // ICC.1 §8.7.1: PCSLab is genuinely bounded at L* = 100 (diffuse white);
            // HDR signals targeting a PCSLab profile must tone-map to SDR (0 stops).
            if force_sdr_for_lab_dst && (info.is_hdr_transfer() || hagc.is_some()) {
                Some(0.0)
            } else {
                None
            }
        }
        HdrToneMap::TargetHeadroom { stops } => {
            let s = if force_sdr_for_lab_dst {
                0.0
            } else {
                crate::hagc::sanitize_target_headroom(stops)
            };
            Some(s)
        }
    };

    let (compiled_tm, final_m_d50) = if let Some(target_stops) = effective_target_stops {
        let (active_hagc, from_icc_tag) = if let Some(h) = hagc {
            (Some(h), true)
        } else if info.is_hdr_transfer() {
            // §8.7.1.4(b): synthesize RWTMO from CRWL / MDCV defaults.
            let ratio = (lw_nits / crwl_nits).max(1.0);
            let h_base = (log2(ratio) as f32).clamp(0.0, MAX_HDR_HEADROOM_STOPS);
            (HagcMetadata::reference_white_tone_map(h_base).ok(), false)
        } else {
            (None, false)
        };

        if let Some(h) = active_hagc {
            let mapper = if from_icc_tag {
                h.compile_icc(target_stops)
            } else {
                h.compile(target_stops)
            };
            let gain_xy = h.chromaticities().xy_coords_f64();
            let same_primaries = info.primaries_xy().is_some_and(|src_xy| {
                src_xy
                    .iter()
                    .zip(gain_xy.iter())
                    .all(|(a, b)| (a - b).abs() < 1e-4)
            });
            if same_primaries {
                (
                    Some(CompiledToneMap {
                        to_gain_space: None,
                        mapper,
                    }),
                    m_d50,
                )
            } else if let Some(m_gain_d50) = primaries_to_xyz_d50_matrix(gain_xy)
                && let Some(m_gain_d50_inv) = mat3_inv(m_gain_d50)
            {
                let to_gain = mat3_mul(m_gain_d50_inv, m_d50);
                (
                    Some(CompiledToneMap {
                        to_gain_space: Some(to_gain),
                        mapper,
                    }),
                    m_gain_d50,
                )
            } else {
                (
                    Some(CompiledToneMap {
                        to_gain_space: None,
                        mapper,
                    }),
                    m_d50,
                )
            }
        } else {
            (None, m_d50)
        }
    } else {
        (None, m_d50)
    };

    let mut scaled = final_m_d50;
    for row in &mut scaled {
        for cell in row {
            *cell *= INP_ADJ;
        }
    }

    let narrow =
        (info.signal.video_full_range_flag == 0).then(|| narrow_range_params(true, is_16bit_input));

    let stage = CicpStage {
        dir: CicpStageDir::Input,
        transfer: info.signal.transfer_characteristics,
        crwl_nits,
        lw_nits,
        luma,
        narrow,
        tone_map: compiled_tm,
        matrix: scaled,
    };

    let ctx = icc.ctx.as_ref();
    let mut lut = pipeline_alloc(ctx, 3, 3)?;
    let st = crate::lut::stage_alloc_cicp(stage);
    if !lut.insert_stage(StageLoc::AtEnd, st) {
        return None;
    }
    if icc.pcs == cs::SigLabData {
        let lab = crate::lut::stage_alloc_xyz2lab(ctx);
        if !lut.insert_stage(StageLoc::AtEnd, lab) {
            return None;
        }
    }
    Some(lut)
}

/// Try to build a CICP-driven **Output** pipeline (`PCS → Device RGB`) for `icc`
/// under `policy`. Returns `None` to fall back to Clause 8.10.2.
pub(crate) fn try_build_cicp_output_pipeline(
    icc: &mut IccProfile,
    policy: CicpPolicy,
    tone_map: HdrToneMap,
    is_16bit_output: bool,
) -> Option<Pipeline> {
    if policy == CicpPolicy::Ignore || tone_map == HdrToneMap::FallbackTags {
        return None;
    }
    if icc.color_space != cs::SigRgbData {
        return None;
    }
    let is_hdr_cs = is_hdr_colorspace_profile(icc);
    if policy == CicpPolicy::HdrColorSpaceOnly && !is_hdr_cs {
        return None;
    }
    let info = read_profile_cicp_info(icc)?;
    if info.signal.matrix_coefficients != 0 {
        return None;
    }
    if !is_supported_transfer(info.signal.transfer_characteristics) {
        return None;
    }
    let m_d50 = info.to_xyz_d50_matrix()?;
    let m_inv = mat3_inv(m_d50)?;
    let luma = info.native_luma_weights()?;

    let meta = HdrImageMetadata::from_profile(icc);
    let hagc = read_profile_hagc(icc);
    let crwl_nits = hagc
        .as_ref()
        .map(|h| h.hdr_reference_white())
        .or(meta.content_reference_white_nits)
        .unwrap_or(DEFAULT_HDR_REFERENCE_WHITE_NITS) as f64;
    let lw_nits = meta.effective_mastering_max_nits() as f64;

    let mut scaled = m_inv;
    for row in &mut scaled {
        for cell in row {
            *cell *= OUTP_ADJ;
        }
    }

    let narrow = (info.signal.video_full_range_flag == 0)
        .then(|| narrow_range_params(false, is_16bit_output));

    let stage = CicpStage {
        dir: CicpStageDir::Output,
        transfer: info.signal.transfer_characteristics,
        crwl_nits,
        lw_nits,
        luma,
        narrow,
        tone_map: None,
        matrix: scaled,
    };

    let ctx = icc.ctx.as_ref();
    let mut lut = pipeline_alloc(ctx, 3, 3)?;
    if icc.pcs == cs::SigLabData {
        let xyz = crate::lut::stage_alloc_lab2xyz(ctx);
        if !lut.insert_stage(StageLoc::AtEnd, xyz) {
            return None;
        }
    }
    let st = crate::lut::stage_alloc_cicp(stage);
    if !lut.insert_stage(StageLoc::AtEnd, st) {
        return None;
    }
    Some(lut)
}

/// Helper called by `lut.rs` when evaluating a `StageData::CicpEval` stage.
pub(crate) fn evaluate_cicp_stage(input: &[f32], output: &mut [f32], stage: &Stage) {
    if let StageData::CicpEval(c) = &stage.data {
        c.eval(input, output);
    }
}

// ---------------------------------------------------------------------------
// Phase 3: Conforming ICC.1 Clause 8.7.1 HDR ColorSpace Profile authoring
// ---------------------------------------------------------------------------

/// Build a conforming ICC.1 Clause 8.7.1 High Dynamic Range (HDR) ColorSpace Profile.
///
/// Populates:
/// - Header: `ColorSpace` (`'spac'`), `RGB`, `XYZ` PCS, v4.4.0.0, optional embedded
///   flags (`0x3`) when `image_specific && hagc.is_some()` (HAGC §1.1).
/// - Required tags: `desc`, `cprt`, `wtpt` (D50), conditional `chad` (Bradford
///   from native white to D50), `cicp` (12-byte or 44-byte custom chromaticities),
///   and backward-compatible SDR `AToB0Tag` / `BToA0Tag` (17³ `lutAToBType` /
///   `lutBToAType` per §8.7.1.2 and HAGC Annex 2).
/// - Optional tags: `'HAGC'` (`headroomAdaptiveGainCurveTag`) and `'meta'`
///   (`dictType` with `CRWL` / `MDCV`).
pub(crate) fn create_hdr_colorspace_profile(
    ctx: Option<crate::context::Context>,
    description: &str,
    cicp: &CicpInfo,
    hagc: Option<&HagcMetadata>,
    meta: Option<&HdrImageMetadata>,
    image_specific: bool,
) -> Option<Box<IccProfile>> {
    use crate::fixed::{double_to_s15_fixed16, quick_saturate_word};
    use crate::lut::{stage_alloc_clut16bit, stage_alloc_identity_curves, stage_sample_clut16bit};
    use crate::named::{Wchar, dict_add_entry, dict_alloc, mlu_alloc, mlu_set_wide};
    use crate::types::{CieXyz, INTENT_RELATIVE_COLORIMETRIC};

    // Validate Clause 8.7.1.2 requirements.
    if cicp.signal.matrix_coefficients != 0
        || cicp.signal.video_full_range_flag > 1
        || !is_supported_transfer(cicp.signal.transfer_characteristics)
        || (!cicp.is_hdr_transfer() && hagc.is_none())
    {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_NOT_SUITABLE,
            "HDR ColorSpace Profile requires RGB CICP with Linear/PQ/HLG transfer or an HAGC tag",
        );
        return None;
    }
    if cicp.signal.colour_primaries == 2 && cicp.chromaticities.is_none() {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_NOT_SUITABLE,
            "ColourPrimaries 2 in an HDR ColorSpace Profile requires 44-byte custom chromaticities",
        );
        return None;
    }
    let _m_d50 = cicp.to_xyz_d50_matrix()?;

    let mut icc = profile::create_profile_placeholder(ctx);
    icc.version = 0x0440_0000; // v4.4.0.0
    icc.device_class = pc::SigColorSpaceClass;
    icc.color_space = cs::SigRgbData;
    icc.pcs = cs::SigXYZData;
    icc.rendering_intent = INTENT_RELATIVE_COLORIMETRIC;
    if image_specific && hagc.is_some() {
        // HAGC §1.1: bit 0 = embedded, bit 1 = cannot be used independently.
        icc.flags |= 0x3;
    }

    let to_wide = |s: &str| -> Vec<Wchar> { s.chars().map(|c| c as Wchar).collect() };

    let mut desc = mlu_alloc(None, 1)?;
    let mut cprt = mlu_alloc(None, 1)?;
    if !mlu_set_wide(&mut desc, b"en", b"US", &to_wide(description))
        || !mlu_set_wide(
            &mut cprt,
            b"en",
            b"US",
            &to_wide("No copyright, use freely"),
        )
    {
        return None;
    }
    if !profile::cms_write_tag(
        &mut icc,
        tags::SigProfileDescriptionTag,
        Some(TagObject::Mlu(desc)),
    ) || !profile::cms_write_tag(&mut icc, tags::SigCopyrightTag, Some(TagObject::Mlu(cprt)))
    {
        return None;
    }

    // D50 media white point + conditional Bradford 'chad'.
    let d50 = CieXyz {
        X: D50_XYZ[0],
        Y: D50_XYZ[1],
        Z: D50_XYZ[2],
    };
    if !profile::cms_write_tag(
        &mut icc,
        tags::SigMediaWhitePointTag,
        Some(TagObject::Xyz(d50)),
    ) {
        return None;
    }
    if let Some(brad) = cicp.bradford_to_d50() {
        let is_identity = (0..3).all(|r| {
            (0..3).all(|c| {
                let target = if r == c { 1.0 } else { 0.0 };
                (brad[r][c] - target).abs() < 1e-4
            })
        });
        if !is_identity {
            let flat = vec![
                brad[0][0], brad[0][1], brad[0][2], brad[1][0], brad[1][1], brad[1][2], brad[2][0],
                brad[2][1], brad[2][2],
            ];
            if !profile::cms_write_tag(
                &mut icc,
                tags::SigChromaticAdaptationTag,
                Some(TagObject::S15Fixed16(flat)),
            ) {
                return None;
            }
        }
    }

    // Write 'cicp' (12-byte or 44-byte custom chromaticities).
    if !profile::cms_write_tag(
        &mut icc,
        tags::SigcicpTag,
        Some(TagObject::VideoSignal(cicp.signal)),
    ) {
        return None;
    }
    if let Some(coords) = cicp.chromaticities {
        let fixed: [i32; 8] = std::array::from_fn(|k| double_to_s15_fixed16(coords[k]));
        let raw = crate::spec::encode_cicp(cicp.signal, Some(fixed));
        let idx = profile::search_tag(&icc, tags::SigcicpTag, true) as usize;
        icc.tag_sizes[idx] = raw.len() as u32;
        icc.tag_raw[idx] = Some(raw);
        if !crate::spec::enabled(icc.ctx.as_ref()) {
            icc.tag_save_as_raw[idx] = true;
        }
    }

    // Optional 'HAGC' tag (stored as raw 4-byte-padded 'hagc' payload).
    if let Some(h) = hagc {
        let raw = h.to_icc_tag_bytes().ok()?;
        if !profile::cms_write_raw_tag(&mut icc, SIG_HAGC_TAG, &raw) {
            return None;
        }
    }

    // Optional 'meta' dictType with CRWL / MDCV / CLL / CCV entries per the
    // ICC dictType Metadata Registry.
    if let Some(m) = meta {
        let pos = |opt: Option<f32>| opt.filter(|v| v.is_finite() && *v > 0.0);
        let nonneg = |opt: Option<f32>| opt.filter(|v| v.is_finite() && *v >= 0.0);
        let has_crwl = pos(m.content_reference_white_nits).is_some();
        let has_mdcv = pos(m.mastering_display_max_nits).is_some()
            || pos(m.mastering_display_min_nits).is_some()
            || m.mastering_display_primaries.is_some();
        let has_cll = pos(m.content_light_level_max_nits).is_some()
            || pos(m.content_light_level_avg_nits).is_some()
            || m.content_light_level_primaries.is_some();
        let has_ccv = pos(m.content_color_volume_max_nits).is_some()
            || pos(m.content_color_volume_avg_nits).is_some()
            || pos(m.content_color_volume_min_nits).is_some()
            || m.content_color_volume_primaries.is_some();

        if has_crwl || has_mdcv || has_cll || has_ccv {
            let mut dict = dict_alloc(None);
            if let Some(crwl) = pos(m.content_reference_white_nits) {
                let v = format!("{crwl}");
                dict_add_entry(&mut dict, &to_wide("CRWL"), Some(&to_wide(&v)), None, None);
            }
            if has_mdcv {
                let max_l = nonneg(m.mastering_display_max_nits).unwrap_or(0.0);
                let min_l = nonneg(m.mastering_display_min_nits).unwrap_or(0.0);
                let prim = m
                    .mastering_display_primaries
                    .unwrap_or(cicp.signal.colour_primaries);
                let v = format!("{max_l}, {min_l}, {prim}");
                dict_add_entry(&mut dict, &to_wide("MDCV"), Some(&to_wide(&v)), None, None);
            }
            if has_cll {
                let max_l = nonneg(m.content_light_level_max_nits).unwrap_or(0.0);
                let avg_l = nonneg(m.content_light_level_avg_nits).unwrap_or(0.0);
                let prim = m
                    .content_light_level_primaries
                    .unwrap_or(cicp.signal.colour_primaries);
                let v = format!("{max_l}, {avg_l}, {prim}");
                dict_add_entry(&mut dict, &to_wide("CLL"), Some(&to_wide(&v)), None, None);
            }
            if has_ccv {
                let max_l = nonneg(m.content_color_volume_max_nits).unwrap_or(0.0);
                let avg_l = nonneg(m.content_color_volume_avg_nits).unwrap_or(0.0);
                let min_l = nonneg(m.content_color_volume_min_nits).unwrap_or(0.0);
                let prim = m
                    .content_color_volume_primaries
                    .unwrap_or(cicp.signal.colour_primaries);
                let v = format!("{max_l}, {avg_l}, {min_l}, {prim}");
                dict_add_entry(&mut dict, &to_wide("CCV"), Some(&to_wide(&v)), None, None);
            }
            if !profile::cms_write_tag(
                &mut icc,
                tags::SigMetaTag,
                Some(TagObject::Dictionary(dict)),
            ) {
                return None;
            }
        }
    }

    // Build backward-compatible SDR AToB0Tag and BToA0Tag (17^3 lutAToBType / lutBToAType).
    let sdr_in_pipe = try_build_cicp_input_pipeline(
        &mut icc,
        CicpPolicy::HdrColorSpaceOnly,
        HdrToneMap::TargetHeadroom { stops: 0.0 },
        false,
        true,
    )?;
    let sdr_out_pipe = try_build_cicp_output_pipeline(
        &mut icc,
        CicpPolicy::HdrColorSpaceOnly,
        HdrToneMap::TargetHeadroom { stops: 0.0 },
        true,
    )?;

    let mut a2b0 = pipeline_alloc(icc.ctx.as_ref(), 3, 3)?;
    let a_in = stage_alloc_identity_curves(icc.ctx.as_ref(), 3)?;
    let mut a_clut = stage_alloc_clut16bit(icc.ctx.as_ref(), 17, 3, 3, None)?;
    let a_out = stage_alloc_identity_curves(icc.ctx.as_ref(), 3)?;
    let ok_a = stage_sample_clut16bit(
        &mut a_clut,
        &mut |inp, out| {
            let f_in = [
                inp[0] as f32 / 65535.0,
                inp[1] as f32 / 65535.0,
                inp[2] as f32 / 65535.0,
            ];
            let mut f_out = [0.0f32; 3];
            sdr_in_pipe.eval_float(&f_in, &mut f_out);
            out[0] = quick_saturate_word(f_out[0] as f64 * 65535.0);
            out[1] = quick_saturate_word(f_out[1] as f64 * 65535.0);
            out[2] = quick_saturate_word(f_out[2] as f64 * 65535.0);
            1
        },
        0,
    );
    if !ok_a
        || !a2b0.insert_stage(StageLoc::AtEnd, a_in)
        || !a2b0.insert_stage(StageLoc::AtEnd, a_clut)
        || !a2b0.insert_stage(StageLoc::AtEnd, a_out)
    {
        return None;
    }

    let mut b2a0 = pipeline_alloc(icc.ctx.as_ref(), 3, 3)?;
    let b_in = stage_alloc_identity_curves(icc.ctx.as_ref(), 3)?;
    let mut b_clut = stage_alloc_clut16bit(icc.ctx.as_ref(), 17, 3, 3, None)?;
    let b_out = stage_alloc_identity_curves(icc.ctx.as_ref(), 3)?;
    let ok_b = stage_sample_clut16bit(
        &mut b_clut,
        &mut |inp, out| {
            let f_in = [
                inp[0] as f32 / 65535.0,
                inp[1] as f32 / 65535.0,
                inp[2] as f32 / 65535.0,
            ];
            let mut f_out = [0.0f32; 3];
            sdr_out_pipe.eval_float(&f_in, &mut f_out);
            out[0] = quick_saturate_word(f_out[0] as f64 * 65535.0);
            out[1] = quick_saturate_word(f_out[1] as f64 * 65535.0);
            out[2] = quick_saturate_word(f_out[2] as f64 * 65535.0);
            1
        },
        0,
    );
    if !ok_b
        || !b2a0.insert_stage(StageLoc::AtEnd, b_in)
        || !b2a0.insert_stage(StageLoc::AtEnd, b_clut)
        || !b2a0.insert_stage(StageLoc::AtEnd, b_out)
    {
        return None;
    }

    if !profile::cms_write_tag(&mut icc, tags::SigAToB0Tag, Some(TagObject::LutA2B(a2b0)))
        || !profile::cms_write_tag(&mut icc, tags::SigBToA0Tag, Some(TagObject::LutB2A(b2a0)))
    {
        return None;
    }

    Some(icc)
}
