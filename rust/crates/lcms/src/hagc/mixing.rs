//! Validated input component mixing for SMPTE ST 2094-50:2026 / ICC `'HAGC'`
//! (Component Mixing Type `0..=3`).

use whereat::{At, at};

use super::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MixingKind {
    MaxRgb,
    PerComponent,
    MaxAndMean,
    Custom,
}

/// Validated input component mixing mode for HAGC (Component Mixing Type `0..=3`).
///
/// Weights are validated at construction time (`k_i ∈ [0, 1]`, `sum > 0` per
/// SMPTE ST 2094-50 §6.4.2) and stored pre-normalized so evaluation never falls
/// back or multiplies zero weights by non-finite channels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ComponentMixing {
    kind: MixingKind,
    raw: [f32; 6],
    norm: [f32; 6],
}

impl ComponentMixing {
    /// Type 0: `max(R, G, B)` applied uniformly to all three channels.
    #[inline]
    #[must_use]
    pub const fn max_rgb() -> Self {
        Self {
            kind: MixingKind::MaxRgb,
            raw: [0.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            norm: [0.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        }
    }

    /// Type 1: per-component `[R, G, B]` evaluated independently.
    #[inline]
    #[must_use]
    pub const fn per_component() -> Self {
        Self {
            kind: MixingKind::PerComponent,
            raw: [0.0, 0.0, 0.0, 0.0, 0.0, 1.0],
            norm: [0.0, 0.0, 0.0, 0.0, 0.0, 1.0],
        }
    }

    /// Type 2: `(R + G + B) / 6 + max(R, G, B) / 2` applied uniformly.
    #[inline]
    #[must_use]
    pub const fn max_and_mean() -> Self {
        let w = [1.0 / 6.0, 1.0 / 6.0, 1.0 / 6.0, 0.5, 0.0, 0.0];
        Self {
            kind: MixingKind::MaxAndMean,
            raw: w,
            norm: w,
        }
    }

    /// Type 3: weighted combination
    /// `(k_R*R + k_G*G + k_B*B + k_Max*max + k_Min*min + k_Component*C) / sum`.
    #[cfg_attr(has_optimize_attr, optimize(size))]
    pub fn custom(
        red: f32,
        green: f32,
        blue: f32,
        max: f32,
        min: f32,
        component: f32,
    ) -> Result<Self, At<Error>> {
        let raw = [red, green, blue, max, min, component];
        if raw
            .iter()
            .any(|&v| !v.is_finite() || !(0.0..=1.0).contains(&v))
        {
            return Err(at!(Error::InvalidComponentMixing));
        }
        let sum: f32 = raw.iter().sum();
        if sum <= 0.0 || !sum.is_finite() {
            return Err(at!(Error::InvalidComponentMixing));
        }
        let inv = 1.0 / sum;
        Ok(Self {
            kind: MixingKind::Custom,
            raw,
            norm: [
                raw[0] * inv,
                raw[1] * inv,
                raw[2] * inv,
                raw[3] * inv,
                raw[4] * inv,
                raw[5] * inv,
            ],
        })
    }

    /// Wire mixing type code (`0` = MaxRgb, `1` = PerComponent, `2` = MaxAndMean, `3` = Custom).
    #[inline]
    #[must_use]
    pub const fn mixing_type(&self) -> u8 {
        match self.kind {
            MixingKind::MaxRgb => 0,
            MixingKind::PerComponent => 1,
            MixingKind::MaxAndMean => 2,
            MixingKind::Custom => 3,
        }
    }

    /// Raw validated weights `[red, green, blue, max, min, component]` in `[0, 1]`.
    #[inline]
    #[must_use]
    pub const fn raw_weights(&self) -> [f32; 6] {
        self.raw
    }

    /// Pre-normalized weights `[red, green, blue, max, min, component]` summing to `1.0`.
    #[inline]
    #[must_use]
    pub const fn normalized_weights(&self) -> [f32; 6] {
        self.norm
    }

    /// Whether the same scalar mixed value is shared across all three channels.
    #[inline]
    #[must_use]
    pub const fn is_achromatic(&self) -> bool {
        self.norm[5] == 0.0
    }

    /// Mix `[R, G, B]` without ever multiplying a zero weight by a non-finite channel.
    #[inline]
    #[cfg_attr(has_optimize_attr, optimize(speed))]
    #[must_use]
    pub(crate) fn mix_rgb(&self, rgb: [f32; 3]) -> [f32; 3] {
        match self.kind {
            MixingKind::MaxRgb => {
                let m = rgb[0].max(rgb[1]).max(rgb[2]);
                [m, m, m]
            }
            MixingKind::PerComponent => rgb,
            MixingKind::MaxAndMean => {
                let max_c = rgb[0].max(rgb[1]).max(rgb[2]);
                let common = (rgb[0] + rgb[1] + rgb[2]) * (1.0 / 6.0) + max_c * 0.5;
                [common, common, common]
            }
            MixingKind::Custom => {
                let [kr, kg, kb, kmax, kmin, kcomp] = self.norm;
                let mut common = 0.0f32;
                if kr > 0.0 {
                    common += kr * rgb[0];
                }
                if kg > 0.0 {
                    common += kg * rgb[1];
                }
                if kb > 0.0 {
                    common += kb * rgb[2];
                }
                if kmax > 0.0 {
                    let max_c = rgb[0].max(rgb[1]).max(rgb[2]);
                    common += kmax * max_c;
                }
                if kmin > 0.0 {
                    let min_c = rgb[0].min(rgb[1]).min(rgb[2]);
                    common += kmin * min_c;
                }
                if kcomp == 0.0 {
                    [common, common, common]
                } else {
                    [
                        common + kcomp * rgb[0],
                        common + kcomp * rgb[1],
                        common + kcomp * rgb[2],
                    ]
                }
            }
        }
    }
}
