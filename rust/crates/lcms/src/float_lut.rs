//! SIMD log-spaced sampled float curves for packed RGB/RGBA matrix-shaper plans
//! (`#![forbid(unsafe_code)]`).
//!
//! Indexes `f32::to_bits()` directly with `512` intervals per binary exponent
//! (`SHIFT = 14`, packed 8-byte `[lo, delta]` pairs). Because `f32` bits are
//! piecewise-logarithmic:
//! - Relative error is uniform across the entire dynamic range (including dark
//!   shadows in gamma, sRGB, PQ, and HLG curves — no shadow banding).
//! - Runs 8 pixels per iteration via `archmage` + `magetypes` `f32x8` (`v3`
//!   AVX2+FMA3, `neon`, `wasm128`, and `scalar`), with hoisted power-of-two
//!   table masking (zero bounds checks), 8-byte pair gathers deinterleaved via
//!   lane-local shuffles, branchless linear-toe / negative out-of-gamut
//!   evaluation, and a single combined cold-fallback check per 8-pixel chunk.

#![forbid(unsafe_code)]

use archmage::prelude::*;
use magetypes::simd::backends::F32x8Convert;
use magetypes::simd::generic::{f32x8, i32x8};

use crate::gamma::{MATRIX_DET_TOLERANCE, MINUS_INF, PLUS_INF, ToneCurve};
use crate::lut::{Pipeline, StageData};
use crate::types::CpowExt;
use crate::xform::Stride;

/// 512 intervals per binary exponent (`2^(23 - 14) = 512`).
/// Worst-case linear interpolation error on `x^p` (`p <= 3.0`) is
/// `|p(p-1)| / (8 * 512^2) <= 2.86e-6` (~0.7e-6 end-to-end on P3 -> sRGB).
const SHIFT: u32 = 14;
const STEP: u32 = 1 << SHIFT;
const STEP_MASK: u32 = STEP - 1;
const INV_STEP: f32 = 1.0 / STEP as f32;

const LOWEST_DEFAULT: f32 = 1.0 / 16_777_216.0; // 2^-24
const LOWEST_GAMMA_HIGH: f32 = 1.0 / 16_384.0; // 2^-14 (gamma >= 1.5 => x^gamma <= 4.8e-7)
const LOWEST_GAMMA_MID: f32 = 1.0 / 262_144.0; // 2^-18 (1.0 < gamma < 1.5)
const MINUS_INF_F32: f32 = MINUS_INF;
const PLUS_INF_F32: f32 = PLUS_INF;

/// Unified branchless low-region parameters:
/// - When `clamp_high == false` (parametric Types `1`/`-1`/`4`/`-4`):
///   for `x > MINUS_INF_F32 && x < low_cutoff`, evaluates
///   `(if allow_neg { x } else if x > 0.0 { x } else { 0.0 }) * low_slope`.
/// - When `clamp_high == true` (1D `curv` or 3-segment tabulated float curves):
///   `x <= 0.0` clamps to `low_offset` and `x >= end_f32` clamps to `high_val`.
struct TableCurve {
    start: u32,
    start_f32: f32,
    /// Upper bound of the table range. When `inclusive_end` is `true`
    /// (`strict_unit` decode with `max_x = 1.0`), `x <= end_f32` is in-table
    /// and slot `intervals` holds `[f(1.0), 0.0]`, so `in_table | in_low`
    /// enforces `x in [0.0, 1.0]` with zero extra range checks.
    end_f32: f32,
    inclusive_end: bool,
    low_cutoff: f32,
    allow_neg: bool,
    low_slope: f32,
    low_offset: f32,
    clamp_high: bool,
    high_val: f32,
    mask: u32,
    /// Power-of-two length (`mask as usize + 1`): each `u64` stores
    /// `bytemuck::cast::<[f32; 2], u64>([lo, delta])` (native endian, 8-byte
    /// aligned) so 8 lookups take 8 64-bit loads + 2 shuffles instead of 16
    /// scalar float loads.
    pairs: Box<[u64]>,
}

enum CurveImpl {
    Identity,
    Table(TableCurve),
}

enum ChannelCurves {
    Shared(CurveImpl),
    PerChannel([CurveImpl; 3]),
}

impl TableCurve {
    fn from_tone_curve(
        curve: &ToneCurve,
        inverse: bool,
        max_x: f32,
        inclusive_end: bool,
    ) -> Option<CurveImpl> {
        // 1. Stock parametric curves (Types 1, -1, 4, -4).
        if let Some(segment) = curve.stock_parametric_segment() {
            let kind = segment.r#type;
            let params = segment.params;
            let [gamma, a, b, c, d, ..] = params;
            if !(1.0..=3.0).contains(&gamma) {
                return None;
            }
            if matches!(kind, 1 | -1) && (gamma - 1.0).abs() < MATRIX_DET_TOLERANCE {
                return Some(CurveImpl::Identity);
            }
            let (cutoff, allow_neg, low_slope, lowest) = match (inverse, kind) {
                (false, 1) => {
                    let lowest = if gamma >= 1.5 {
                        LOWEST_GAMMA_HIGH
                    } else {
                        LOWEST_GAMMA_MID
                    };
                    (0.0, false, 0.0f32, lowest)
                }
                (true, -1) => (0.0, false, 0.0f32, LOWEST_DEFAULT),
                (false, 4)
                    if (0.5..=2.0).contains(&a)
                        && (0.0..=0.5).contains(&b)
                        && (1.0 / 32.0..=4.0).contains(&c)
                        && (0.0..=0.25).contains(&d) =>
                {
                    (d, true, c as f32, LOWEST_DEFAULT)
                }
                (true, -4)
                    if (0.5..=2.0).contains(&a)
                        && (0.0..=0.5).contains(&b)
                        && (1.0 / 32.0..=4.0).contains(&c)
                        && (0.0..=0.25).contains(&d) =>
                {
                    let cut = (a * d + b).cpow(gamma);
                    (cut, true, (1.0 / c) as f32, LOWEST_DEFAULT)
                }
                _ => return None,
            };

            // Leave any interval crossing a linear/power join to the exact
            // evaluator (ICC curve branches need not meet continuously).
            let first = cutoff.max(f64::from(lowest));
            let mut start = (first as f32).to_bits().next_multiple_of(STEP);
            if f64::from(f32::from_bits(start)) < first {
                start += STEP;
            }
            let start_f32 = f32::from_bits(start);
            let max_bits = max_x.to_bits();
            let inclusive = inclusive_end && (max_bits & STEP_MASK) == 0;
            let (end_bits, end_f32, num_slots) = if inclusive {
                let intervals = max_bits.checked_sub(start)? / STEP;
                (max_bits, max_x, intervals.checked_add(1)?)
            } else {
                let eb = max_bits.next_multiple_of(STEP).checked_add(STEP)?;
                let intervals = eb.checked_sub(start)? / STEP;
                (eb, f32::from_bits(eb), intervals)
            };
            if num_slots == 0 || num_slots > 1 << 16 {
                return None;
            }

            let (low_cutoff, low_slope) = if !inverse && kind == 1 {
                // Gamma > 1.0: linear ramp on [0, start_f32) has error < 3e-7.
                let y_start = curve.eval_float(start_f32);
                (start_f32, y_start / start_f32)
            } else if inverse && kind == -1 {
                // Handle x <= 0.0 branchlessly (x < MIN_POSITIVE covers <= 0.0).
                (f32::MIN_POSITIVE, 0.0)
            } else {
                (cutoff as f32, low_slope)
            };

            let pow2 = num_slots.next_power_of_two();
            let mut pairs = bytemuck::try_zeroed_vec::<u64>(pow2 as usize).ok()?;
            let mut lo = curve.eval_float(start_f32);
            let mut bits = start;
            let fill_intervals = end_bits.checked_sub(start)? / STEP;
            for slot in &mut pairs[..fill_intervals as usize] {
                bits += STEP;
                let hi = curve.eval_float(f32::from_bits(bits));
                *slot = bytemuck::cast::<[f32; 2], u64>([lo, hi - lo]);
                lo = hi;
            }
            if inclusive {
                pairs[fill_intervals as usize] = bytemuck::cast::<[f32; 2], u64>([lo, 0.0]);
            }
            return Some(CurveImpl::Table(Self {
                start,
                start_f32,
                end_f32,
                inclusive_end: inclusive,
                low_cutoff,
                allow_neg,
                low_slope,
                low_offset: 0.0,
                clamp_high: false,
                high_val: 0.0,
                mask: pow2 - 1,
                pairs: pairs.into_boxed_slice(),
            }));
        }

        // 2. Smooth 3-segment tabulated float curves (e.g. PQ/HLG float ICC profiles).
        let is_tabulated = curve.segments.len() == 3
            && curve.segments[0].r#type == 6
            && curve.segments[0].x1 == 0.0
            && curve.segments[1].r#type == 0
            && curve.segments[1].x0 == 0.0
            && curve.segments[1].x1 == 1.0
            && curve.segments[2].r#type == 6
            && curve.segments[2].x0 == 1.0;
        if is_tabulated {
            let start = LOWEST_DEFAULT.to_bits().next_multiple_of(STEP);
            let start_f32 = f32::from_bits(start);
            let one_bits = 1.0_f32.to_bits();
            let end_bits = one_bits + STEP;
            let intervals = end_bits.checked_sub(start)? / STEP;
            let pow2 = intervals.next_power_of_two();
            let mut pairs = bytemuck::try_zeroed_vec::<u64>(pow2 as usize).ok()?;
            let low_val = curve.eval_float(0.0);
            let high_val = curve.eval_float(1.0);
            if !low_val.is_finite() || !high_val.is_finite() {
                return None;
            }
            let mut lo = curve.eval_float(start_f32);
            if !lo.is_finite() {
                return None;
            }
            let mut bits = start;
            for slot in &mut pairs[..intervals as usize] {
                bits += STEP;
                let hi = if bits >= one_bits {
                    high_val
                } else {
                    curve.eval_float(f32::from_bits(bits))
                };
                if !hi.is_finite() {
                    return None;
                }
                *slot = bytemuck::cast::<[f32; 2], u64>([lo, hi - lo]);
                lo = hi;
            }
            return Some(CurveImpl::Table(Self {
                start,
                start_f32,
                end_f32: f32::from_bits(end_bits),
                inclusive_end: false,
                low_cutoff: f32::MIN_POSITIVE,
                allow_neg: false,
                low_slope: 0.0,
                low_offset: low_val,
                clamp_high: true,
                high_val,
                mask: pow2 - 1,
                pairs: pairs.into_boxed_slice(),
            }));
        }

        None
    }

    #[inline(always)]
    fn eval_scalar(&self, raw: &ToneCurve, x: f32) -> f32 {
        let in_table = if self.inclusive_end {
            x >= self.start_f32 && x <= self.end_f32
        } else {
            x >= self.start_f32 && x < self.end_f32
        };
        if in_table {
            let code = x.to_bits().wrapping_sub(self.start);
            let [lo, delta]: [f32; 2] =
                bytemuck::cast(self.pairs[((code >> SHIFT) & self.mask) as usize]);
            let frac = (code & STEP_MASK) as f32 * INV_STEP;
            return delta.mul_add(frac, lo);
        }
        if self.clamp_high {
            if x > MINUS_INF_F32 && x <= 0.0 {
                return self.low_offset;
            }
            if x >= self.end_f32 && x <= PLUS_INF_F32 {
                return self.high_val;
            }
        } else if x > MINUS_INF_F32 && x < self.low_cutoff {
            let xl = if self.allow_neg || x > 0.0 { x } else { 0.0 };
            return xl * self.low_slope;
        }
        raw.eval_float(x)
    }
}

pub(crate) fn curves_identical(a: &ToneCurve, b: &ToneCurve) -> bool {
    if let (Some(sa), Some(sb)) = (a.stock_parametric_segment(), b.stock_parametric_segment()) {
        return sa.r#type == sb.r#type
            && sa.params.map(f64::to_bits) == sb.params.map(f64::to_bits);
    }
    if a.segments.is_empty() && b.segments.is_empty() {
        return a.table16 == b.table16;
    }
    if a.segments.len() == 3 && b.segments.len() == 3 {
        return a.segments.iter().zip(&b.segments).all(|(sa, sb)| {
            sa.r#type == sb.r#type
                && sa.x0.to_bits() == sb.x0.to_bits()
                && sa.x1.to_bits() == sb.x1.to_bits()
                && sa.params.map(f64::to_bits) == sb.params.map(f64::to_bits)
                && match (&sa.sampled_points, &sb.sampled_points) {
                    (None, None) => true,
                    (Some(va), Some(vb)) => {
                        va.len() == vb.len()
                            && va
                                .iter()
                                .zip(vb)
                                .all(|(pa, pb)| pa.to_bits() == pb.to_bits())
                    }
                    _ => false,
                }
        });
    }
    false
}

impl ChannelCurves {
    fn from_curves(
        curves: &[ToneCurve; 3],
        inverse: bool,
        max_x: f32,
        inclusive_end: bool,
    ) -> Option<Self> {
        let c0 = TableCurve::from_tone_curve(&curves[0], inverse, max_x, inclusive_end)?;
        if curves_identical(&curves[0], &curves[1]) && curves_identical(&curves[0], &curves[2]) {
            return Some(Self::Shared(c0));
        }
        let c1 = TableCurve::from_tone_curve(&curves[1], inverse, max_x, inclusive_end)?;
        let c2 = TableCurve::from_tone_curve(&curves[2], inverse, max_x, inclusive_end)?;
        Some(Self::PerChannel([c0, c1, c2]))
    }

    #[inline(always)]
    fn channel(&self, idx: usize) -> &CurveImpl {
        match self {
            Self::Shared(c) => c,
            Self::PerChannel(cs) => &cs[idx],
        }
    }
}

/// Gathers 8 packed `[lo, delta]` pairs as 8 64-bit loads and deinterleaves
/// them into `(lo_v, delta_v)` via two lane-local shuffles (`vshufps` on AVX2,
/// `uzp1`/`uzp2` on NEON).
#[inline(always)]
fn gather_pairs_x8<T: F32x8Convert>(
    token: T,
    pairs: &[u64],
    mask: u32,
    idx: [u32; 8],
) -> (f32x8<T>, f32x8<T>) {
    let q0 = pairs[(idx[0] & mask) as usize];
    let q1 = pairs[(idx[1] & mask) as usize];
    let q2 = pairs[(idx[2] & mask) as usize];
    let q3 = pairs[(idx[3] & mask) as usize];
    let q4 = pairs[(idx[4] & mask) as usize];
    let q5 = pairs[(idx[5] & mask) as usize];
    let q6 = pairs[(idx[6] & mask) as usize];
    let q7 = pairs[(idx[7] & mask) as usize];

    let a_v = f32x8::from_array_t(
        token,
        bytemuck::cast::<[u64; 4], [f32; 8]>([q0, q1, q4, q5]),
    );
    let b_v = f32x8::from_array_t(
        token,
        bytemuck::cast::<[u64; 4], [f32; 8]>([q2, q3, q6, q7]),
    );
    let a = a_v.to_array();
    let b = b_v.to_array();
    let lo_v = f32x8::from_array_t(token, [a[0], a[2], b[0], b[2], a[4], a[6], b[4], b[6]]);
    let d_v = f32x8::from_array_t(token, [a[1], a[3], b[1], b[3], a[5], a[7], b[5], b[7]]);
    (lo_v, d_v)
}

/// Compact pre-splatted SIMD state for a parametric (`!clamp_high`) curve.
#[derive(Clone, Copy)]
struct FastTableState<'a, T: F32x8Convert> {
    start_u32: u32,
    start_i: i32x8<T>,
    start_f: f32x8<T>,
    end_f: f32x8<T>,
    low_cutoff: f32x8<T>,
    allow_neg_mask: f32x8<T>,
    low_slope: f32x8<T>,
    mask: u32,
    pairs: &'a [u64],
}

impl<'a, T: F32x8Convert> FastTableState<'a, T> {
    #[inline(always)]
    fn new(token: T, curve: &'a TableCurve) -> Self {
        let mask = curve.mask;
        let pairs = &curve.pairs[..=(mask as usize)];
        Self {
            start_u32: curve.start,
            start_i: i32x8::splat_t(token, curve.start as i32),
            start_f: f32x8::splat_t(token, curve.start_f32),
            end_f: f32x8::splat_t(token, curve.end_f32),
            low_cutoff: f32x8::splat_t(token, curve.low_cutoff),
            allow_neg_mask: i32x8::splat_t(token, if curve.allow_neg { -1 } else { 0 })
                .bitcast_to_f32(),
            low_slope: f32x8::splat_t(token, curve.low_slope),
            mask,
            pairs,
        }
    }

    /// Strict `[0.0, 1.0]` decode directly from 8 packed pixel floats in
    /// memory: computes table indices in GPRs (zero `vpextrd`) and fuses the
    /// `[0.0, 1.0]` check into `in_table | in_low`.
    #[inline(always)]
    fn eval_strict_unit_from_bits(
        &self,
        token: T,
        bits: [u32; 8],
        zero_v: f32x8<T>,
        step_mask: i32x8<T>,
        inv_step: f32x8<T>,
    ) -> (f32x8<T>, f32x8<T>) {
        let x = f32x8::from_i32_bitcast_t(token, i32x8::from_array_t(token, bytemuck::cast(bits)));
        let in_table = x.simd_ge(self.start_f) & x.simd_le(self.end_f);

        let start = self.start_u32;
        let mask = self.mask;
        let idx = [
            (bits[0].wrapping_sub(start) >> SHIFT) & mask,
            (bits[1].wrapping_sub(start) >> SHIFT) & mask,
            (bits[2].wrapping_sub(start) >> SHIFT) & mask,
            (bits[3].wrapping_sub(start) >> SHIFT) & mask,
            (bits[4].wrapping_sub(start) >> SHIFT) & mask,
            (bits[5].wrapping_sub(start) >> SHIFT) & mask,
            (bits[6].wrapping_sub(start) >> SHIFT) & mask,
            (bits[7].wrapping_sub(start) >> SHIFT) & mask,
        ];
        let code = x.bitcast_to_i32() - self.start_i;
        let frac = (code & step_mask).to_f32() * inv_step;

        let (lo_v, d_v) = gather_pairs_x8(token, self.pairs, mask, idx);
        let lut_val = d_v.mul_add_relaxed(frac, lo_v);

        let in_low = x.simd_ge(zero_v) & x.simd_lt(self.low_cutoff);
        let low_val = x * self.low_slope;
        (f32x8::blend(in_table, lut_val, low_val), in_table | in_low)
    }

    /// Extended-range (`strict_unit_input == false`) decode directly from 8
    /// packed pixel floats in memory.
    #[inline(always)]
    fn eval_ext_from_bits<const ALLOW_NEG: bool>(
        &self,
        token: T,
        bits: [u32; 8],
        zero_v: f32x8<T>,
        minus_inf: f32x8<T>,
        step_mask: i32x8<T>,
        inv_step: f32x8<T>,
    ) -> (f32x8<T>, f32x8<T>) {
        let x = f32x8::from_i32_bitcast_t(token, i32x8::from_array_t(token, bytemuck::cast(bits)));
        let in_table = x.simd_ge(self.start_f) & x.simd_lt(self.end_f);

        let start = self.start_u32;
        let mask = self.mask;
        let idx = [
            (bits[0].wrapping_sub(start) >> SHIFT) & mask,
            (bits[1].wrapping_sub(start) >> SHIFT) & mask,
            (bits[2].wrapping_sub(start) >> SHIFT) & mask,
            (bits[3].wrapping_sub(start) >> SHIFT) & mask,
            (bits[4].wrapping_sub(start) >> SHIFT) & mask,
            (bits[5].wrapping_sub(start) >> SHIFT) & mask,
            (bits[6].wrapping_sub(start) >> SHIFT) & mask,
            (bits[7].wrapping_sub(start) >> SHIFT) & mask,
        ];
        let code = x.bitcast_to_i32() - self.start_i;
        let frac = (code & step_mask).to_f32() * inv_step;

        let (lo_v, d_v) = gather_pairs_x8(token, self.pairs, mask, idx);
        let lut_val = d_v.mul_add_relaxed(frac, lo_v);

        let in_low = x.simd_gt(minus_inf) & x.simd_lt(self.low_cutoff);
        let low_val = if ALLOW_NEG {
            x * self.low_slope
        } else {
            (x & x.simd_gt(zero_v)) * self.low_slope
        };
        (f32x8::blend(in_table, lut_val, low_val), in_table | in_low)
    }

    /// Extended-range parametric evaluation (handles negatives branchlessly;
    /// supports both `ALLOW_NEG == true` [sRGB/Type 4/-4] and `false` [Gamma]).
    #[inline(always)]
    fn eval_x8<const ALLOW_NEG: bool>(
        &self,
        token: T,
        x: f32x8<T>,
        zero_v: f32x8<T>,
        minus_inf: f32x8<T>,
        step_mask: i32x8<T>,
        inv_step: f32x8<T>,
    ) -> (f32x8<T>, f32x8<T>) {
        let in_table = x.simd_ge(self.start_f) & x.simd_lt(self.end_f);

        let code = x.bitcast_to_i32() - self.start_i;
        let idx: [u32; 8] = bytemuck::cast(code.shr_logical::<{ SHIFT as i32 }>().to_array());
        let frac = (code & step_mask).to_f32() * inv_step;

        let (lo_v, d_v) = gather_pairs_x8(token, self.pairs, self.mask, idx);
        let lut_val = d_v.mul_add_relaxed(frac, lo_v);

        let in_low = x.simd_gt(minus_inf) & x.simd_lt(self.low_cutoff);
        let low_val = if ALLOW_NEG {
            x * self.low_slope
        } else {
            (x & x.simd_gt(zero_v)) * self.low_slope
        };
        (f32x8::blend(in_table, lut_val, low_val), in_table | in_low)
    }

    /// Dynamic `allow_neg` variant for the general fallback kernels.
    #[inline(always)]
    fn eval_x8_dyn(
        &self,
        token: T,
        x: f32x8<T>,
        zero_v: f32x8<T>,
        minus_inf: f32x8<T>,
        step_mask: i32x8<T>,
        inv_step: f32x8<T>,
        inclusive_end: bool,
    ) -> (f32x8<T>, f32x8<T>) {
        let in_table = if inclusive_end {
            x.simd_ge(self.start_f) & x.simd_le(self.end_f)
        } else {
            x.simd_ge(self.start_f) & x.simd_lt(self.end_f)
        };

        let code = x.bitcast_to_i32() - self.start_i;
        let idx: [u32; 8] = bytemuck::cast(code.shr_logical::<{ SHIFT as i32 }>().to_array());
        let frac = (code & step_mask).to_f32() * inv_step;

        let (lo_v, d_v) = gather_pairs_x8(token, self.pairs, self.mask, idx);
        let lut_val = d_v.mul_add_relaxed(frac, lo_v);

        let in_low = x.simd_gt(minus_inf) & x.simd_lt(self.low_cutoff);
        let x_low = x & (x.simd_gt(zero_v) | self.allow_neg_mask);
        let low_val = x_low * self.low_slope;
        (f32x8::blend(in_table, lut_val, low_val), in_table | in_low)
    }
}

/// General SIMD state supporting both parametric and clamped-tabulated curves.
#[derive(Clone, Copy)]
struct GeneralTableState<'a, T: F32x8Convert> {
    fast: FastTableState<'a, T>,
    inclusive_end: bool,
    clamp_high: bool,
    low_offset: f32x8<T>,
    high_val: f32x8<T>,
}

impl<'a, T: F32x8Convert> GeneralTableState<'a, T> {
    #[inline(always)]
    fn new(token: T, curve: &'a TableCurve) -> Self {
        Self {
            fast: FastTableState::new(token, curve),
            inclusive_end: curve.inclusive_end,
            clamp_high: curve.clamp_high,
            low_offset: f32x8::splat_t(token, curve.low_offset),
            high_val: f32x8::splat_t(token, curve.high_val),
        }
    }

    /// Fast path for `clamp_high` tabulated curves (e.g. PQ/HLG 4096-point curves):
    /// branchless clamping to `low_offset` (`(MINUS_INF, 0]`) and `high_val`
    /// (`[end_f32, PLUS_INF]`), leaving `±Inf` and `NaN` to exact fallback.
    #[inline(always)]
    fn eval_clamp_x8(
        &self,
        token: T,
        x: f32x8<T>,
        zero_v: f32x8<T>,
        minus_inf: f32x8<T>,
        plus_inf: f32x8<T>,
        step_mask: i32x8<T>,
        inv_step: f32x8<T>,
    ) -> (f32x8<T>, f32x8<T>) {
        let f = &self.fast;
        let in_table = x.simd_ge(f.start_f) & x.simd_lt(f.end_f);

        let code = x.bitcast_to_i32() - f.start_i;
        let idx: [u32; 8] = bytemuck::cast(code.shr_logical::<{ SHIFT as i32 }>().to_array());
        let frac = (code & step_mask).to_f32() * inv_step;

        let (lo_v, d_v) = gather_pairs_x8(token, f.pairs, f.mask, idx);
        let lut_val = d_v.mul_add_relaxed(frac, lo_v);

        let in_low = x.simd_gt(minus_inf) & x.simd_le(zero_v);
        let in_high = x.simd_ge(f.end_f) & x.simd_le(plus_inf);
        let clamp_v = f32x8::blend(in_high, self.high_val, self.low_offset);
        (
            f32x8::blend(in_table, lut_val, clamp_v),
            in_table | in_low | in_high,
        )
    }

    #[inline(always)]
    fn eval_x8(
        &self,
        token: T,
        x: f32x8<T>,
        zero_v: f32x8<T>,
        minus_inf: f32x8<T>,
        plus_inf: f32x8<T>,
        step_mask: i32x8<T>,
        inv_step: f32x8<T>,
    ) -> (f32x8<T>, f32x8<T>) {
        if !self.clamp_high {
            return self.fast.eval_x8_dyn(
                token,
                x,
                zero_v,
                minus_inf,
                step_mask,
                inv_step,
                self.inclusive_end,
            );
        }
        self.eval_clamp_x8(token, x, zero_v, minus_inf, plus_inf, step_mask, inv_step)
    }
}

enum OneCurve<'a, T: F32x8Convert> {
    Identity,
    Table(GeneralTableState<'a, T>),
}

impl<'a, T: F32x8Convert> OneCurve<'a, T> {
    #[inline(always)]
    fn from_impl(token: T, c: &'a CurveImpl) -> Self {
        match c {
            CurveImpl::Identity => Self::Identity,
            CurveImpl::Table(t) => Self::Table(GeneralTableState::new(token, t)),
        }
    }

    #[inline(always)]
    fn eval_x8(
        &self,
        token: T,
        x: f32x8<T>,
        zero_v: f32x8<T>,
        minus_inf: f32x8<T>,
        plus_inf: f32x8<T>,
        step_mask: i32x8<T>,
        inv_step: f32x8<T>,
    ) -> (f32x8<T>, f32x8<T>) {
        match self {
            Self::Identity => (x, i32x8::splat_t(token, -1).bitcast_to_f32()),
            Self::Table(t) => t.eval_x8(token, x, zero_v, minus_inf, plus_inf, step_mask, inv_step),
        }
    }
}

#[inline(always)]
fn eval_curve_scalar(curve: &CurveImpl, raw: &ToneCurve, x: f32) -> f32 {
    match curve {
        CurveImpl::Identity => x,
        CurveImpl::Table(t) => t.eval_scalar(raw, x),
    }
}

// These bounds also limit the required output curve domain for direct RGB16.
pub(crate) struct BoundedMatrix {
    pub rows: [[f64; 3]; 3],
    pub offset: Option<[f64; 3]>,
}

impl BoundedMatrix {
    pub fn new(matrix: &crate::lut::Stage) -> Option<Self> {
        let StageData::Matrix { double, offset } = &matrix.data else {
            return None;
        };
        let (rows, remainder) = double.as_chunks::<3>();
        let matrix_f64: [[f64; 3]; 3] = rows.try_into().ok()?;
        if !remainder.is_empty()
            || matrix_f64
                .iter()
                .any(|row| row.iter().map(|x| x.abs()).sum::<f64>() > 8.0)
            || matrix_f64.as_flattened().iter().any(|x| !x.is_finite())
        {
            return None;
        }
        let offset = if let Some(offset) = offset {
            if offset.iter().any(|x| !(-2.0..=2.0).contains(x)) {
                return None;
            }
            let arr: [f64; 3] = offset.as_slice().try_into().ok()?;
            Some(arr)
        } else {
            None
        };
        Some(Self {
            rows: matrix_f64,
            offset,
        })
    }
}

pub(crate) struct FloatMatrixShaper {
    decode: ChannelCurves,
    encode: ChannelCurves,
    matrix: [[f32; 3]; 3],
    offset: Option<[f32; 3]>,
    /// When `true`, pixels with any input component outside `[0.0, 1.0]` fall
    /// back to exact `pipeline.eval_float_compact` (the documented contract of
    /// `PlanOptions::approximate_float_curves(true)`). When `false`, HDR inputs
    /// up to `256.0` (and negatives) stay on the SIMD log-spaced LUT path.
    strict_unit_input: bool,
}

impl FloatMatrixShaper {
    pub(crate) fn new(pipeline: &Pipeline) -> Option<Box<Self>> {
        Self::build(pipeline, 1.0, 2.0, true)
    }

    /// HDR-extended log-spaced LUT covering `[2^-24, 256.0]` on decode and
    /// `[2^-24, 16384.0]` on encode (covering gamma-encoded HDR inputs up to
    /// `~56.0` after `x^2.4`, plus branchless negatives and exact fallback
    /// beyond the table ceiling). Uses the same power-of-two table size
    /// (`128 KiB` encode / `192 KiB` total for P3 -> sRGB) as `256.0`.
    pub(crate) fn new_hdr(pipeline: &Pipeline) -> Option<Box<Self>> {
        Self::build(pipeline, 256.0, 16384.0, false)
    }

    fn build(
        pipeline: &Pipeline,
        max_decode: f32,
        max_encode: f32,
        strict_unit_input: bool,
    ) -> Option<Box<Self>> {
        let (decode, matrix, encode) = pipeline.float_matrix_shaper()?;
        let bounded = BoundedMatrix::new(matrix)?;
        let offset = bounded.offset.map(|row| row.map(|v| v as f32));
        let matrix = bounded.rows.map(|row| row.map(|v| v as f32));
        Some(Box::new(Self {
            decode: ChannelCurves::from_curves(decode, false, max_decode, strict_unit_input)?,
            encode: ChannelCurves::from_curves(encode, true, max_encode, false)?,
            matrix,
            offset,
            strict_unit_input,
        }))
    }

    #[inline]
    fn eval_scalar_pixel(
        &self,
        pixel: [f32; 4],
        decode_raw: &[ToneCurve; 3],
        encode_raw: &[ToneCurve; 3],
        pipeline: &Pipeline,
    ) -> [f32; 4] {
        let [r, g, b, _] = pixel;
        let use_exact = if self.strict_unit_input {
            ![r, g, b].into_iter().all(|x| (0.0..=1.0).contains(&x))
        } else {
            ![r, g, b]
                .into_iter()
                .all(|x| x.is_finite() && x > MINUS_INF_F32 && x <= 256.0)
        };
        if use_exact {
            let mut output = [0.0; 4];
            pipeline.eval_float_compact(&pixel, &mut output);
            return output;
        }
        let dr = eval_curve_scalar(self.decode.channel(0), &decode_raw[0], r);
        let dg = eval_curve_scalar(self.decode.channel(1), &decode_raw[1], g);
        let db = eval_curve_scalar(self.decode.channel(2), &decode_raw[2], b);
        let mut output = [0.0; 4];
        for (i, [m0, m1, m2]) in self.matrix.into_iter().enumerate() {
            let mut out = dr.mul_add(m0, dg.mul_add(m1, db * m2));
            if let Some(off) = self.offset {
                out += off[i];
            }
            output[i] = eval_curve_scalar(self.encode.channel(i), &encode_raw[i], out);
        }
        output
    }

    pub(crate) fn eval_rows<const CH: usize>(
        &self,
        pipeline: &Pipeline,
        input: &[u8],
        output: &mut [u8],
        ppl: u32,
        lines: u32,
        stride: &Stride,
    ) {
        let Some((decode_raw, _, encode_raw)) = pipeline.float_matrix_shaper() else {
            return;
        };
        // Fast path: shared parametric decode + shared parametric encode, no matrix offset.
        if self.offset.is_none()
            && let (
                ChannelCurves::Shared(CurveImpl::Table(d)),
                ChannelCurves::Shared(CurveImpl::Table(e)),
            ) = (&self.decode, &self.encode)
            && !d.clamp_high
            && !e.clamp_high
        {
            if self.strict_unit_input && d.inclusive_end {
                match CH {
                    3 => attuned!(run_fast_rgb3(
                        self, d, e, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
                        stride
                    )),
                    4 => attuned!(run_fast_rgba4(
                        self, d, e, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
                        stride
                    )),
                    _ => {}
                }
                return;
            }
            if !self.strict_unit_input {
                match CH {
                    3 => attuned!(run_fast_hdr_rgb3(
                        self, d, e, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
                        stride
                    )),
                    4 => attuned!(run_fast_hdr_rgba4(
                        self, d, e, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
                        stride
                    )),
                    _ => {}
                }
                return;
            }
        }
        match CH {
            3 => attuned!(run_general_rgb3(
                self, decode_raw, encode_raw, pipeline, input, output, ppl, lines, stride
            )),
            4 => attuned!(run_general_rgba4(
                self, decode_raw, encode_raw, pipeline, input, output, ppl, lines, stride
            )),
            _ => {}
        }
    }
}

#[cold]
#[inline(never)]
fn run_scalar<const CH: usize>(
    shaper: &FloatMatrixShaper,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    let row_bytes = ppl as usize * CH * 4;
    let mut i = 0usize;
    let mut o = 0usize;
    for _ in 0..lines {
        eval_chunk_fallback::<CH>(
            shaper,
            decode_raw,
            encode_raw,
            pipeline,
            &input[i..i + row_bytes],
            &mut output[o..o + row_bytes],
        );
        i += stride.bytes_per_line_in as usize;
        o += stride.bytes_per_line_out as usize;
    }
}

#[cold]
#[inline(never)]
fn eval_chunk_fallback<const CH: usize>(
    shaper: &FloatMatrixShaper,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    src_c: &[u8],
    dst_c: &mut [u8],
) {
    for (src_px, dst_px) in src_c
        .chunks_exact(CH * 4)
        .zip(dst_c.chunks_exact_mut(CH * 4))
    {
        let (s, _) = src_px.as_chunks::<4>();
        let pixel = [
            f32::from_le_bytes(s[0]),
            f32::from_le_bytes(s[1]),
            f32::from_le_bytes(s[2]),
            0.0,
        ];
        let out = shaper.eval_scalar_pixel(pixel, decode_raw, encode_raw, pipeline);
        let (d, _) = dst_px[..12].as_chunks_mut::<4>();
        d[0] = out[0].to_le_bytes();
        d[1] = out[1].to_le_bytes();
        d[2] = out[2].to_le_bytes();
    }
}

#[inline(always)]
fn load_chan_bits<const CH: usize>(s: &[[u8; 4]], offset: usize) -> [u32; 8] {
    [
        u32::from_le_bytes(s[offset]),
        u32::from_le_bytes(s[CH + offset]),
        u32::from_le_bytes(s[2 * CH + offset]),
        u32::from_le_bytes(s[3 * CH + offset]),
        u32::from_le_bytes(s[4 * CH + offset]),
        u32::from_le_bytes(s[5 * CH + offset]),
        u32::from_le_bytes(s[6 * CH + offset]),
        u32::from_le_bytes(s[7 * CH + offset]),
    ]
}

/// Pure-SIMD RGB/RGBA load & deinterleave via 3 (or 4) vector loads + in-register shuffles.
#[inline(always)]
fn load_rgb_x8<T: F32x8Convert, const CH: usize>(
    token: T,
    src_c: &[u8],
) -> (f32x8<T>, f32x8<T>, f32x8<T>) {
    if CH == 3 {
        let chunks: [[f32; 8]; 3] = bytemuck::pod_read_unaligned(src_c);
        let v0 = f32x8::load_t(token, &chunks[0]).to_array();
        let v1 = f32x8::load_t(token, &chunks[1]).to_array();
        let v2 = f32x8::load_t(token, &chunks[2]).to_array();
        let r = f32x8::from_array_t(
            token,
            [v0[0], v0[3], v0[6], v1[1], v1[4], v1[7], v2[2], v2[5]],
        );
        let g = f32x8::from_array_t(
            token,
            [v0[1], v0[4], v0[7], v1[2], v1[5], v2[0], v2[3], v2[6]],
        );
        let b = f32x8::from_array_t(
            token,
            [v0[2], v0[5], v1[0], v1[3], v1[6], v2[1], v2[4], v2[7]],
        );
        (r, g, b)
    } else {
        let chunks: [[f32; 8]; 4] = bytemuck::pod_read_unaligned(src_c);
        let [r, g, b, _] = f32x8::deinterleave_4ch([
            f32x8::load_t(token, &chunks[0]),
            f32x8::load_t(token, &chunks[1]),
            f32x8::load_t(token, &chunks[2]),
            f32x8::load_t(token, &chunks[3]),
        ]);
        (r, g, b)
    }
}

#[inline(always)]
fn store_rgb_x8<T: F32x8Convert, const CH: usize>(
    er_v: f32x8<T>,
    eg_v: f32x8<T>,
    eb_v: f32x8<T>,
    dst_c: &mut [u8],
) {
    let er = er_v.to_array();
    let eg = eg_v.to_array();
    let eb = eb_v.to_array();
    let (d, _) = dst_c.as_chunks_mut::<4>();
    for lane in 0..8 {
        let base = lane * CH;
        d[base] = er[lane].to_le_bytes();
        d[base + 1] = eg[lane].to_le_bytes();
        d[base + 2] = eb[lane].to_le_bytes();
    }
}

/// Dedicated hot kernel for shared parametric decode + shared parametric encode
/// with no matrix offset (covers sRGB, Display P3, AdobeRGB, ProPhoto, Rec.709).
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn eval_fast_strict_kernel<T: F32x8Convert, const CH: usize, const ENC_ALLOW_NEG: bool>(
    token: T,
    shaper: &FloatMatrixShaper,
    dec_curve: &TableCurve,
    enc_curve: &TableCurve,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    if std::any::TypeId::of::<T>() == std::any::TypeId::of::<archmage::ScalarToken>() {
        return run_scalar::<CH>(
            shaper, decode_raw, encode_raw, pipeline, input, output, ppl, lines, stride,
        );
    }
    let dec = FastTableState::new(token, dec_curve);
    let enc = FastTableState::new(token, enc_curve);
    let row_bytes = ppl as usize * CH * 4;
    let m = shaper.matrix;
    let m00 = f32x8::splat_t(token, m[0][0]);
    let m01 = f32x8::splat_t(token, m[0][1]);
    let m02 = f32x8::splat_t(token, m[0][2]);
    let m10 = f32x8::splat_t(token, m[1][0]);
    let m11 = f32x8::splat_t(token, m[1][1]);
    let m12 = f32x8::splat_t(token, m[1][2]);
    let m20 = f32x8::splat_t(token, m[2][0]);
    let m21 = f32x8::splat_t(token, m[2][1]);
    let m22 = f32x8::splat_t(token, m[2][2]);
    let zero_v = f32x8::zero_t(token);
    let minus_inf = f32x8::splat_t(token, MINUS_INF_F32);
    let step_mask = i32x8::splat_t(token, STEP_MASK as i32);
    let inv_step = f32x8::splat_t(token, INV_STEP);

    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let src_row = &input[i..i + row_bytes];
        let dst_row = &mut output[o..o + row_bytes];

        let mut src_chunks = src_row.chunks_exact(CH * 32);
        let mut dst_chunks = dst_row.chunks_exact_mut(CH * 32);

        for (src_c, dst_c) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
            let (s, _) = src_c.as_chunks::<4>();
            let (dr, hr) = dec.eval_strict_unit_from_bits(
                token,
                load_chan_bits::<CH>(s, 0),
                zero_v,
                step_mask,
                inv_step,
            );
            let (dg, hg) = dec.eval_strict_unit_from_bits(
                token,
                load_chan_bits::<CH>(s, 1),
                zero_v,
                step_mask,
                inv_step,
            );
            let mut all_ok = hr & hg;
            let (db, hb) = dec.eval_strict_unit_from_bits(
                token,
                load_chan_bits::<CH>(s, 2),
                zero_v,
                step_mask,
                inv_step,
            );
            all_ok &= hb;

            let mr = dr.mul_add_relaxed(m00, dg.mul_add_relaxed(m01, db * m02));
            let mg = dr.mul_add_relaxed(m10, dg.mul_add_relaxed(m11, db * m12));
            let mb = dr.mul_add_relaxed(m20, dg.mul_add_relaxed(m21, db * m22));

            let (er_v, her) =
                enc.eval_x8::<ENC_ALLOW_NEG>(token, mr, zero_v, minus_inf, step_mask, inv_step);
            all_ok &= her;
            let (eg_v, heg) =
                enc.eval_x8::<ENC_ALLOW_NEG>(token, mg, zero_v, minus_inf, step_mask, inv_step);
            all_ok &= heg;
            let (eb_v, heb) =
                enc.eval_x8::<ENC_ALLOW_NEG>(token, mb, zero_v, minus_inf, step_mask, inv_step);
            all_ok &= heb;

            if !all_ok.bitcast_to_i32().all_true() {
                eval_chunk_fallback::<CH>(shaper, decode_raw, encode_raw, pipeline, src_c, dst_c);
                continue;
            }
            store_rgb_x8::<T, CH>(er_v, eg_v, eb_v, dst_c);
        }

        let src_rem = src_chunks.remainder();
        let dst_rem = dst_chunks.into_remainder();
        if !src_rem.is_empty() {
            eval_chunk_fallback::<CH>(shaper, decode_raw, encode_raw, pipeline, src_rem, dst_rem);
        }
    }
}

/// HDR / extended-range shared parametric kernel (`strict_unit_input == false`).
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn eval_fast_hdr_kernel<
    T: F32x8Convert,
    const CH: usize,
    const DEC_ALLOW_NEG: bool,
    const ENC_ALLOW_NEG: bool,
>(
    token: T,
    shaper: &FloatMatrixShaper,
    dec_curve: &TableCurve,
    enc_curve: &TableCurve,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    if std::any::TypeId::of::<T>() == std::any::TypeId::of::<archmage::ScalarToken>() {
        return run_scalar::<CH>(
            shaper, decode_raw, encode_raw, pipeline, input, output, ppl, lines, stride,
        );
    }
    let dec = FastTableState::new(token, dec_curve);
    let enc = FastTableState::new(token, enc_curve);
    let row_bytes = ppl as usize * CH * 4;
    let m = shaper.matrix;
    let m00 = f32x8::splat_t(token, m[0][0]);
    let m01 = f32x8::splat_t(token, m[0][1]);
    let m02 = f32x8::splat_t(token, m[0][2]);
    let m10 = f32x8::splat_t(token, m[1][0]);
    let m11 = f32x8::splat_t(token, m[1][1]);
    let m12 = f32x8::splat_t(token, m[1][2]);
    let m20 = f32x8::splat_t(token, m[2][0]);
    let m21 = f32x8::splat_t(token, m[2][1]);
    let m22 = f32x8::splat_t(token, m[2][2]);
    let zero_v = f32x8::zero_t(token);
    let minus_inf = f32x8::splat_t(token, MINUS_INF_F32);
    let step_mask = i32x8::splat_t(token, STEP_MASK as i32);
    let inv_step = f32x8::splat_t(token, INV_STEP);

    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let src_row = &input[i..i + row_bytes];
        let dst_row = &mut output[o..o + row_bytes];

        let mut src_chunks = src_row.chunks_exact(CH * 32);
        let mut dst_chunks = dst_row.chunks_exact_mut(CH * 32);

        for (src_c, dst_c) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
            let (s, _) = src_c.as_chunks::<4>();
            let (dr, hr) = dec.eval_ext_from_bits::<DEC_ALLOW_NEG>(
                token,
                load_chan_bits::<CH>(s, 0),
                zero_v,
                minus_inf,
                step_mask,
                inv_step,
            );
            let (dg, hg) = dec.eval_ext_from_bits::<DEC_ALLOW_NEG>(
                token,
                load_chan_bits::<CH>(s, 1),
                zero_v,
                minus_inf,
                step_mask,
                inv_step,
            );
            let mut all_ok = hr & hg;
            let (db, hb) = dec.eval_ext_from_bits::<DEC_ALLOW_NEG>(
                token,
                load_chan_bits::<CH>(s, 2),
                zero_v,
                minus_inf,
                step_mask,
                inv_step,
            );
            all_ok &= hb;

            let mr = dr.mul_add_relaxed(m00, dg.mul_add_relaxed(m01, db * m02));
            let mg = dr.mul_add_relaxed(m10, dg.mul_add_relaxed(m11, db * m12));
            let mb = dr.mul_add_relaxed(m20, dg.mul_add_relaxed(m21, db * m22));

            let (er_v, her) =
                enc.eval_x8::<ENC_ALLOW_NEG>(token, mr, zero_v, minus_inf, step_mask, inv_step);
            all_ok &= her;
            let (eg_v, heg) =
                enc.eval_x8::<ENC_ALLOW_NEG>(token, mg, zero_v, minus_inf, step_mask, inv_step);
            all_ok &= heg;
            let (eb_v, heb) =
                enc.eval_x8::<ENC_ALLOW_NEG>(token, mb, zero_v, minus_inf, step_mask, inv_step);
            all_ok &= heb;

            if !all_ok.bitcast_to_i32().all_true() {
                eval_chunk_fallback::<CH>(shaper, decode_raw, encode_raw, pipeline, src_c, dst_c);
                continue;
            }
            store_rgb_x8::<T, CH>(er_v, eg_v, eb_v, dst_c);
        }

        let src_rem = src_chunks.remainder();
        let dst_rem = dst_chunks.into_remainder();
        if !src_rem.is_empty() {
            eval_chunk_fallback::<CH>(shaper, decode_raw, encode_raw, pipeline, src_rem, dst_rem);
        }
    }
}

/// Fast path for Linear (Identity decode) -> shared parametric encode (e.g.
/// scRGB / ACEScg linear HDR -> sRGB / Display P3), no matrix offset.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn eval_lin_to_table_kernel<T: F32x8Convert, const CH: usize>(
    token: T,
    shaper: &FloatMatrixShaper,
    enc_curve: &TableCurve,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    let enc = FastTableState::new(token, enc_curve);
    let row_bytes = ppl as usize * CH * 4;
    let m = shaper.matrix;
    let m00 = f32x8::splat_t(token, m[0][0]);
    let m01 = f32x8::splat_t(token, m[0][1]);
    let m02 = f32x8::splat_t(token, m[0][2]);
    let m10 = f32x8::splat_t(token, m[1][0]);
    let m11 = f32x8::splat_t(token, m[1][1]);
    let m12 = f32x8::splat_t(token, m[1][2]);
    let m20 = f32x8::splat_t(token, m[2][0]);
    let m21 = f32x8::splat_t(token, m[2][1]);
    let m22 = f32x8::splat_t(token, m[2][2]);
    let zero_v = f32x8::zero_t(token);
    let one_v = f32x8::splat_t(token, 1.0);
    let minus_inf = f32x8::splat_t(token, MINUS_INF_F32);
    let step_mask = i32x8::splat_t(token, STEP_MASK as i32);
    let inv_step = f32x8::splat_t(token, INV_STEP);
    let strict_unit = shaper.strict_unit_input;

    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let src_row = &input[i..i + row_bytes];
        let dst_row = &mut output[o..o + row_bytes];

        let mut src_chunks = src_row.chunks_exact(CH * 32);
        let mut dst_chunks = dst_row.chunks_exact_mut(CH * 32);

        for (src_c, dst_c) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
            let (dr, dg, db) = load_rgb_x8::<T, CH>(token, src_c);
            let mut all_ok = if strict_unit {
                dr.simd_ge(zero_v)
                    & dr.simd_le(one_v)
                    & dg.simd_ge(zero_v)
                    & dg.simd_le(one_v)
                    & db.simd_ge(zero_v)
                    & db.simd_le(one_v)
            } else {
                i32x8::splat_t(token, -1).bitcast_to_f32()
            };

            let mr = dr.mul_add_relaxed(m00, dg.mul_add_relaxed(m01, db * m02));
            let mg = dr.mul_add_relaxed(m10, dg.mul_add_relaxed(m11, db * m12));
            let mb = dr.mul_add_relaxed(m20, dg.mul_add_relaxed(m21, db * m22));

            let (er_v, her) =
                enc.eval_x8_dyn(token, mr, zero_v, minus_inf, step_mask, inv_step, false);
            all_ok &= her;
            let (eg_v, heg) =
                enc.eval_x8_dyn(token, mg, zero_v, minus_inf, step_mask, inv_step, false);
            all_ok &= heg;
            let (eb_v, heb) =
                enc.eval_x8_dyn(token, mb, zero_v, minus_inf, step_mask, inv_step, false);
            all_ok &= heb;

            if !all_ok.bitcast_to_i32().all_true() {
                eval_chunk_fallback::<CH>(shaper, decode_raw, encode_raw, pipeline, src_c, dst_c);
                continue;
            }
            store_rgb_x8::<T, CH>(er_v, eg_v, eb_v, dst_c);
        }

        let src_rem = src_chunks.remainder();
        let dst_rem = dst_chunks.into_remainder();
        if !src_rem.is_empty() {
            eval_chunk_fallback::<CH>(shaper, decode_raw, encode_raw, pipeline, src_rem, dst_rem);
        }
    }
}

/// Fast path for shared parametric decode -> Linear (Identity encode, e.g.
/// sRGB / Display P3 / AdobeRGB -> Linear scRGB/ACEScg working space), no
/// matrix offset.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn eval_table_to_lin_kernel<T: F32x8Convert, const CH: usize>(
    token: T,
    shaper: &FloatMatrixShaper,
    dec_curve: &TableCurve,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    if std::any::TypeId::of::<T>() == std::any::TypeId::of::<archmage::ScalarToken>() {
        return run_scalar::<CH>(
            shaper, decode_raw, encode_raw, pipeline, input, output, ppl, lines, stride,
        );
    }
    let dec = FastTableState::new(token, dec_curve);
    let row_bytes = ppl as usize * CH * 4;
    let m = shaper.matrix;
    let m00 = f32x8::splat_t(token, m[0][0]);
    let m01 = f32x8::splat_t(token, m[0][1]);
    let m02 = f32x8::splat_t(token, m[0][2]);
    let m10 = f32x8::splat_t(token, m[1][0]);
    let m11 = f32x8::splat_t(token, m[1][1]);
    let m12 = f32x8::splat_t(token, m[1][2]);
    let m20 = f32x8::splat_t(token, m[2][0]);
    let m21 = f32x8::splat_t(token, m[2][1]);
    let m22 = f32x8::splat_t(token, m[2][2]);
    let zero_v = f32x8::zero_t(token);
    let one_v = f32x8::splat_t(token, 1.0);
    let minus_inf = f32x8::splat_t(token, MINUS_INF_F32);
    let step_mask = i32x8::splat_t(token, STEP_MASK as i32);
    let inv_step = f32x8::splat_t(token, INV_STEP);
    let strict_unit = shaper.strict_unit_input;
    let inclusive_end = dec_curve.inclusive_end;

    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let src_row = &input[i..i + row_bytes];
        let dst_row = &mut output[o..o + row_bytes];

        let mut src_chunks = src_row.chunks_exact(CH * 32);
        let mut dst_chunks = dst_row.chunks_exact_mut(CH * 32);

        for (src_c, dst_c) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
            let (r_in, g_in, b_in) = load_rgb_x8::<T, CH>(token, src_c);
            let (dr, hr) = dec.eval_x8_dyn(
                token,
                r_in,
                zero_v,
                minus_inf,
                step_mask,
                inv_step,
                inclusive_end,
            );
            let (dg, hg) = dec.eval_x8_dyn(
                token,
                g_in,
                zero_v,
                minus_inf,
                step_mask,
                inv_step,
                inclusive_end,
            );
            let (db, hb) = dec.eval_x8_dyn(
                token,
                b_in,
                zero_v,
                minus_inf,
                step_mask,
                inv_step,
                inclusive_end,
            );
            let mut all_ok = hr & hg & hb;
            if strict_unit {
                all_ok = all_ok
                    & r_in.simd_ge(zero_v)
                    & r_in.simd_le(one_v)
                    & g_in.simd_ge(zero_v)
                    & g_in.simd_le(one_v)
                    & b_in.simd_ge(zero_v)
                    & b_in.simd_le(one_v);
            }
            if !all_ok.bitcast_to_i32().all_true() {
                eval_chunk_fallback::<CH>(shaper, decode_raw, encode_raw, pipeline, src_c, dst_c);
                continue;
            }
            let mr = dr.mul_add_relaxed(m00, dg.mul_add_relaxed(m01, db * m02));
            let mg = dr.mul_add_relaxed(m10, dg.mul_add_relaxed(m11, db * m12));
            let mb = dr.mul_add_relaxed(m20, dg.mul_add_relaxed(m21, db * m22));
            store_rgb_x8::<T, CH>(mr, mg, mb, dst_c);
        }

        let src_rem = src_chunks.remainder();
        let dst_rem = dst_chunks.into_remainder();
        if !src_rem.is_empty() {
            eval_chunk_fallback::<CH>(shaper, decode_raw, encode_raw, pipeline, src_rem, dst_rem);
        }
    }
}

/// Fast path for shared clamped tabulated curves (e.g. PQ/HLG 4096-point ICC profiles).
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn eval_clamp_tables_kernel<T: F32x8Convert, const CH: usize>(
    token: T,
    shaper: &FloatMatrixShaper,
    dec_curve: &TableCurve,
    enc_curve: &TableCurve,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    let dec = GeneralTableState::new(token, dec_curve);
    let enc = GeneralTableState::new(token, enc_curve);
    let row_bytes = ppl as usize * CH * 4;
    let m = shaper.matrix;
    let m00 = f32x8::splat_t(token, m[0][0]);
    let m01 = f32x8::splat_t(token, m[0][1]);
    let m02 = f32x8::splat_t(token, m[0][2]);
    let m10 = f32x8::splat_t(token, m[1][0]);
    let m11 = f32x8::splat_t(token, m[1][1]);
    let m12 = f32x8::splat_t(token, m[1][2]);
    let m20 = f32x8::splat_t(token, m[2][0]);
    let m21 = f32x8::splat_t(token, m[2][1]);
    let m22 = f32x8::splat_t(token, m[2][2]);
    let zero_v = f32x8::zero_t(token);
    let one_v = f32x8::splat_t(token, 1.0);
    let minus_inf = f32x8::splat_t(token, MINUS_INF_F32);
    let plus_inf = f32x8::splat_t(token, PLUS_INF_F32);
    let step_mask = i32x8::splat_t(token, STEP_MASK as i32);
    let inv_step = f32x8::splat_t(token, INV_STEP);
    let strict_unit = shaper.strict_unit_input;

    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let src_row = &input[i..i + row_bytes];
        let dst_row = &mut output[o..o + row_bytes];

        let mut src_chunks = src_row.chunks_exact(CH * 32);
        let mut dst_chunks = dst_row.chunks_exact_mut(CH * 32);

        for (src_c, dst_c) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
            let (r_in, g_in, b_in) = load_rgb_x8::<T, CH>(token, src_c);
            let mut all_ok = if strict_unit {
                r_in.simd_ge(zero_v)
                    & r_in.simd_le(one_v)
                    & g_in.simd_ge(zero_v)
                    & g_in.simd_le(one_v)
                    & b_in.simd_ge(zero_v)
                    & b_in.simd_le(one_v)
            } else {
                i32x8::splat_t(token, -1).bitcast_to_f32()
            };

            let (dr, hr) = dec.eval_clamp_x8(
                token, r_in, zero_v, minus_inf, plus_inf, step_mask, inv_step,
            );
            let (dg, hg) = dec.eval_clamp_x8(
                token, g_in, zero_v, minus_inf, plus_inf, step_mask, inv_step,
            );
            let (db, hb) = dec.eval_clamp_x8(
                token, b_in, zero_v, minus_inf, plus_inf, step_mask, inv_step,
            );
            all_ok = all_ok & hr & hg & hb;

            let mr = dr.mul_add_relaxed(m00, dg.mul_add_relaxed(m01, db * m02));
            let mg = dr.mul_add_relaxed(m10, dg.mul_add_relaxed(m11, db * m12));
            let mb = dr.mul_add_relaxed(m20, dg.mul_add_relaxed(m21, db * m22));

            let (er_v, her) =
                enc.eval_clamp_x8(token, mr, zero_v, minus_inf, plus_inf, step_mask, inv_step);
            let (eg_v, heg) =
                enc.eval_clamp_x8(token, mg, zero_v, minus_inf, plus_inf, step_mask, inv_step);
            let (eb_v, heb) =
                enc.eval_clamp_x8(token, mb, zero_v, minus_inf, plus_inf, step_mask, inv_step);
            all_ok = all_ok & her & heg & heb;

            if !all_ok.bitcast_to_i32().all_true() {
                eval_chunk_fallback::<CH>(shaper, decode_raw, encode_raw, pipeline, src_c, dst_c);
                continue;
            }
            store_rgb_x8::<T, CH>(er_v, eg_v, eb_v, dst_c);
        }

        let src_rem = src_chunks.remainder();
        let dst_rem = dst_chunks.into_remainder();
        if !src_rem.is_empty() {
            eval_chunk_fallback::<CH>(shaper, decode_raw, encode_raw, pipeline, src_rem, dst_rem);
        }
    }
}

/// General SIMD kernel for Identity, tabulated (`clamp_high`), matrix offset,
/// or per-channel curves.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn eval_general_kernel<T: F32x8Convert, const CH: usize>(
    token: T,
    shaper: &FloatMatrixShaper,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    let dec = [
        OneCurve::from_impl(token, shaper.decode.channel(0)),
        OneCurve::from_impl(token, shaper.decode.channel(1)),
        OneCurve::from_impl(token, shaper.decode.channel(2)),
    ];
    let enc = [
        OneCurve::from_impl(token, shaper.encode.channel(0)),
        OneCurve::from_impl(token, shaper.encode.channel(1)),
        OneCurve::from_impl(token, shaper.encode.channel(2)),
    ];
    let row_bytes = ppl as usize * CH * 4;
    let m = shaper.matrix;
    let m00 = f32x8::splat_t(token, m[0][0]);
    let m01 = f32x8::splat_t(token, m[0][1]);
    let m02 = f32x8::splat_t(token, m[0][2]);
    let m10 = f32x8::splat_t(token, m[1][0]);
    let m11 = f32x8::splat_t(token, m[1][1]);
    let m12 = f32x8::splat_t(token, m[1][2]);
    let m20 = f32x8::splat_t(token, m[2][0]);
    let m21 = f32x8::splat_t(token, m[2][1]);
    let m22 = f32x8::splat_t(token, m[2][2]);
    let off = shaper.offset.map(|o| {
        [
            f32x8::splat_t(token, o[0]),
            f32x8::splat_t(token, o[1]),
            f32x8::splat_t(token, o[2]),
        ]
    });
    let zero_v = f32x8::zero_t(token);
    let one_v = f32x8::splat_t(token, 1.0);
    let minus_inf = f32x8::splat_t(token, MINUS_INF_F32);
    let plus_inf = f32x8::splat_t(token, PLUS_INF_F32);
    let step_mask = i32x8::splat_t(token, STEP_MASK as i32);
    let inv_step = f32x8::splat_t(token, INV_STEP);
    let strict_unit = shaper.strict_unit_input;

    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let src_row = &input[i..i + row_bytes];
        let dst_row = &mut output[o..o + row_bytes];

        let mut src_chunks = src_row.chunks_exact(CH * 32);
        let mut dst_chunks = dst_row.chunks_exact_mut(CH * 32);

        for (src_c, dst_c) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
            let (r_in, g_in, b_in) = load_rgb_x8::<T, CH>(token, src_c);

            let (dr, hr) = dec[0].eval_x8(
                token, r_in, zero_v, minus_inf, plus_inf, step_mask, inv_step,
            );
            let mut all_ok = hr;
            if strict_unit {
                all_ok = all_ok & r_in.simd_ge(zero_v) & r_in.simd_le(one_v);
            }
            let (dg, hg) = dec[1].eval_x8(
                token, g_in, zero_v, minus_inf, plus_inf, step_mask, inv_step,
            );
            all_ok &= hg;
            if strict_unit {
                all_ok = all_ok & g_in.simd_ge(zero_v) & g_in.simd_le(one_v);
            }
            let (db, hb) = dec[2].eval_x8(
                token, b_in, zero_v, minus_inf, plus_inf, step_mask, inv_step,
            );
            all_ok &= hb;
            if strict_unit {
                all_ok = all_ok & b_in.simd_ge(zero_v) & b_in.simd_le(one_v);
            }

            let mut mr = dr.mul_add_relaxed(m00, dg.mul_add_relaxed(m01, db * m02));
            let mut mg = dr.mul_add_relaxed(m10, dg.mul_add_relaxed(m11, db * m12));
            let mut mb = dr.mul_add_relaxed(m20, dg.mul_add_relaxed(m21, db * m22));
            if let Some([o0, o1, o2]) = off {
                mr += o0;
                mg += o1;
                mb += o2;
            }

            let (er_v, her) =
                enc[0].eval_x8(token, mr, zero_v, minus_inf, plus_inf, step_mask, inv_step);
            all_ok &= her;
            let (eg_v, heg) =
                enc[1].eval_x8(token, mg, zero_v, minus_inf, plus_inf, step_mask, inv_step);
            all_ok &= heg;
            let (eb_v, heb) =
                enc[2].eval_x8(token, mb, zero_v, minus_inf, plus_inf, step_mask, inv_step);
            all_ok &= heb;

            if !all_ok.bitcast_to_i32().all_true() {
                eval_chunk_fallback::<CH>(shaper, decode_raw, encode_raw, pipeline, src_c, dst_c);
                continue;
            }
            store_rgb_x8::<T, CH>(er_v, eg_v, eb_v, dst_c);
        }

        let src_rem = src_chunks.remainder();
        let dst_rem = dst_chunks.into_remainder();
        if !src_rem.is_empty() {
            eval_chunk_fallback::<CH>(shaper, decode_raw, encode_raw, pipeline, src_rem, dst_rem);
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[attune(_v3_t, _neon_t, _wasm128_t, _scalar_t)]
fn run_fast_rgb3(
    token: Token,
    shaper: &FloatMatrixShaper,
    dec: &TableCurve,
    enc: &TableCurve,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    if enc.allow_neg {
        eval_fast_strict_kernel::<_, 3, true>(
            token, shaper, dec, enc, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
            stride,
        );
    } else {
        eval_fast_strict_kernel::<_, 3, false>(
            token, shaper, dec, enc, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
            stride,
        );
    }
}

#[allow(clippy::too_many_arguments)]
#[attune(_v3_t, _neon_t, _wasm128_t, _scalar_t)]
fn run_fast_rgba4(
    token: Token,
    shaper: &FloatMatrixShaper,
    dec: &TableCurve,
    enc: &TableCurve,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    if enc.allow_neg {
        eval_fast_strict_kernel::<_, 4, true>(
            token, shaper, dec, enc, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
            stride,
        );
    } else {
        eval_fast_strict_kernel::<_, 4, false>(
            token, shaper, dec, enc, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
            stride,
        );
    }
}

#[allow(clippy::too_many_arguments)]
#[attune(_v3_t, _neon_t, _wasm128_t, _scalar_t)]
fn run_fast_hdr_rgb3(
    token: Token,
    shaper: &FloatMatrixShaper,
    dec: &TableCurve,
    enc: &TableCurve,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    match (dec.allow_neg, enc.allow_neg) {
        (true, true) => eval_fast_hdr_kernel::<_, 3, true, true>(
            token, shaper, dec, enc, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
            stride,
        ),
        (false, true) => eval_fast_hdr_kernel::<_, 3, false, true>(
            token, shaper, dec, enc, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
            stride,
        ),
        (true, false) => eval_fast_hdr_kernel::<_, 3, true, false>(
            token, shaper, dec, enc, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
            stride,
        ),
        (false, false) => eval_fast_hdr_kernel::<_, 3, false, false>(
            token, shaper, dec, enc, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
            stride,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
#[attune(_v3_t, _neon_t, _wasm128_t, _scalar_t)]
fn run_fast_hdr_rgba4(
    token: Token,
    shaper: &FloatMatrixShaper,
    dec: &TableCurve,
    enc: &TableCurve,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    match (dec.allow_neg, enc.allow_neg) {
        (true, true) => eval_fast_hdr_kernel::<_, 4, true, true>(
            token, shaper, dec, enc, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
            stride,
        ),
        (false, true) => eval_fast_hdr_kernel::<_, 4, false, true>(
            token, shaper, dec, enc, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
            stride,
        ),
        (true, false) => eval_fast_hdr_kernel::<_, 4, true, false>(
            token, shaper, dec, enc, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
            stride,
        ),
        (false, false) => eval_fast_hdr_kernel::<_, 4, false, false>(
            token, shaper, dec, enc, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
            stride,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn eval_general_dispatch<T: F32x8Convert, const CH: usize>(
    token: T,
    shaper: &FloatMatrixShaper,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    if std::any::TypeId::of::<T>() == std::any::TypeId::of::<archmage::ScalarToken>() {
        return run_scalar::<CH>(
            shaper, decode_raw, encode_raw, pipeline, input, output, ppl, lines, stride,
        );
    }
    if shaper.offset.is_none() {
        match (&shaper.decode, &shaper.encode) {
            (
                ChannelCurves::Shared(CurveImpl::Identity),
                ChannelCurves::Shared(CurveImpl::Table(e)),
            ) if !e.clamp_high => {
                eval_lin_to_table_kernel::<_, CH>(
                    token, shaper, e, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
                    stride,
                );
                return;
            }
            (
                ChannelCurves::Shared(CurveImpl::Table(d)),
                ChannelCurves::Shared(CurveImpl::Identity),
            ) if !d.clamp_high => {
                eval_table_to_lin_kernel::<_, CH>(
                    token, shaper, d, decode_raw, encode_raw, pipeline, input, output, ppl, lines,
                    stride,
                );
                return;
            }
            (
                ChannelCurves::Shared(CurveImpl::Table(d)),
                ChannelCurves::Shared(CurveImpl::Table(e)),
            ) if d.clamp_high && e.clamp_high => {
                eval_clamp_tables_kernel::<_, CH>(
                    token, shaper, d, e, decode_raw, encode_raw, pipeline, input, output, ppl,
                    lines, stride,
                );
                return;
            }
            _ => {}
        }
    }
    eval_general_kernel::<_, CH>(
        token, shaper, decode_raw, encode_raw, pipeline, input, output, ppl, lines, stride,
    );
}

#[allow(clippy::too_many_arguments)]
#[attune(_v3_t, _neon_t, _wasm128_t, _scalar_t)]
fn run_general_rgb3(
    token: Token,
    shaper: &FloatMatrixShaper,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    eval_general_dispatch::<_, 3>(
        token, shaper, decode_raw, encode_raw, pipeline, input, output, ppl, lines, stride,
    );
}

#[allow(clippy::too_many_arguments)]
#[attune(_v3_t, _neon_t, _wasm128_t, _scalar_t)]
fn run_general_rgba4(
    token: Token,
    shaper: &FloatMatrixShaper,
    decode_raw: &[ToneCurve; 3],
    encode_raw: &[ToneCurve; 3],
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    eval_general_dispatch::<_, 4>(
        token, shaper, decode_raw, encode_raw, pipeline, input, output, ppl, lines, stride,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamma::{build_parametric_tone_curve, build_tabulated_tone_curve_float};
    use crate::lut::{StageLoc, pipeline_alloc, stage_alloc_matrix, stage_alloc_tone_curves};

    fn make_pipe(dec: [&ToneCurve; 3], matrix: &[f64; 9], enc: [&ToneCurve; 3]) -> Pipeline {
        let mut p = pipeline_alloc(None, 3, 3).unwrap();
        assert!(p.insert_stage(
            StageLoc::AtEnd,
            stage_alloc_tone_curves(None, 3, Some(&dec)).unwrap(),
        ));
        assert!(p.insert_stage(
            StageLoc::AtEnd,
            stage_alloc_matrix(None, 3, 3, matrix, None).unwrap(),
        ));
        assert!(p.insert_stage(
            StageLoc::AtEnd,
            stage_alloc_tone_curves(None, 3, Some(&enc)).unwrap(),
        ));
        p
    }

    fn eval_exact_ref<const CH: usize>(pipe: &Pipeline, input: &[f32], ppl: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; input.len()];
        for px in 0..ppl {
            let base = px * CH;
            let mut dst = [0.0f32; 4];
            pipe.eval_float_compact(
                &[input[base], input[base + 1], input[base + 2], 0.0],
                &mut dst,
            );
            out[base] = dst[0];
            out[base + 1] = dst[1];
            out[base + 2] = dst[2];
            if CH == 4 {
                out[base + 3] = input[base + 3];
            }
        }
        out
    }

    #[test]
    fn hdr_scrgb_and_identity_accuracy() {
        let srgb_p = [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045];
        let p3_to_srgb = [
            1.2249401762805588,
            -0.2249401762805588,
            0.0,
            -0.04205695470968816,
            1.0420569547096882,
            0.0,
            -0.01963755459033443,
            -0.07863604555063232,
            1.0982736001409668,
        ];
        // 1. Linear HDR (gamma=1.0 -> Identity) -> sRGB encode across [0..100] + negatives
        let lin = build_parametric_tone_curve(None, 1, &[1.0]).unwrap();
        let inv_srgb = build_parametric_tone_curve(None, -4, &srgb_p).unwrap();
        let pipe = make_pipe(
            [&lin, &lin, &lin],
            &p3_to_srgb,
            [&inv_srgb, &inv_srgb, &inv_srgb],
        );
        let shaper = FloatMatrixShaper::new_hdr(&pipe).unwrap();
        assert!(matches!(
            shaper.decode,
            ChannelCurves::Shared(CurveImpl::Identity)
        ));

        let ppl = 259; // tests 8-lane SIMD + tail
        let mut input = vec![0.0f32; ppl * 3];
        for px in 0..ppl {
            let t = px as f32 / (ppl - 1) as f32;
            input[px * 3] = if px % 5 == 0 { -0.3 * t } else { t * t * 100.0 };
            input[px * 3 + 1] = 10.0_f32.powf(t * 7.0 - 5.0); // 1e-5 .. 100.0
            input[px * 3 + 2] = t * 250.0;
        }
        let exact = eval_exact_ref::<3>(&pipe, &input, ppl);
        let mut got = vec![0.0f32; input.len()];
        let stride = Stride {
            bytes_per_line_in: (ppl * 12) as u32,
            bytes_per_line_out: (ppl * 12) as u32,
            bytes_per_plane_in: 0,
            bytes_per_plane_out: 0,
        };
        shaper.eval_rows::<3>(
            &pipe,
            bytemuck::cast_slice(&input),
            bytemuck::cast_slice_mut(&mut got),
            ppl as u32,
            1,
            &stride,
        );
        let mut max_rel = 0.0f64;
        for (&a, &b) in got.iter().zip(&exact) {
            let denom = f64::from(b.abs()).max(1.0);
            let rel = (f64::from(a) - f64::from(b)).abs() / denom;
            max_rel = max_rel.max(rel);
        }
        assert!(
            max_rel <= 2e-6,
            "HDR scRGB max relative error {max_rel:.3e} > 2e-6"
        );
    }

    #[test]
    fn pq_hdr_shadow_smoothness() {
        // 4096-entry ST 2084 PQ EOTF -> OETF through Rec.2020 -> P3 matrix
        const M1: f64 = 0.1593017578125;
        const M2: f64 = 78.84375;
        const C1: f64 = 0.8359375;
        const C2: f64 = 18.8515625;
        const C3: f64 = 18.6875;
        let pq_eotf = |v: f64| -> f64 {
            let vp = v.clamp(0.0, 1.0).powf(1.0 / M2);
            let num = (vp - C1).max(0.0);
            let den = C2 - C3 * vp;
            (num / den).powf(1.0 / M1)
        };
        let pq_oetf = |y: f64| -> f64 {
            let ym = y.clamp(0.0, 1.0).powf(M1);
            ((C1 + C2 * ym) / (1.0 + C3 * ym)).powf(M2)
        };
        let eotf_tab: Vec<f32> = (0..4096)
            .map(|i| pq_eotf(i as f64 / 4095.0) as f32)
            .collect();
        let oetf_tab: Vec<f32> = (0..4096)
            .map(|i| pq_oetf(i as f64 / 4095.0) as f32)
            .collect();
        let dec = build_tabulated_tone_curve_float(None, &eotf_tab).unwrap();
        let enc = build_tabulated_tone_curve_float(None, &oetf_tab).unwrap();
        let mat = [
            1.34357825,
            -0.28217967,
            -0.06139858,
            -0.06529745,
            1.07578792,
            -0.01049046,
            0.00282179,
            -0.01959849,
            1.01677671,
        ];
        let pipe = make_pipe([&dec, &dec, &dec], &mat, [&enc, &enc, &enc]);
        let shaper = FloatMatrixShaper::new(&pipe).unwrap();
        assert!(matches!(shaper.decode, ChannelCurves::Shared(_)));
        assert!(matches!(shaper.encode, ChannelCurves::Shared(_)));

        let ppl = 513;
        let mut input = vec![0.0f32; ppl * 3];
        for px in 0..ppl {
            let t = px as f32 / (ppl - 1) as f32;
            input[px * 3] = t * 0.5;
            input[px * 3 + 1] = t;
            input[px * 3 + 2] = t * t;
        }
        let exact = eval_exact_ref::<3>(&pipe, &input, ppl);
        let mut got = vec![0.0f32; input.len()];
        let stride = Stride {
            bytes_per_line_in: (ppl * 12) as u32,
            bytes_per_line_out: (ppl * 12) as u32,
            bytes_per_plane_in: 0,
            bytes_per_plane_out: 0,
        };
        shaper.eval_rows::<3>(
            &pipe,
            bytemuck::cast_slice(&input),
            bytemuck::cast_slice_mut(&mut got),
            ppl as u32,
            1,
            &stride,
        );
        let mut max_err = 0.0f64;
        for (&a, &b) in got.iter().zip(&exact) {
            max_err = max_err.max((f64::from(a) - f64::from(b)).abs());
        }
        assert!(
            max_err <= 2e-5,
            "PQ HDR tabulated max error {max_err:.3e} > 2e-5"
        );
    }

    #[test]
    fn per_channel_distinct_curves_accuracy() {
        let srgb_p = [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045];
        let g22 = build_parametric_tone_curve(None, 1, &[2.2]).unwrap();
        let g18 = build_parametric_tone_curve(None, 1, &[1.8]).unwrap();
        let t4 = build_parametric_tone_curve(None, 4, &srgb_p).unwrap();
        let tm4 = build_parametric_tone_curve(None, -4, &srgb_p).unwrap();
        let ig22 = build_parametric_tone_curve(None, -1, &[2.2]).unwrap();
        let lin = build_parametric_tone_curve(None, 1, &[1.0]).unwrap();
        let id = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let pipe = make_pipe([&g22, &t4, &g18], &id, [&tm4, &ig22, &lin]);
        let shaper = FloatMatrixShaper::new(&pipe).unwrap();
        assert!(matches!(shaper.decode, ChannelCurves::PerChannel(_)));
        assert!(matches!(shaper.encode, ChannelCurves::PerChannel(_)));

        let ppl = 257;
        let mut input = vec![0.0f32; ppl * 4];
        for px in 0..ppl {
            let t = px as f32 / (ppl - 1) as f32;
            input[px * 4] = t;
            input[px * 4 + 1] = 1.0 - t;
            input[px * 4 + 2] = t * t;
            input[px * 4 + 3] = 0.75; // alpha must be preserved
        }
        let exact = eval_exact_ref::<4>(&pipe, &input, ppl);
        let mut got = input.clone();
        let stride = Stride {
            bytes_per_line_in: (ppl * 16) as u32,
            bytes_per_line_out: (ppl * 16) as u32,
            bytes_per_plane_in: 0,
            bytes_per_plane_out: 0,
        };
        shaper.eval_rows::<4>(
            &pipe,
            bytemuck::cast_slice(&input),
            bytemuck::cast_slice_mut(&mut got),
            ppl as u32,
            1,
            &stride,
        );
        for px in 0..ppl {
            assert_eq!(got[px * 4 + 3].to_bits(), input[px * 4 + 3].to_bits());
            for c in 0..3 {
                let err = (got[px * 4 + c] - exact[px * 4 + c]).abs();
                assert!(
                    err <= 4e-6,
                    "px={px} c={c}: got={} exact={} err={err}",
                    got[px * 4 + c],
                    exact[px * 4 + c]
                );
            }
        }
    }
}
