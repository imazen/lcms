//! Compiled SMPTE ST 2094-50:2026 / ICC `'HAGC'` evaluator.

use crate::math::exp2;

use super::{ComponentMixing, GainCurve, MAX_ALTERNATE_IMAGES, Metadata, sanitize_target_headroom};

#[derive(Clone, Debug)]
struct WeightedCurve {
    weight: f32,
    mixing: ComponentMixing,
    curve: GainCurve,
}

impl WeightedCurve {
    #[inline]
    #[cfg_attr(has_optimize_attr, optimize(speed))]
    fn eval_rgb(&self, rgb: [f32; 3]) -> [f32; 3] {
        let mixed = self.mixing.mix_rgb(rgb);
        if self.mixing.is_achromatic() {
            let g = self.curve.eval(mixed[0]);
            [g, g, g]
        } else {
            [
                self.curve.eval(mixed[0]),
                self.curve.eval(mixed[1]),
                self.curve.eval(mixed[2]),
            ]
        }
    }
}

#[inline]
#[cfg_attr(has_optimize_attr, optimize(speed))]
fn apply_gain_channel(c: f32, log2_gain: f32) -> f32 {
    if !c.is_finite() {
        return c;
    }
    if c == 0.0 {
        return 0.0;
    }
    let exp = if log2_gain.is_nan() {
        0.0
    } else {
        log2_gain.clamp(-127.0, 127.0)
    };
    let out = c * (exp2(exp as f64) as f32);
    if out.is_finite() {
        out
    } else if out.is_sign_negative() {
        -f32::MAX
    } else {
        f32::MAX
    }
}

#[derive(Clone, Debug)]
enum CompiledMode {
    Identity,
    IccClamp(f32),
    Active {
        first: WeightedCurve,
        second: Option<WeightedCurve>,
    },
}

/// Compiled SMPTE ST 2094-50:2026 / ICC `'HAGC'` evaluator for a fixed target headroom.
#[derive(Clone, Debug)]
pub(crate) struct HagcTonemapper {
    mode: CompiledMode,
}

impl HagcTonemapper {
    #[cfg_attr(has_optimize_attr, optimize(size))]
    pub(crate) fn from_metadata(
        meta: &Metadata,
        target_headroom_stops: f32,
        icc_zero_alt_clamp: bool,
    ) -> Self {
        let target = sanitize_target_headroom(target_headroom_stops);

        if !meta.tone_map_enabled {
            return Self {
                mode: CompiledMode::Identity,
            };
        }

        if meta.alternates.is_empty() {
            let mode = if icc_zero_alt_clamp {
                CompiledMode::IccClamp(exp2(target as f64) as f32)
            } else {
                CompiledMode::Identity
            };
            return Self { mode };
        }

        let mut h_vals = [0.0f32; MAX_ALTERNATE_IMAGES + 1];
        let mut h_idx: [Option<usize>; MAX_ALTERNATE_IMAGES + 1] = [None; MAX_ALTERNATE_IMAGES + 1];
        let mut n = 0usize;
        let mut inserted_base = false;
        for (i, alt) in meta.alternates.iter().enumerate() {
            if !inserted_base && meta.baseline_hdr_headroom < alt.hdr_headroom {
                h_vals[n] = meta.baseline_hdr_headroom;
                h_idx[n] = None;
                n += 1;
                inserted_base = true;
            }
            h_vals[n] = alt.hdr_headroom;
            h_idx[n] = Some(i);
            n += 1;
        }
        if !inserted_base {
            h_vals[n] = meta.baseline_hdr_headroom;
            h_idx[n] = None;
            n += 1;
        }

        let make_weighted = |idx: usize, weight: f32| -> WeightedCurve {
            let alt = &meta.alternates[idx];
            WeightedCurve {
                weight,
                mixing: alt.mixing,
                curve: alt.curve.clone(),
            }
        };

        let mode = if target <= h_vals[0] {
            match h_idx[0] {
                Some(idx) => CompiledMode::Active {
                    first: make_weighted(idx, 1.0),
                    second: None,
                },
                None => CompiledMode::Identity,
            }
        } else if target >= h_vals[n - 1] {
            match h_idx[n - 1] {
                Some(idx) => CompiledMode::Active {
                    first: make_weighted(idx, 1.0),
                    second: None,
                },
                None => CompiledMode::Identity,
            }
        } else {
            let mut seg = 0usize;
            for i in 0..n - 1 {
                if h_vals[i] <= target && target <= h_vals[i + 1] {
                    seg = i;
                    break;
                }
            }
            let denom = h_vals[seg + 1] - h_vals[seg];
            let w0 = if denom > 0.0 {
                (h_vals[seg + 1] - target) / denom
            } else {
                1.0
            };
            let w1 = 1.0 - w0;
            match (h_idx[seg], h_idx[seg + 1]) {
                (None, None) => CompiledMode::Identity,
                (Some(i0), None) => {
                    if w0 > 0.0 {
                        CompiledMode::Active {
                            first: make_weighted(i0, w0),
                            second: None,
                        }
                    } else {
                        CompiledMode::Identity
                    }
                }
                (None, Some(i1)) => {
                    if w1 > 0.0 {
                        CompiledMode::Active {
                            first: make_weighted(i1, w1),
                            second: None,
                        }
                    } else {
                        CompiledMode::Identity
                    }
                }
                (Some(i0), Some(i1)) => {
                    if w0 <= 0.0 {
                        CompiledMode::Active {
                            first: make_weighted(i1, w1),
                            second: None,
                        }
                    } else if w1 <= 0.0 {
                        CompiledMode::Active {
                            first: make_weighted(i0, w0),
                            second: None,
                        }
                    } else {
                        CompiledMode::Active {
                            first: make_weighted(i0, w0),
                            second: Some(make_weighted(i1, w1)),
                        }
                    }
                }
            }
        };

        Self { mode }
    }

    #[inline]
    #[cfg_attr(has_optimize_attr, optimize(speed))]
    pub(crate) fn map_rgb(&self, rgb: [f32; 3]) -> [f32; 3] {
        match &self.mode {
            CompiledMode::Identity => rgb,
            CompiledMode::IccClamp(peak) => [
                if rgb[0].is_nan() {
                    rgb[0]
                } else {
                    rgb[0].clamp(0.0, *peak)
                },
                if rgb[1].is_nan() {
                    rgb[1]
                } else {
                    rgb[1].clamp(0.0, *peak)
                },
                if rgb[2].is_nan() {
                    rgb[2]
                } else {
                    rgb[2].clamp(0.0, *peak)
                },
            ],
            CompiledMode::Active { first, second } => {
                let g0 = first.eval_rgb(rgb);
                match second {
                    None => [
                        apply_gain_channel(rgb[0], first.weight * g0[0]),
                        apply_gain_channel(rgb[1], first.weight * g0[1]),
                        apply_gain_channel(rgb[2], first.weight * g0[2]),
                    ],
                    Some(sec) => {
                        let g1 = sec.eval_rgb(rgb);
                        [
                            apply_gain_channel(rgb[0], first.weight * g0[0] + sec.weight * g1[0]),
                            apply_gain_channel(rgb[1], first.weight * g0[1] + sec.weight * g1[1]),
                            apply_gain_channel(rgb[2], first.weight * g0[2] + sec.weight * g1[2]),
                        ]
                    }
                }
            }
        }
    }
}
