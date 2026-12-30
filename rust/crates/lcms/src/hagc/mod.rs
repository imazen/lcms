//! SMPTE ST 2094-50:2026 / ICC.1 `'HAGC'` (`headroomAdaptiveGainCurveType`)
//! and ISO 22028-5 Reference White Tone Mapping Operator (RWTMO).
//!
//! Enabled via the opt-in `hdr` Cargo feature (default off).
//!
//! Licensed under MIT OR Apache-2.0 (relicensed from `imazen/zentone` by the
//! copyright holder for inclusion in `lcms` with zero additional dependencies).
//!
//! Implements:
//! - ICC.1 Amendment: Headroom Adaptive Gain Curve Tag and Type (`2026-10-19`)
//! - SMPTE ST 2094-50:2026 binary payload codec, Clause C.3.8 RWTMO, and
//!   Clause C.3.9 PCHIP slope derivation.

#![forbid(unsafe_code)]

mod curve;
mod error;
mod metadata;
mod mixing;
mod rwtmo;
mod tonemap;
mod wire;

#[cfg(test)]
mod tests;

pub use curve::{ControlPoint, GainCurve};
pub use error::Error;
pub use metadata::{Alternate, Chromaticities, Metadata};
pub use mixing::ComponentMixing;
pub(crate) use tonemap::HagcTonemapper;

/// Default HDR Reference White luminance (`203.0 cd/m²`, ITU-R BT.2408 / ISO 22028-5).
pub const DEFAULT_HDR_REFERENCE_WHITE_NITS: f32 = 203.0;

/// Default Mastering Display peak luminance (`1000.0 cd/m²`, ICC.1 §8.7.1.5).
pub const DEFAULT_MASTERING_DISPLAY_MAX_NITS: f32 = 1000.0;

/// Maximum representable headroom in SMPTE ST 2094-50:2026 (`6.0` stops = 64×).
pub const MAX_HDR_HEADROOM_STOPS: f32 = 6.0;

/// Maximum number of alternate images in an HAGC payload.
pub const MAX_ALTERNATE_IMAGES: usize = 4;

/// Maximum number of control points per gain curve (`1..=32`).
pub const MAX_CONTROL_POINTS: usize = 32;

/// Maximum control point input coordinate `x` (`64.0` = `2^6`).
pub const MAX_CONTROL_POINT_X: f32 = 64.0;

/// Maximum absolute control point log2 gain `|y|` (`6.0` stops).
pub const MAX_CONTROL_POINT_Y: f32 = 6.0;

/// ICC `'HAGC'` tag signature (`0x48414743`).
pub const SIG_HAGC_TAG: u32 = 0x4841_4743;

/// Sanitize a target headroom value in log2 stops:
/// `NaN` → `0.0`, `+inf` → `6.0`, `-inf` → `0.0`, finite → `clamp(0.0, 6.0)`.
#[inline]
pub(crate) fn sanitize_target_headroom(stops: f32) -> f32 {
    if stops.is_nan() {
        0.0
    } else {
        stops.clamp(0.0, MAX_HDR_HEADROOM_STOPS)
    }
}
