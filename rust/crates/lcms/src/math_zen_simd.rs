//! Row-wise 4-lane SIMD evaluator for exact float matrix-shaper transforms
//! under `math-zen` (`#![forbid(unsafe_code)]`).
//!
//! Uses non-FMA `f64x4` arithmetic via `archmage` + `magetypes` (`v3` AVX2,
//! `neon`, `wasm128`) with identical operation order and split rounding to
//! scalar [`crate::math_zen::pow`], [`crate::gamma::default_eval_parametric_fn`],
//! and 3×3 matrix evaluation, producing bit-identical `f32` pixels on every
//! architecture.

#![forbid(unsafe_code)]

use archmage::prelude::*;
use magetypes::simd::backends::I64x4Bitcast;
use magetypes::simd::generic::{f64x4, i64x4};

use crate::gamma::{MATRIX_DET_TOLERANCE, MINUS_INF, PLUS_INF, ToneCurve};
use crate::lut::{Pipeline, StageData};
use crate::math_zen::{POW_LOG_OFF, pow, pow_exp_inline, top12};
use crate::math_zen_tables::{
    EXP_INVLN2N, EXP_NEGLN2HIN, EXP_NEGLN2LON, EXP_POLY, EXP_SHIFT, EXP_TAB, POW_LOG_LN2HI,
    POW_LOG_LN2LO, POW_LOG_POLY, POW_LOG_TAB,
};
use crate::xform::Stride;

const EXP_MIN_FAST: f64 = f64::from_bits(0x3c90_0000_0000_0000); // 2^-54
const EXP_MAX_FAST: f64 = 512.0; // 0x4080_0000_0000_0000
const DUMMY_BASE: f64 = 0.5;
const PARAM_BOUND: f64 = 1e100;

#[derive(Clone, Copy)]
struct PowExp {
    y: f64,
    yhi: f64,
    ylo: f64,
}

impl PowExp {
    fn new(y: f64) -> Option<Self> {
        let topy = top12(y) & 0x7ff;
        // Normal finite exponent in Arm optimized-routines fast range [2^-65, 2^63).
        if topy.wrapping_sub(0x3be) >= 0x43e - 0x3be {
            return None;
        }
        let iy = y.to_bits();
        let yhi = f64::from_bits(iy & (!0u64 << 27));
        let ylo = y - yhi;
        Some(Self { y, yhi, ylo })
    }
}

#[derive(Clone, Copy)]
enum FastCurve {
    /// Type 1 (`y = gamma`) and Type -1 (`y = 1/gamma`).
    Gamma { exp: PowExp, neg_is_identity: bool },
    /// Type 4 (IEC 61966-2.1 / sRGB / Display P3):
    /// `r >= d => { e = a*r + b; if e > 0 { e^gamma } else { 0 } }`, else `r * c`.
    Type4 {
        exp: PowExp,
        a: f64,
        b: f64,
        c: f64,
        d: f64,
    },
    /// Type -4 (inverse IEC 61966-2.1 / sRGB / Display P3):
    /// `r >= cutoff => (r^(1/gamma) - b) / a`, else `r / c`.
    InvType4 {
        exp: PowExp,
        a: f64,
        b: f64,
        c: f64,
        cutoff: f64,
    },
}

impl FastCurve {
    fn from_tone_curve(curve: &ToneCurve) -> Option<Self> {
        let seg = curve.stock_parametric_segment()?;
        let p = &seg.params;
        match seg.r#type {
            1 => {
                if !p[0].is_finite() {
                    return None;
                }
                let exp = PowExp::new(p[0])?;
                let neg_is_identity = (p[0] - 1.0).abs() < MATRIX_DET_TOLERANCE;
                Some(Self::Gamma {
                    exp,
                    neg_is_identity,
                })
            }
            -1 => {
                if !p[0].is_finite() || p[0].abs() < MATRIX_DET_TOLERANCE {
                    return None;
                }
                let exp = PowExp::new(1.0 / p[0])?;
                let neg_is_identity = (p[0] - 1.0).abs() < MATRIX_DET_TOLERANCE;
                Some(Self::Gamma {
                    exp,
                    neg_is_identity,
                })
            }
            4 => {
                if !p[..5]
                    .iter()
                    .all(|v| v.is_finite() && v.abs() < PARAM_BOUND)
                {
                    return None;
                }
                let exp = PowExp::new(p[0])?;
                Some(Self::Type4 {
                    exp,
                    a: p[1],
                    b: p[2],
                    c: p[3],
                    d: p[4],
                })
            }
            -4 => {
                if !p[..5]
                    .iter()
                    .all(|v| v.is_finite() && v.abs() < PARAM_BOUND)
                    || p[0].abs() < MATRIX_DET_TOLERANCE
                    || p[1].abs() < MATRIX_DET_TOLERANCE
                    || p[3].abs() < MATRIX_DET_TOLERANCE
                {
                    return None;
                }
                let exp = PowExp::new(1.0 / p[0])?;
                let base = p[1] * p[4] + p[2];
                let cutoff = if base < 0.0 { 0.0 } else { pow(base, p[0]) };
                if !cutoff.is_finite() {
                    return None;
                }
                Some(Self::InvType4 {
                    exp,
                    a: p[1],
                    b: p[2],
                    c: p[3],
                    cutoff,
                })
            }
            _ => None,
        }
    }
}

struct ExactMatrixShaper<'a> {
    decode_curves: &'a [ToneCurve; 3],
    encode_curves: &'a [ToneCurve; 3],
    decode: [FastCurve; 3],
    encode: [FastCurve; 3],
    matrix: [[f64; 3]; 3],
    offset: Option<[f64; 3]>,
}

impl<'a> ExactMatrixShaper<'a> {
    fn from_pipeline(pipeline: &'a Pipeline) -> Option<Self> {
        let (decode_curves, matrix_stage, encode_curves) = pipeline.float_matrix_shaper()?;
        let StageData::Matrix { double, offset } = &matrix_stage.data else {
            return None;
        };
        let (rows, rem) = double.as_chunks::<3>();
        let matrix: [[f64; 3]; 3] = rows.try_into().ok()?;
        if !rem.is_empty() {
            return None;
        }
        let offset = match offset {
            Some(off) => Some(off.as_slice().try_into().ok()?),
            None => None,
        };
        let decode = [
            FastCurve::from_tone_curve(&decode_curves[0])?,
            FastCurve::from_tone_curve(&decode_curves[1])?,
            FastCurve::from_tone_curve(&decode_curves[2])?,
        ];
        let encode = [
            FastCurve::from_tone_curve(&encode_curves[0])?,
            FastCurve::from_tone_curve(&encode_curves[1])?,
            FastCurve::from_tone_curve(&encode_curves[2])?,
        ];
        Some(Self {
            decode_curves,
            encode_curves,
            decode,
            encode,
            matrix,
            offset,
        })
    }
}

#[inline(always)]
fn f64x4_to_i64x4<T: I64x4Bitcast>(token: T, v: f64x4<T>) -> i64x4<T> {
    i64x4::from_repr_t(token, T::bitcast_f64_to_i64(token, v.into_repr()))
}

#[inline(always)]
fn clamp_inf_to_f32<T: I64x4Bitcast>(token: T, out: f64x4<T>) -> [f32; 4] {
    let is_inf = f64x4_to_i64x4(
        token,
        out.abs().simd_eq(f64x4::splat_t(token, f64::INFINITY)),
    );
    let arr = out.to_array();
    if is_inf.any_true() {
        arr.map(|v| {
            if v.is_infinite() {
                if v > 0.0 { PLUS_INF } else { MINUS_INF }
            } else {
                v as f32
            }
        })
    } else {
        arr.map(|v| v as f32)
    }
}

#[cold]
#[inline(never)]
fn pow_scalar_fallback_x4(x: [f64; 4], y: f64) -> [f64; 4] {
    x.map(|v| pow(v, y))
}

#[cold]
#[inline(never)]
fn pow_exp_fallback_x4(ehi: [f64; 4], elo: [f64; 4]) -> [f64; 4] {
    [
        pow_exp_inline(ehi[0], elo[0], 0),
        pow_exp_inline(ehi[1], elo[1], 0),
        pow_exp_inline(ehi[2], elo[2], 0),
        pow_exp_inline(ehi[3], elo[3], 0),
    ]
}

/// 4-lane non-FMA `pow(x, exp.y)`, bit-identical to [`crate::math_zen::pow`].
#[inline(always)]
fn pow_x4_generic<T: I64x4Bitcast>(token: T, x: f64x4<T>, exp: PowExp) -> f64x4<T> {
    let pos_norm = f64x4_to_i64x4(token, x.simd_ge(f64x4::splat_t(token, f64::MIN_POSITIVE)))
        & f64x4_to_i64x4(token, x.simd_le(f64x4::splat_t(token, f64::MAX)));
    if !pos_norm.all_true() {
        return f64x4::from_array_t(token, pow_scalar_fallback_x4(x.to_array(), exp.y));
    }

    let ix_v = f64x4_to_i64x4(token, x);
    let tmp_v = ix_v - i64x4::splat_t(token, POW_LOG_OFF as i64);
    let tmp_arr = tmp_v.to_array();
    let iz_v = ix_v - (tmp_v & i64x4::splat_t(token, (0xfffu64 << 52) as i64));
    let z_v = iz_v.bitcast_to_f64();

    let mut kd_arr = [0.0f64; 4];
    let mut invc_arr = [0.0f64; 4];
    let mut logc_arr = [0.0f64; 4];
    let mut logctail_arr = [0.0f64; 4];
    for lane in 0..4 {
        let t = tmp_arr[lane];
        let idx = (((t as u64) >> (52 - 7)) & 127) as usize;
        kd_arr[lane] = (t >> 52) as f64;
        let e = POW_LOG_TAB[idx];
        invc_arr[lane] = e.invc;
        logc_arr[lane] = e.logc;
        logctail_arr[lane] = e.logctail;
    }
    let kd_v = f64x4::from_array_t(token, kd_arr);
    let invc_v = f64x4::from_array_t(token, invc_arr);
    let logc_v = f64x4::from_array_t(token, logc_arr);
    let logctail_v = f64x4::from_array_t(token, logctail_arr);

    let zhi_v = ((iz_v + i64x4::splat_t(token, (1u64 << 31) as i64))
        & i64x4::splat_t(token, (!0u64 << 32) as i64))
    .bitcast_to_f64();
    let zlo_v = z_v - zhi_v;
    let rhi_v = zhi_v * invc_v - f64x4::splat_t(token, 1.0);
    let rlo_v = zlo_v * invc_v;
    let r_v = rhi_v + rlo_v;

    let t1_v = kd_v * f64x4::splat_t(token, POW_LOG_LN2HI) + logc_v;
    let t2_v = t1_v + r_v;
    let lo1_v = kd_v * f64x4::splat_t(token, POW_LOG_LN2LO) + logctail_v;
    let lo2_v = (t1_v - t2_v) + r_v;

    let a0 = f64x4::splat_t(token, POW_LOG_POLY[0]);
    let ar_v = a0 * r_v;
    let ar2_v = r_v * ar_v;
    let ar3_v = r_v * ar2_v;

    let arhi_v = a0 * rhi_v;
    let arhi2_v = rhi_v * arhi_v;
    let hi_v = t2_v + arhi2_v;
    let lo3_v = rlo_v * (ar_v + arhi_v);
    let lo4_v = (t2_v - hi_v) + arhi2_v;

    let p_v = ar3_v
        * ((f64x4::splat_t(token, POW_LOG_POLY[1]) + r_v * f64x4::splat_t(token, POW_LOG_POLY[2]))
            + ar2_v
                * ((f64x4::splat_t(token, POW_LOG_POLY[3])
                    + r_v * f64x4::splat_t(token, POW_LOG_POLY[4]))
                    + ar2_v
                        * (f64x4::splat_t(token, POW_LOG_POLY[5])
                            + r_v * f64x4::splat_t(token, POW_LOG_POLY[6]))));
    let lo_v = (((lo1_v + lo2_v) + lo3_v) + lo4_v) + p_v;
    let ly_v = hi_v + lo_v;
    let ltail_v = (hi_v - ly_v) + lo_v;

    let lhi_v = (f64x4_to_i64x4(token, ly_v) & i64x4::splat_t(token, (!0u64 << 27) as i64))
        .bitcast_to_f64();
    let llo_v = (ly_v - lhi_v) + ltail_v;
    let ehi_v = f64x4::splat_t(token, exp.yhi) * lhi_v;
    let elo_v = f64x4::splat_t(token, exp.ylo) * lhi_v + f64x4::splat_t(token, exp.y) * llo_v;

    let ehi_abs = ehi_v.abs();
    let exp_in_range = f64x4_to_i64x4(token, ehi_abs.simd_ge(f64x4::splat_t(token, EXP_MIN_FAST)))
        & f64x4_to_i64x4(token, ehi_abs.simd_lt(f64x4::splat_t(token, EXP_MAX_FAST)));
    if !exp_in_range.all_true() {
        return f64x4::from_array_t(
            token,
            pow_exp_fallback_x4(ehi_v.to_array(), elo_v.to_array()),
        );
    }

    let ez_v = f64x4::splat_t(token, EXP_INVLN2N) * ehi_v;
    let shift_v = f64x4::splat_t(token, EXP_SHIFT);
    let ekd_shifted = ez_v + shift_v;
    let ki_arr = f64x4_to_i64x4(token, ekd_shifted).to_array();
    let ekd_v = ekd_shifted - shift_v;
    let er_v = ((ehi_v + ekd_v * f64x4::splat_t(token, EXP_NEGLN2HIN))
        + ekd_v * f64x4::splat_t(token, EXP_NEGLN2LON))
        + elo_v;

    let mut tail_arr = [0.0f64; 4];
    let mut scale_arr = [0.0f64; 4];
    for lane in 0..4 {
        let ki = ki_arr[lane] as u64;
        let idx = 2 * ((ki as usize) & 127);
        let top = ki.wrapping_shl(52 - 7);
        tail_arr[lane] = f64::from_bits(EXP_TAB[idx]);
        scale_arr[lane] = f64::from_bits(EXP_TAB[idx + 1].wrapping_add(top));
    }
    let tail_v = f64x4::from_array_t(token, tail_arr);
    let scale_v = f64x4::from_array_t(token, scale_arr);
    let er2_v = er_v * er_v;
    let tmp_e = ((tail_v + er_v)
        + er2_v * (f64x4::splat_t(token, EXP_POLY[0]) + er_v * f64x4::splat_t(token, EXP_POLY[1])))
        + (er2_v * er2_v)
            * (f64x4::splat_t(token, EXP_POLY[2]) + er_v * f64x4::splat_t(token, EXP_POLY[3]));
    scale_v + scale_v * tmp_e
}

#[inline(always)]
fn eval_curve_x4<T: I64x4Bitcast>(
    token: T,
    curve: FastCurve,
    raw: &ToneCurve,
    x: [f32; 4],
    pow_fn: impl Fn(f64x4<T>, PowExp) -> f64x4<T>,
) -> [f32; 4] {
    if !x.iter().all(|&v| v > MINUS_INF && v <= PLUS_INF) {
        return x.map(|v| raw.eval_float(v));
    }
    let r_v = f64x4::from_array_t(token, x.map(f64::from));
    let out_v = match curve {
        FastCurve::Gamma {
            exp,
            neg_is_identity,
        } => {
            let zero_v = f64x4::zero_t(token);
            let neg = r_v.simd_lt(zero_v);
            let neg_res = if neg_is_identity { r_v } else { zero_v };
            if f64x4_to_i64x4(token, neg).all_true() {
                return neg_res.to_array().map(|v| v as f32);
            }
            let base_v = f64x4::blend(neg, f64x4::splat_t(token, DUMMY_BASE), r_v);
            let p_v = pow_fn(base_v, exp);
            f64x4::blend(neg, neg_res, p_v)
        }
        FastCurve::Type4 { exp, a, b, c, d } => {
            let lin_v = r_v * f64x4::splat_t(token, c);
            let ge_d = r_v.simd_ge(f64x4::splat_t(token, d));
            let ge_d_i = f64x4_to_i64x4(token, ge_d);
            if !ge_d_i.any_true() {
                return lin_v.to_array().map(|v| v as f32);
            }
            let e_v = f64x4::splat_t(token, a) * r_v + f64x4::splat_t(token, b);
            let zero_v = f64x4::zero_t(token);
            let pos_e = e_v.simd_gt(zero_v);
            let use_pow_i = ge_d_i & f64x4_to_i64x4(token, pos_e);
            if !use_pow_i.any_true() {
                let ge_res = zero_v;
                return f64x4::blend(ge_d, ge_res, lin_v)
                    .to_array()
                    .map(|v| v as f32);
            }
            let base_v = f64x4::blend(
                use_pow_i.bitcast_to_f64(),
                e_v,
                f64x4::splat_t(token, DUMMY_BASE),
            );
            let p_v = pow_fn(base_v, exp);
            let ge_res = f64x4::blend(pos_e, p_v, zero_v);
            f64x4::blend(ge_d, ge_res, lin_v)
        }
        FastCurve::InvType4 {
            exp,
            a,
            b,
            c,
            cutoff,
        } => {
            let lin_v = r_v / f64x4::splat_t(token, c);
            let ge_cut = r_v.simd_ge(f64x4::splat_t(token, cutoff));
            if !f64x4_to_i64x4(token, ge_cut).any_true() {
                return lin_v.to_array().map(|v| v as f32);
            }
            let base_v = f64x4::blend(ge_cut, r_v, f64x4::splat_t(token, DUMMY_BASE));
            let p_v = pow_fn(base_v, exp);
            let pow_res = (p_v - f64x4::splat_t(token, b)) / f64x4::splat_t(token, a);
            f64x4::blend(ge_cut, pow_res, lin_v)
        }
    };
    clamp_inf_to_f32(token, out_v)
}

#[inline(always)]
fn eval_rows_generic<T: I64x4Bitcast, const CH: usize>(
    token: T,
    shaper: &ExactMatrixShaper<'_>,
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    pow_fn: impl Fn(f64x4<T>, PowExp) -> f64x4<T>,
) {
    let row_bytes = ppl as usize * CH * 4;
    let m = shaper.matrix;
    let m00 = f64x4::splat_t(token, m[0][0]);
    let m01 = f64x4::splat_t(token, m[0][1]);
    let m02 = f64x4::splat_t(token, m[0][2]);
    let m10 = f64x4::splat_t(token, m[1][0]);
    let m11 = f64x4::splat_t(token, m[1][1]);
    let m12 = f64x4::splat_t(token, m[1][2]);
    let m20 = f64x4::splat_t(token, m[2][0]);
    let m21 = f64x4::splat_t(token, m[2][1]);
    let m22 = f64x4::splat_t(token, m[2][2]);
    let off = shaper.offset.map(|o| {
        [
            f64x4::splat_t(token, o[0]),
            f64x4::splat_t(token, o[1]),
            f64x4::splat_t(token, o[2]),
        ]
    });
    let zero_v = f64x4::zero_t(token);

    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let src_row = &input[i..i + row_bytes];
        let dst_row = &mut output[o..o + row_bytes];

        let mut src_chunks = src_row.chunks_exact(CH * 16);
        let mut dst_chunks = dst_row.chunks_exact_mut(CH * 16);

        for (src_c, dst_c) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
            let (in_f, _) = src_c.as_chunks::<4>();
            let r_in = [
                f32::from_le_bytes(in_f[0]),
                f32::from_le_bytes(in_f[CH]),
                f32::from_le_bytes(in_f[2 * CH]),
                f32::from_le_bytes(in_f[3 * CH]),
            ];
            let g_in = [
                f32::from_le_bytes(in_f[1]),
                f32::from_le_bytes(in_f[CH + 1]),
                f32::from_le_bytes(in_f[2 * CH + 1]),
                f32::from_le_bytes(in_f[3 * CH + 1]),
            ];
            let b_in = [
                f32::from_le_bytes(in_f[2]),
                f32::from_le_bytes(in_f[CH + 2]),
                f32::from_le_bytes(in_f[2 * CH + 2]),
                f32::from_le_bytes(in_f[3 * CH + 2]),
            ];

            let dr = eval_curve_x4(
                token,
                shaper.decode[0],
                &shaper.decode_curves[0],
                r_in,
                &pow_fn,
            );
            let dg = eval_curve_x4(
                token,
                shaper.decode[1],
                &shaper.decode_curves[1],
                g_in,
                &pow_fn,
            );
            let db = eval_curve_x4(
                token,
                shaper.decode[2],
                &shaper.decode_curves[2],
                b_in,
                &pow_fn,
            );

            let lr = f64x4::from_array_t(token, dr.map(f64::from));
            let lg = f64x4::from_array_t(token, dg.map(f64::from));
            let lb = f64x4::from_array_t(token, db.map(f64::from));

            let mut mr = ((zero_v + lr * m00) + lg * m01) + lb * m02;
            let mut mg = ((zero_v + lr * m10) + lg * m11) + lb * m12;
            let mut mb = ((zero_v + lr * m20) + lg * m21) + lb * m22;
            if let Some([o0, o1, o2]) = off {
                mr += o0;
                mg += o1;
                mb += o2;
            }

            let er = eval_curve_x4(
                token,
                shaper.encode[0],
                &shaper.encode_curves[0],
                mr.to_array().map(|v| v as f32),
                &pow_fn,
            );
            let eg = eval_curve_x4(
                token,
                shaper.encode[1],
                &shaper.encode_curves[1],
                mg.to_array().map(|v| v as f32),
                &pow_fn,
            );
            let eb = eval_curve_x4(
                token,
                shaper.encode[2],
                &shaper.encode_curves[2],
                mb.to_array().map(|v| v as f32),
                &pow_fn,
            );

            let (out_f, _) = dst_c.as_chunks_mut::<4>();
            for lane in 0..4 {
                let base = lane * CH;
                out_f[base] = er[lane].to_le_bytes();
                out_f[base + 1] = eg[lane].to_le_bytes();
                out_f[base + 2] = eb[lane].to_le_bytes();
            }
        }

        // Tail (< 4 pixels): exact scalar evaluator.
        let src_rem = src_chunks.remainder().chunks_exact(CH * 4);
        let dst_rem = dst_chunks.into_remainder().chunks_exact_mut(CH * 4);
        for (src_px, dst_px) in src_rem.zip(dst_rem) {
            let mut pixel = [0.0f32; 4];
            let (s, _) = src_px.as_chunks::<4>();
            for (val, bytes) in pixel[..3].iter_mut().zip(s) {
                *val = (f64::from(f32::from_le_bytes(*bytes)) / 1.0) as f32;
            }
            let mut rgb = [0.0f32; 4];
            pipeline.eval_float_compact(&pixel, &mut rgb);
            let (d, _) = dst_px[..12].as_chunks_mut::<4>();
            for (ch, val) in d.iter_mut().zip(rgb) {
                *ch = ((f64::from(val) * 1.0) as f32).to_le_bytes();
            }
        }
    }
}

#[attune(_v3, _neon, _wasm128, -_scalar)]
#[inline(never)]
fn pow_x4(token: Token, x: f64x4<Token>, exp: PowExp) -> f64x4<Token> {
    pow_x4_generic(token, x, exp)
}

#[attune(_v3_t, _neon_t, _wasm128_t, -_scalar_t)]
fn run_rgb3(
    token: Token,
    shaper: &ExactMatrixShaper<'_>,
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) -> bool {
    eval_rows_generic::<_, 3>(
        token,
        shaper,
        pipeline,
        input,
        output,
        ppl,
        lines,
        stride,
        |x, e| attuned!(pow_x4(Token, x, e), [_v3, _neon, _wasm128]),
    );
    true
}

fn run_rgb3_scalar_t(
    _token: ScalarToken,
    _shaper: &ExactMatrixShaper<'_>,
    _pipeline: &Pipeline,
    _input: &[u8],
    _output: &mut [u8],
    _ppl: u32,
    _lines: u32,
    _stride: &Stride,
) -> bool {
    false
}

#[attune(_v3_t, _neon_t, _wasm128_t, -_scalar_t)]
fn run_rgba4(
    token: Token,
    shaper: &ExactMatrixShaper<'_>,
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) -> bool {
    eval_rows_generic::<_, 4>(
        token,
        shaper,
        pipeline,
        input,
        output,
        ppl,
        lines,
        stride,
        |x, e| attuned!(pow_x4(Token, x, e), [_v3, _neon, _wasm128]),
    );
    true
}

fn run_rgba4_scalar_t(
    _token: ScalarToken,
    _shaper: &ExactMatrixShaper<'_>,
    _pipeline: &Pipeline,
    _input: &[u8],
    _output: &mut [u8],
    _ppl: u32,
    _lines: u32,
    _stride: &Stride,
) -> bool {
    false
}

/// Evaluate an exact packed `RGB_FLT -> RGB_FLT` (`CH = 3`) or
/// `RGBA_FLT -> RGBA_FLT` (`CH = 4`) matrix-shaper transform using 4-lane
/// non-FMA SIMD `pow`, returning `true` if handled.
pub(crate) fn try_packed_float_matrix_shaper<const CH: usize>(
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) -> bool {
    let Some(shaper) = ExactMatrixShaper::from_pipeline(pipeline) else {
        return false;
    };
    match CH {
        3 => attuned!(run_rgb3(
            &shaper, pipeline, input, output, ppl, lines, stride
        )),
        4 => attuned!(run_rgba4(
            &shaper, pipeline, input, output, ppl, lines, stride
        )),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamma::build_parametric_tone_curve;
    use crate::lut::{StageLoc, pipeline_alloc, stage_alloc_matrix, stage_alloc_tone_curves};

    fn splitmix64(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn run_scalar_ref<const CH: usize>(
        pipeline: &Pipeline,
        input: &[u8],
        output: &mut [u8],
        ppl: u32,
        lines: u32,
        stride: &Stride,
    ) {
        let row_bytes = ppl as usize * CH * 4;
        for row in 0..lines as usize {
            let i = row * stride.bytes_per_line_in as usize;
            let o = row * stride.bytes_per_line_out as usize;
            let src = input[i..i + row_bytes].chunks_exact(CH * 4);
            let dst = output[o..o + row_bytes].chunks_exact_mut(CH * 4);
            for (src_px, dst_px) in src.zip(dst) {
                let mut pixel = [0.0f32; 4];
                let (s, _) = src_px.as_chunks::<4>();
                for (val, bytes) in pixel[..3].iter_mut().zip(s) {
                    *val = (f64::from(f32::from_le_bytes(*bytes)) / 1.0) as f32;
                }
                let mut rgb = [0.0f32; 4];
                pipeline.eval_float_compact(&pixel, &mut rgb);
                let (d, _) = dst_px[..12].as_chunks_mut::<4>();
                for (ch, val) in d.iter_mut().zip(rgb) {
                    *ch = ((f64::from(val) * 1.0) as f32).to_le_bytes();
                }
            }
        }
    }

    fn make_pipeline(
        dec: [&ToneCurve; 3],
        matrix: &[f64; 9],
        offset: Option<&[f64; 3]>,
        enc: [&ToneCurve; 3],
    ) -> Pipeline {
        let mut pipe = pipeline_alloc(None, 3, 3).unwrap();
        assert!(pipe.insert_stage(
            StageLoc::AtEnd,
            stage_alloc_tone_curves(None, 3, Some(&dec)).unwrap(),
        ));
        assert!(pipe.insert_stage(
            StageLoc::AtEnd,
            stage_alloc_matrix(None, 3, 3, matrix, offset.map(|o| &o[..])).unwrap(),
        ));
        assert!(pipe.insert_stage(
            StageLoc::AtEnd,
            stage_alloc_tone_curves(None, 3, Some(&enc)).unwrap(),
        ));
        pipe
    }

    #[attune(_*_t)]
    fn eval_pow_x4_for_test(token: Token, xs: [f64; 4], exp: PowExp) -> [f64; 4] {
        pow_x4_generic(token, f64x4::from_array_t(token, xs), exp).to_array()
    }

    #[test]
    fn pow_x4_bit_exact_to_scalar() {
        let exponents = [2.4, 1.0 / 2.4, 2.2, 1.0 / 3.0, 1.0, -0.5, 3.0, 20.0];
        let edge_xs = [
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            f64::from_bits(1),
            f64::MIN_POSITIVE,
            f64::from_bits(f64::MIN_POSITIVE.to_bits() - 1),
            1.0 + 1e-16,
            1.0 - 1e-16,
            1e-300,
            1e300,
            f64::MAX,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
        ];
        let mut seed = 0x1234_5678_9abc_def0u64;
        for &y in &exponents {
            let exp = PowExp::new(y).unwrap();
            // Mixed edge chunks (including 1 special + 3 normal in one vector).
            for i in 0..edge_xs.len() {
                let xs = [
                    edge_xs[i],
                    edge_xs[(i + 1) % edge_xs.len()],
                    0.37,
                    edge_xs[(i + 7) % edge_xs.len()],
                ];
                let got = attuned!(eval_pow_x4_for_test(xs, exp));
                for lane in 0..4 {
                    let want = pow(xs[lane], y);
                    assert_eq!(
                        got[lane].to_bits(),
                        want.to_bits(),
                        "edge mismatch for pow({:?}, {:?})",
                        xs[lane],
                        y
                    );
                }
            }
            // Random positive, negative, subnormal, extreme exponent inputs.
            for _ in 0..4096 {
                let mut xs = [0.0f64; 4];
                for x in &mut xs {
                    let r = splitmix64(&mut seed);
                    *x = match r & 7 {
                        0..=4 => ((r >> 11) as f64) * (1.0 / (1u64 << 53) as f64) * 2.0,
                        5 => f64::from_bits(
                            (0x3f0u64 + ((r >> 16) % 32)) << 52 | (r & 0xf_ffff_ffff_ffff),
                        ),
                        6 => -(((r >> 11) as f64) * (1.0 / (1u64 << 53) as f64)),
                        _ => f64::from_bits(r),
                    };
                }
                let got = attuned!(eval_pow_x4_for_test(xs, exp));
                for lane in 0..4 {
                    let want = pow(xs[lane], y);
                    assert_eq!(
                        got[lane].to_bits(),
                        want.to_bits(),
                        "random mismatch for pow({:016x}, {:016x})",
                        xs[lane].to_bits(),
                        y.to_bits()
                    );
                }
            }
        }
    }

    fn verify_pipeline_bit_exact(name: &str, pipe: &Pipeline) {
        assert!(
            ExactMatrixShaper::from_pipeline(pipe).is_some(),
            "{name}: expected ExactMatrixShaper to accept pipeline"
        );
        let edge_vals: &[f32] = &[
            0.0,
            -0.0,
            1.0,
            -1.0,
            -0.25,
            1.5,
            0.04045,
            f32::from_bits(0.04045f32.to_bits() - 1),
            0.0031308,
            f32::from_bits(0.0031308f32.to_bits() + 1),
            0.0001,
            0.5,
            0.99999994,
            f32::from_bits(1),
            f32::MIN_POSITIVE,
            1e10,
            1e20,
            MINUS_INF,
            PLUS_INF,
            -1e23,
            1e23,
            f32::MAX,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            f32::from_bits(0x7f80_0001), // sNaN
        ];
        let mut seed = 0xfedc_ba98_7654_3210u64;
        for &ch in &[3usize, 4usize] {
            for &(ppl, lines, pad_in, pad_out) in &[
                (0u32, 1u32, 0u32, 0u32),
                (1, 2, 0, 0),
                (2, 1, 8, 12),
                (3, 2, 4, 4),
                (4, 1, 0, 0),
                (5, 3, 16, 20),
                (7, 2, 0, 8),
                (13, 3, 12, 0),
                (257, 2, 0, 16),
            ] {
                let row_bytes = ppl as usize * ch * 4;
                let stride = Stride {
                    bytes_per_line_in: row_bytes as u32 + pad_in,
                    bytes_per_line_out: row_bytes as u32 + pad_out,
                    bytes_per_plane_in: 0,
                    bytes_per_plane_out: 0,
                };
                let mut input = vec![0x5au8; lines as usize * stride.bytes_per_line_in as usize];
                for row in 0..lines as usize {
                    let base = row * stride.bytes_per_line_in as usize;
                    for px in 0..ppl as usize {
                        for c in 0..ch {
                            let idx = row * ppl as usize * ch + px * ch + c;
                            let v = if idx < edge_vals.len() * 3 {
                                edge_vals[(idx + c * 5) % edge_vals.len()]
                            } else {
                                let r = splitmix64(&mut seed);
                                (((r >> 40) as f32) / 16_777_216.0) * 2.0 - 0.5
                            };
                            let off = base + (px * ch + c) * 4;
                            input[off..off + 4].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                }
                let init = vec![0xa5u8; lines as usize * stride.bytes_per_line_out as usize];
                let mut out_simd = init.clone();
                let mut out_scalar = init;

                let handled = if ch == 3 {
                    run_scalar_ref::<3>(pipe, &input, &mut out_scalar, ppl, lines, &stride);
                    try_packed_float_matrix_shaper::<3>(
                        pipe,
                        &input,
                        &mut out_simd,
                        ppl,
                        lines,
                        &stride,
                    )
                } else {
                    run_scalar_ref::<4>(pipe, &input, &mut out_scalar, ppl, lines, &stride);
                    try_packed_float_matrix_shaper::<4>(
                        pipe,
                        &input,
                        &mut out_simd,
                        ppl,
                        lines,
                        &stride,
                    )
                };
                if handled {
                    assert_eq!(
                        out_simd, out_scalar,
                        "{name} ch={ch} ppl={ppl} lines={lines} pad=({pad_in},{pad_out}): SIMD != scalar"
                    );
                }
            }
        }
    }

    #[test]
    fn exact_matrix_shaper_simd_matches_scalar_all_topologies() {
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

        // 1. Type 4 -> Matrix -> Type -4 (Display P3 -> sRGB).
        let t4 = build_parametric_tone_curve(None, 4, &srgb_p).unwrap();
        let tm4 = build_parametric_tone_curve(None, -4, &srgb_p).unwrap();
        let p1 = make_pipeline([&t4, &t4, &t4], &p3_to_srgb, None, [&tm4, &tm4, &tm4]);
        verify_pipeline_bit_exact("type4_to_invtype4", &p1);

        // 2. Type 1 (gamma 2.2) -> Matrix -> Type -1 (inv gamma 1.8).
        let g22 = build_parametric_tone_curve(None, 1, &[2.2]).unwrap();
        let ig18 = build_parametric_tone_curve(None, -1, &[1.8]).unwrap();
        let p2 = make_pipeline([&g22, &g22, &g22], &p3_to_srgb, None, [&ig18, &ig18, &ig18]);
        verify_pipeline_bit_exact("type1_to_invtype1", &p2);

        // 3. Mixed distinct per-channel curves + gamma 1.0 (neg_is_identity) + non-zero offset.
        let g10 = build_parametric_tone_curve(None, 1, &[1.0]).unwrap();
        let ig10 = build_parametric_tone_curve(None, -1, &[1.0]).unwrap();
        let p3 = make_pipeline(
            [&g10, &t4, &g22],
            &p3_to_srgb,
            Some(&[0.01, -0.02, 0.005]),
            [&ig10, &tm4, &ig18],
        );
        verify_pipeline_bit_exact("mixed_distinct_with_offset", &p3);

        // 4. Overflow clamping (gamma 20.0 with 1e20 input -> PLUS_INF) + Type 4 with e <= 0 + InvType4 cutoff == 0.
        let g20 = build_parametric_tone_curve(None, 1, &[20.0]).unwrap();
        let t4_neg_b = build_parametric_tone_curve(None, 4, &[2.4, 1.0, -0.2, 0.1, 0.05]).unwrap();
        let tm4_zero_cut =
            build_parametric_tone_curve(None, -4, &[2.4, 1.0, -0.2, 0.1, 0.05]).unwrap();
        let id = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let p4 = make_pipeline(
            [&g20, &t4_neg_b, &t4],
            &id,
            None,
            [&tm4_zero_cut, &tm4, &ig18],
        );
        verify_pipeline_bit_exact("overflow_and_zero_cutoff", &p4);
    }
}
