//! ICC.1 CICP-in-ICC, 44-byte custom primaries (`2026-10-19`), and Clause 8.7.1
//! High Dynamic Range (HDR) ColorSpace Profile (`2026-12-03`) pipeline support.
//!
//! Enabled via the opt-in `hdr` Cargo feature (default off).
//!
//! Licensed under MIT OR Apache-2.0 (H.273 primary/transfer tables derived from
//! `imazen/zenpixels` and HLG OOTF / HAGC relicensed from `imazen/zentone` by
//! the copyright holder).

#![forbid(unsafe_code)]

mod author;
mod metadata;
mod stage;
mod tables;
mod transfer;

use crate::tagtypes::VideoSignal;
pub(crate) use author::create_hdr_colorspace_profile;
pub use metadata::HdrImageMetadata;
pub use stage::CicpStage;
pub(crate) use stage::{
    evaluate_cicp_stage, has_hdr_colorspace_required_tags, is_hdr_colorspace_profile,
    read_profile_cicp_info, read_profile_hagc, try_build_cicp_input_pipeline,
    try_build_cicp_output_pipeline,
};
use tables::{
    bradford_adapt_to_d50, primaries_to_native_matrix, primaries_to_xyz_d50_matrix,
    primaries_xy_from_h273,
};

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
    /// Prefer `'cicp'` on both HDR ColorSpace Profiles and RGB v4 Input/Display
    /// profiles whenever `'cicp'` is valid and carries recognized primaries
    /// (including the 44-byte `ColourPrimaries == 2` custom chromaticities) and
    /// transfer function. Falls back to Clause 8.10.2 when `'cicp'` is absent,
    /// unsupported, or on an ineligible profile class/version (e.g. Output `'prtr'`
    /// or v2 profiles).
    ///
    /// Note: ITU-T H.273 transfers `1` (BT.709), `6` (BT.601), `14` and `15`
    /// (BT.2020 10/12-bit) are decoded with the inverse H.273 Table 3 OETF
    /// (matching `zenpixels-convert` and web image pipelines rather than BT.1886
    /// `γ = 2.4`). Narrow-range float inputs/outputs use 8-bit studio scaling
    /// (`16/255` black, `219/255` range).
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
    /// Uses the profile's `'HAGC'` tag (SMPTE ST 2094-50:2026) when present with
    /// tone-mapping enabled (§8.7.1.4(a)), otherwise applies the ISO 22028-5 /
    /// ST 2094-50 Clause C.3.8 Reference White Tone Mapping Operator parameterized
    /// by `HAGC` / `CRWL` and `MDCV` metadata (defaults `203` / `1000 cd/m²`,
    /// §8.7.1.4(b)).
    ///
    /// Per ICC.1 §8.7.1.3, linking into a `PCSLab`-connected destination profile
    /// always overrides `stops` to `0.0` (SDR).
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
#[non_exhaustive]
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
    #[must_use]
    pub const fn primaries_xy(&self) -> Option<[f64; 8]> {
        if self.signal.colour_primaries == 2 {
            return self.chromaticities;
        }
        primaries_xy_from_h273(self.signal.colour_primaries)
    }

    /// Compute the 3×3 D50-adapted `RGB → PCSXYZ` matrix per Annex 1 of the
    /// ICC.1 `cicpType` amendment (`2026-10-19`).
    #[cfg_attr(has_optimize_attr, optimize(size))]
    #[must_use]
    pub fn to_xyz_d50_matrix(&self) -> Option<[[f64; 3]; 3]> {
        if self.signal.colour_primaries == 10 {
            return bradford_adapt_to_d50(1.0 / 3.0, 1.0 / 3.0);
        }
        let xy = self.primaries_xy()?;
        primaries_to_xyz_d50_matrix(xy)
    }

    /// Compute the native-white RGB→Y luminance weights (row 1 of `M_native`).
    #[cfg_attr(has_optimize_attr, optimize(size))]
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
    #[cfg_attr(has_optimize_attr, optimize(size))]
    #[must_use]
    pub fn bradford_to_d50(&self) -> Option<[[f64; 3]; 3]> {
        if self.signal.colour_primaries == 10 {
            return bradford_adapt_to_d50(1.0 / 3.0, 1.0 / 3.0);
        }
        let xy = self.primaries_xy()?;
        bradford_adapt_to_d50(xy[6], xy[7])
    }
}
