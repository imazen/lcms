//! Row-wise 4-lane SIMD evaluator for exact float matrix-shaper and stage-chain
//! transforms under `math-zen` (`#![forbid(unsafe_code)]`).
//!
//! Uses `f64x4` arithmetic via `archmage` + `magetypes` (`v3` AVX2+FMA3,
//! `neon`, `wasm128`):
//! - `pow_x4` implements the Full-FMA canonical oracle (`HAVE_FAST_FMA = 1`)
//!   with identical operation order to scalar [`crate::math_zen::pow`] on
//!   AVX2+FMA3, AArch64 NEON, fused `wasm32` `+relaxed-simd`, and
//!   `wasm128` + `precise-portable` (vectorized software FMA).
//! - On non-relaxed / unfused `wasm128` without `precise-portable`, `pow_x4`
//!   uses the fast non-FMA algorithm matching `math_zen::pow_nofma` bit-for-bit.
//! - Curve affine arithmetic, 3×3 matrix multiply, and Lab/XYZ scaling stay
//!   unfused (`*` and `+`) to remain bit-identical to scalar
//!   `Pipeline::eval_float_compact` and C Little CMS (`-ffp-contract=off`).

#![forbid(unsafe_code)]

use archmage::prelude::*;
use magetypes::simd::backends::{I32x4Backend, I64x4Bitcast};
use magetypes::simd::generic::{f64x4, i64x4};

use crate::gamma::{MATRIX_DET_TOLERANCE, MINUS_INF, PLUS_INF, ToneCurve};
use crate::lut::{FloatStageRef, MAX_ENCODEABLE_XYZ, Pipeline, Stage, StageData};
use crate::math_zen::{POW_LOG_OFF, pow, top12};
use crate::math_zen_tables::{
    EXP_INVLN2N, EXP_NEGLN2HIN, EXP_NEGLN2LON, EXP_POLY, EXP_SHIFT, EXP_TAB, POW_LOG_LN2HI,
    POW_LOG_LN2LO, POW_LOG_POLY, POW_LOG_TAB,
};
use crate::wtpnt::d50_xyz;
use crate::xform::Stride;

const EXP_MIN_FAST: f64 = f64::from_bits(0x3c90_0000_0000_0000); // 2^-54
const EXP_MAX_FAST: f64 = 512.0; // 0x4080_0000_0000_0000
const DUMMY_BASE: f64 = 0.5;
const PARAM_BOUND: f64 = 1e100;
const LAB_F_LIMIT: f64 = (24.0 / 116.0) * (24.0 / 116.0) * (24.0 / 116.0);
const LAB_F_SLOPE: f64 = 841.0 / 108.0;
const LAB_F_OFFSET: f64 = 16.0 / 116.0;
const LAB_F1_LIMIT: f64 = 24.0 / 116.0;
const LAB_F1_SLOPE: f64 = 108.0 / 841.0;
const MAX_XYZ_F32: f32 = MAX_ENCODEABLE_XYZ as f32;

#[derive(Clone, Copy)]
struct PowExp {
    y: f64,
    #[cfg(any(test, all(target_arch = "wasm32", not(feature = "precise-portable"))))]
    yhi: f64,
    #[cfg(any(test, all(target_arch = "wasm32", not(feature = "precise-portable"))))]
    ylo: f64,
}

impl PowExp {
    fn new(y: f64) -> Option<Self> {
        let topy = top12(y) & 0x7ff;
        // Normal finite exponent in Arm optimized-routines fast range [2^-65, 2^63).
        if topy.wrapping_sub(0x3be) >= 0x43e - 0x3be {
            return None;
        }
        #[cfg(any(test, all(target_arch = "wasm32", not(feature = "precise-portable"))))]
        {
            let iy = y.to_bits();
            let yhi = f64::from_bits(iy & (!0u64 << 27));
            let ylo = y - yhi;
            Some(Self { y, yhi, ylo })
        }
        #[cfg(not(any(test, all(target_arch = "wasm32", not(feature = "precise-portable")))))]
        {
            Some(Self { y })
        }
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

#[cfg(any(
    test,
    target_arch = "x86_64",
    target_arch = "aarch64",
    all(
        target_arch = "wasm32",
        any(feature = "precise-portable", target_feature = "relaxed-simd")
    )
))]
trait SimdFmaMode {
    fn fma<T: I64x4Bitcast>(a: f64x4<T>, b: f64x4<T>, c: f64x4<T>) -> f64x4<T>;
    fn fms<T: I64x4Bitcast>(a: f64x4<T>, b: f64x4<T>, c: f64x4<T>) -> f64x4<T>;
}

#[cfg(any(
    test,
    target_arch = "x86_64",
    target_arch = "aarch64",
    all(target_arch = "wasm32", feature = "precise-portable")
))]
struct FusedFma;

#[cfg(any(
    test,
    target_arch = "x86_64",
    target_arch = "aarch64",
    all(target_arch = "wasm32", feature = "precise-portable")
))]
impl SimdFmaMode for FusedFma {
    #[inline(always)]
    fn fma<T: I64x4Bitcast>(a: f64x4<T>, b: f64x4<T>, c: f64x4<T>) -> f64x4<T> {
        a.mul_add_fused(b, c)
    }

    #[inline(always)]
    fn fms<T: I64x4Bitcast>(a: f64x4<T>, b: f64x4<T>, c: f64x4<T>) -> f64x4<T> {
        a.mul_sub_fused(b, c)
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "relaxed-simd"))]
struct RelaxedFma;

#[cfg(all(target_arch = "wasm32", target_feature = "relaxed-simd"))]
impl SimdFmaMode for RelaxedFma {
    #[inline(always)]
    fn fma<T: I64x4Bitcast>(a: f64x4<T>, b: f64x4<T>, c: f64x4<T>) -> f64x4<T> {
        a.mul_add_relaxed(b, c)
    }

    #[inline(always)]
    fn fms<T: I64x4Bitcast>(a: f64x4<T>, b: f64x4<T>, c: f64x4<T>) -> f64x4<T> {
        a.mul_sub_relaxed(b, c)
    }
}

#[cfg(any(
    test,
    target_arch = "x86_64",
    target_arch = "aarch64",
    all(
        target_arch = "wasm32",
        any(feature = "precise-portable", target_feature = "relaxed-simd")
    )
))]
trait PowX4Fallback<T> {
    fn pow_fallback(token: T, x: [f64; 4], y: f64) -> [f64; 4];
    fn exp_fallback(token: T, ehi: [f64; 4], elo: [f64; 4]) -> [f64; 4];
}

#[cfg(target_arch = "x86_64")]
struct V3Fallback;

#[cfg(target_arch = "x86_64")]
impl PowX4Fallback<X64V3Token> for V3Fallback {
    #[cold]
    #[inline(never)]
    fn pow_fallback(_token: X64V3Token, x: [f64; 4], y: f64) -> [f64; 4] {
        #[cfg(target_feature = "fma")]
        {
            x.map(|v| crate::math_zen::pow_fma_hw(v, y))
        }
        #[cfg(not(target_feature = "fma"))]
        {
            x.map(|v| crate::math_zen::pow_fma_v3_t(_token, v, y))
        }
    }

    #[cold]
    #[inline(never)]
    fn exp_fallback(_token: X64V3Token, ehi: [f64; 4], elo: [f64; 4]) -> [f64; 4] {
        #[cfg(target_feature = "fma")]
        {
            [
                crate::math_zen::pow_exp_fma_hw(ehi[0], elo[0]),
                crate::math_zen::pow_exp_fma_hw(ehi[1], elo[1]),
                crate::math_zen::pow_exp_fma_hw(ehi[2], elo[2]),
                crate::math_zen::pow_exp_fma_hw(ehi[3], elo[3]),
            ]
        }
        #[cfg(not(target_feature = "fma"))]
        {
            [
                crate::math_zen::pow_exp_fma_v3_t(_token, ehi[0], elo[0]),
                crate::math_zen::pow_exp_fma_v3_t(_token, ehi[1], elo[1]),
                crate::math_zen::pow_exp_fma_v3_t(_token, ehi[2], elo[2]),
                crate::math_zen::pow_exp_fma_v3_t(_token, ehi[3], elo[3]),
            ]
        }
    }
}

#[cfg(target_arch = "aarch64")]
struct HwFallback;

#[cfg(target_arch = "aarch64")]
impl PowX4Fallback<NeonToken> for HwFallback {
    #[cold]
    #[inline(never)]
    fn pow_fallback(_token: NeonToken, x: [f64; 4], y: f64) -> [f64; 4] {
        x.map(|v| crate::math_zen::pow_fma_hw(v, y))
    }

    #[cold]
    #[inline(never)]
    fn exp_fallback(_token: NeonToken, ehi: [f64; 4], elo: [f64; 4]) -> [f64; 4] {
        [
            crate::math_zen::pow_exp_fma_hw(ehi[0], elo[0]),
            crate::math_zen::pow_exp_fma_hw(ehi[1], elo[1]),
            crate::math_zen::pow_exp_fma_hw(ehi[2], elo[2]),
            crate::math_zen::pow_exp_fma_hw(ehi[3], elo[3]),
        ]
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "relaxed-simd"))]
struct WasmRelaxedFallback;

#[cfg(all(target_arch = "wasm32", target_feature = "relaxed-simd"))]
impl PowX4Fallback<Wasm128Token> for WasmRelaxedFallback {
    #[cold]
    #[inline(never)]
    fn pow_fallback(_token: Wasm128Token, x: [f64; 4], y: f64) -> [f64; 4] {
        x.map(|v| crate::math_zen::pow_fma_wasm_relaxed(v, y))
    }

    #[cold]
    #[inline(never)]
    fn exp_fallback(_token: Wasm128Token, ehi: [f64; 4], elo: [f64; 4]) -> [f64; 4] {
        [
            crate::math_zen::pow_exp_fma_wasm_relaxed(ehi[0], elo[0]),
            crate::math_zen::pow_exp_fma_wasm_relaxed(ehi[1], elo[1]),
            crate::math_zen::pow_exp_fma_wasm_relaxed(ehi[2], elo[2]),
            crate::math_zen::pow_exp_fma_wasm_relaxed(ehi[3], elo[3]),
        ]
    }
}

#[cfg(any(test, all(target_arch = "wasm32", feature = "precise-portable")))]
struct SoftFallback;

#[cfg(any(test, all(target_arch = "wasm32", feature = "precise-portable")))]
impl<T> PowX4Fallback<T> for SoftFallback {
    #[cold]
    #[inline(never)]
    fn pow_fallback(_token: T, x: [f64; 4], y: f64) -> [f64; 4] {
        x.map(|v| crate::math_zen::pow_fma_soft(v, y))
    }

    #[cold]
    #[inline(never)]
    fn exp_fallback(_token: T, ehi: [f64; 4], elo: [f64; 4]) -> [f64; 4] {
        [
            crate::math_zen::pow_exp_fma_soft(ehi[0], elo[0]),
            crate::math_zen::pow_exp_fma_soft(ehi[1], elo[1]),
            crate::math_zen::pow_exp_fma_soft(ehi[2], elo[2]),
            crate::math_zen::pow_exp_fma_soft(ehi[3], elo[3]),
        ]
    }
}

/// 4-lane Full-FMA `pow(x, exp.y)`, bit-identical to the canonical FMA oracle
/// (`crate::math_zen::pow` on hardware FMA or `precise-portable`).
#[cfg(any(
    test,
    target_arch = "x86_64",
    target_arch = "aarch64",
    all(
        target_arch = "wasm32",
        any(feature = "precise-portable", target_feature = "relaxed-simd")
    )
))]
#[inline(always)]
fn pow_x4_fma_generic<T: I64x4Bitcast, M: SimdFmaMode, Fb: PowX4Fallback<T>>(
    token: T,
    x: f64x4<T>,
    exp: PowExp,
) -> f64x4<T> {
    let pos_norm = f64x4_to_i64x4(token, x.simd_ge(f64x4::splat_t(token, f64::MIN_POSITIVE)))
        & f64x4_to_i64x4(token, x.simd_le(f64x4::splat_t(token, f64::MAX)));
    if !pos_norm.all_true() {
        return f64x4::from_array_t(token, Fb::pow_fallback(token, x.to_array(), exp.y));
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

    let r_v = M::fma(z_v, invc_v, f64x4::splat_t(token, -1.0));

    let t1_v = M::fma(kd_v, f64x4::splat_t(token, POW_LOG_LN2HI), logc_v);
    let t2_v = t1_v + r_v;
    let lo1_v = M::fma(kd_v, f64x4::splat_t(token, POW_LOG_LN2LO), logctail_v);
    let lo2_v = (t1_v - t2_v) + r_v;

    let ar_v = f64x4::splat_t(token, POW_LOG_POLY[0]) * r_v;
    let ar2_v = r_v * ar_v;
    let ar3_v = r_v * ar2_v;

    let hi_v = t2_v + ar2_v;
    let lo3_v = M::fms(ar_v, r_v, ar2_v);
    let lo4_v = (t2_v - hi_v) + ar2_v;

    let p56 = M::fma(
        r_v,
        f64x4::splat_t(token, POW_LOG_POLY[6]),
        f64x4::splat_t(token, POW_LOG_POLY[5]),
    );
    let p34 = M::fma(
        r_v,
        f64x4::splat_t(token, POW_LOG_POLY[4]),
        f64x4::splat_t(token, POW_LOG_POLY[3]),
    );
    let p12 = M::fma(
        r_v,
        f64x4::splat_t(token, POW_LOG_POLY[2]),
        f64x4::splat_t(token, POW_LOG_POLY[1]),
    );
    let p36 = M::fma(ar2_v, p56, p34);
    let p_v = ar3_v * M::fma(ar2_v, p36, p12);

    let lo_v = (((lo1_v + lo2_v) + lo3_v) + lo4_v) + p_v;
    let ly_v = hi_v + lo_v;
    let ltail_v = (hi_v - ly_v) + lo_v;

    let y_v = f64x4::splat_t(token, exp.y);
    let ehi_v = y_v * ly_v;
    let elo_v = M::fma(y_v, ltail_v, M::fms(y_v, ly_v, ehi_v));

    let ehi_abs = ehi_v.abs();
    let exp_in_range = f64x4_to_i64x4(token, ehi_abs.simd_ge(f64x4::splat_t(token, EXP_MIN_FAST)))
        & f64x4_to_i64x4(token, ehi_abs.simd_lt(f64x4::splat_t(token, EXP_MAX_FAST)));
    if !exp_in_range.all_true() {
        return f64x4::from_array_t(
            token,
            Fb::exp_fallback(token, ehi_v.to_array(), elo_v.to_array()),
        );
    }

    let ez_v = f64x4::splat_t(token, EXP_INVLN2N) * ehi_v;
    let shift_v = f64x4::splat_t(token, EXP_SHIFT);
    let ekd_shifted = ez_v + shift_v;
    let ki_arr = f64x4_to_i64x4(token, ekd_shifted).to_array();
    let ekd_v = ekd_shifted - shift_v;
    let er_v = M::fma(
        ekd_v,
        f64x4::splat_t(token, EXP_NEGLN2LON),
        M::fma(ekd_v, f64x4::splat_t(token, EXP_NEGLN2HIN), ehi_v),
    ) + elo_v;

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
    let q0 = M::fma(
        er_v,
        f64x4::splat_t(token, EXP_POLY[1]),
        f64x4::splat_t(token, EXP_POLY[0]),
    );
    let q1 = M::fma(
        er_v,
        f64x4::splat_t(token, EXP_POLY[3]),
        f64x4::splat_t(token, EXP_POLY[2]),
    );
    let tmp_e = M::fma(er2_v * er2_v, q1, M::fma(er2_v, q0, tail_v + er_v));
    M::fma(scale_v, tmp_e, scale_v)
}

#[cfg(any(test, all(target_arch = "wasm32", not(feature = "precise-portable"))))]
#[cold]
#[inline(never)]
fn pow_nofma_fallback_x4(x: [f64; 4], y: f64) -> [f64; 4] {
    x.map(|v| crate::math_zen::pow_nofma(v, y))
}

#[cfg(any(test, all(target_arch = "wasm32", not(feature = "precise-portable"))))]
#[cold]
#[inline(never)]
fn pow_exp_nofma_fallback_x4(ehi: [f64; 4], elo: [f64; 4]) -> [f64; 4] {
    [
        crate::math_zen::pow_exp_nofma_inline(ehi[0], elo[0], 0),
        crate::math_zen::pow_exp_nofma_inline(ehi[1], elo[1], 0),
        crate::math_zen::pow_exp_nofma_inline(ehi[2], elo[2], 0),
        crate::math_zen::pow_exp_nofma_inline(ehi[3], elo[3], 0),
    ]
}

/// 4-lane non-FMA `pow(x, exp.y)`, bit-identical to `math_zen::pow_nofma`
/// (used on non-relaxed / unfused `wasm128` when `precise-portable` is off).
#[cfg(any(test, all(target_arch = "wasm32", not(feature = "precise-portable"))))]
#[inline(always)]
fn pow_x4_nofma_generic<T: I64x4Bitcast>(token: T, x: f64x4<T>, exp: PowExp) -> f64x4<T> {
    let pos_norm = f64x4_to_i64x4(token, x.simd_ge(f64x4::splat_t(token, f64::MIN_POSITIVE)))
        & f64x4_to_i64x4(token, x.simd_le(f64x4::splat_t(token, f64::MAX)));
    if !pos_norm.all_true() {
        return f64x4::from_array_t(token, pow_nofma_fallback_x4(x.to_array(), exp.y));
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
            pow_exp_nofma_fallback_x4(ehi_v.to_array(), elo_v.to_array()),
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

trait PowX4Backend: I64x4Bitcast {
    fn eval_pow_x4(self, x: f64x4<Self>, exp: PowExp) -> f64x4<Self>;
}

#[cfg(target_arch = "x86_64")]
impl PowX4Backend for X64V3Token {
    #[inline(always)]
    fn eval_pow_x4(self, x: f64x4<Self>, exp: PowExp) -> f64x4<Self> {
        pow_x4_fma_generic::<Self, FusedFma, V3Fallback>(self, x, exp)
    }
}

#[cfg(target_arch = "aarch64")]
impl PowX4Backend for NeonToken {
    #[inline(always)]
    fn eval_pow_x4(self, x: f64x4<Self>, exp: PowExp) -> f64x4<Self> {
        pow_x4_fma_generic::<Self, FusedFma, HwFallback>(self, x, exp)
    }
}

#[cfg(target_arch = "wasm32")]
impl PowX4Backend for Wasm128Token {
    #[inline(always)]
    fn eval_pow_x4(self, x: f64x4<Self>, exp: PowExp) -> f64x4<Self> {
        #[cfg(target_feature = "relaxed-simd")]
        if crate::math_zen::wasm_relaxed_f64_fuses(self) {
            return pow_x4_fma_generic::<Self, RelaxedFma, WasmRelaxedFallback>(self, x, exp);
        }
        #[cfg(feature = "precise-portable")]
        {
            pow_x4_fma_generic::<Self, FusedFma, SoftFallback>(self, x, exp)
        }
        #[cfg(not(feature = "precise-portable"))]
        {
            pow_x4_nofma_generic(self, x, exp)
        }
    }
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
            if exp.y == 1.0 && neg_is_identity {
                return x;
            }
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
    token.eval_pow_x4(x, exp)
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
/// SIMD `pow`, returning `true` if handled.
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

// ---------------------------------------------------------------------------
// General 3-channel float stage-chain evaluator (RGB/XYZ/Lab + Curves/Matrix)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub(crate) enum FloatUnpack {
    Rgb3,
    Rgba4,
    Lab3,
    Laba4,
    Xyz3,
    Xyza4,
    Cmyk4,
    LabDouble,
    XyzDouble,
}

impl FloatUnpack {
    #[inline(always)]
    const fn channels(self) -> usize {
        match self {
            Self::Rgb3 | Self::Lab3 | Self::Xyz3 | Self::LabDouble | Self::XyzDouble => 3,
            Self::Rgba4 | Self::Laba4 | Self::Xyza4 | Self::Cmyk4 => 4,
        }
    }

    #[inline(always)]
    const fn pixel_size(self) -> usize {
        match self {
            Self::LabDouble | Self::XyzDouble => 24,
            _ => self.channels() * 4,
        }
    }

    #[inline(always)]
    fn unpack_4(self, src_chunk: &[u8]) -> ([f32; 4], [f32; 4], [f32; 4], [f32; 4]) {
        if matches!(self, Self::LabDouble | Self::XyzDouble) {
            let mut c0 = [0.; 4];
            let mut c1 = [0.; 4];
            let mut c2 = [0.; 4];
            for (i, pixel) in src_chunk.as_chunks::<24>().0.iter().enumerate() {
                [c0[i], c1[i], c2[i], _] = self.unpack_1(pixel);
            }
            return (c0, c1, c2, [0.; 4]);
        }
        let ch = self.channels();
        let (in_f, _) = src_chunk.as_chunks::<4>();
        let mut c0 = [
            f32::from_le_bytes(in_f[0]),
            f32::from_le_bytes(in_f[ch]),
            f32::from_le_bytes(in_f[2 * ch]),
            f32::from_le_bytes(in_f[3 * ch]),
        ];
        let mut c1 = [
            f32::from_le_bytes(in_f[1]),
            f32::from_le_bytes(in_f[ch + 1]),
            f32::from_le_bytes(in_f[2 * ch + 1]),
            f32::from_le_bytes(in_f[3 * ch + 1]),
        ];
        let mut c2 = [
            f32::from_le_bytes(in_f[2]),
            f32::from_le_bytes(in_f[ch + 2]),
            f32::from_le_bytes(in_f[2 * ch + 2]),
            f32::from_le_bytes(in_f[3 * ch + 2]),
        ];
        let mut c3 = [0.0f32; 4];
        match self {
            Self::LabDouble | Self::XyzDouble => unreachable!(),
            Self::Rgb3 | Self::Rgba4 => {}
            Self::Lab3 | Self::Laba4 => {
                for lane in 0..4 {
                    c0[lane] /= 100.0;
                    c1[lane] = (c1[lane] + 128.0) / 255.0;
                    c2[lane] = (c2[lane] + 128.0) / 255.0;
                }
            }
            Self::Xyz3 | Self::Xyza4 => {
                for lane in 0..4 {
                    c0[lane] /= MAX_XYZ_F32;
                    c1[lane] /= MAX_XYZ_F32;
                    c2[lane] /= MAX_XYZ_F32;
                }
            }
            Self::Cmyk4 => {
                c3 = [
                    f32::from_le_bytes(in_f[3]),
                    f32::from_le_bytes(in_f[ch + 3]),
                    f32::from_le_bytes(in_f[2 * ch + 3]),
                    f32::from_le_bytes(in_f[3 * ch + 3]),
                ];
                for lane in 0..4 {
                    c0[lane] = (f64::from(c0[lane]) / 100.0) as f32;
                    c1[lane] = (f64::from(c1[lane]) / 100.0) as f32;
                    c2[lane] = (f64::from(c2[lane]) / 100.0) as f32;
                    c3[lane] = (f64::from(c3[lane]) / 100.0) as f32;
                }
            }
        }
        (c0, c1, c2, c3)
    }

    #[inline(always)]
    fn unpack_1(self, src_px: &[u8]) -> [f32; 4] {
        let (s, _) = src_px.as_chunks::<4>();
        let v0 = f32::from_le_bytes(s[0]);
        let v1 = f32::from_le_bytes(s[1]);
        let v2 = f32::from_le_bytes(s[2]);
        match self {
            Self::Rgb3 | Self::Rgba4 => [v0, v1, v2, 0.0],
            Self::LabDouble | Self::XyzDouble => {
                // Match the stock double formatter's rounding point exactly.
                let (s, _) = src_px.as_chunks::<8>();
                let [a, b, c] = [s[0], s[1], s[2]].map(f64::from_le_bytes);
                if matches!(self, Self::LabDouble) {
                    [
                        (a / 100.) as f32,
                        ((b + 128.) / 255.) as f32,
                        ((c + 128.) / 255.) as f32,
                        0.,
                    ]
                } else {
                    [a, b, c, 0.].map(|v| (v / MAX_ENCODEABLE_XYZ) as f32)
                }
            }
            Self::Lab3 | Self::Laba4 => {
                [v0 / 100.0, (v1 + 128.0) / 255.0, (v2 + 128.0) / 255.0, 0.0]
            }
            Self::Xyz3 | Self::Xyza4 => [v0 / MAX_XYZ_F32, v1 / MAX_XYZ_F32, v2 / MAX_XYZ_F32, 0.0],
            Self::Cmyk4 => {
                let v3 = f32::from_le_bytes(s[3]);
                [
                    (f64::from(v0) / 100.0) as f32,
                    (f64::from(v1) / 100.0) as f32,
                    (f64::from(v2) / 100.0) as f32,
                    (f64::from(v3) / 100.0) as f32,
                ]
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum FloatPack {
    Rgb3,
    Rgba4,
    Lab3,
    Laba4,
    Xyz3,
    Xyza4,
    /// One, three or four native-endian 16-bit output channels.
    Words(usize),
}

impl FloatPack {
    #[inline(always)]
    const fn channels(self) -> usize {
        match self {
            Self::Rgb3 | Self::Lab3 | Self::Xyz3 => 3,
            Self::Rgba4 | Self::Laba4 | Self::Xyza4 => 4,
            Self::Words(n) => n,
        }
    }

    #[inline(always)]
    const fn pixel_size(self) -> usize {
        match self {
            Self::Words(n) => 2 * n,
            _ => self.channels() * 4,
        }
    }

    #[inline(always)]
    fn pack_4<T: I64x4Bitcast>(
        self,
        token: T,
        c0: [f32; 4],
        c1: [f32; 4],
        c2: [f32; 4],
        c3: [f32; 4],
        dst_chunk: &mut [u8],
    ) {
        let ch = self.channels();
        let (o0, o1, o2) = match self {
            Self::Rgb3 | Self::Rgba4 => (c0, c1, c2),
            Self::Words(n) => {
                for (i, dst) in dst_chunk.chunks_exact_mut(2 * n).enumerate() {
                    self.pack_1([c0[i], c1[i], c2[i], c3[i]], dst);
                }
                return;
            }
            Self::Lab3 | Self::Laba4 => {
                let l = (f64x4::from_array_t(token, c0.map(f64::from))
                    * f64x4::splat_t(token, 100.0))
                .to_array()
                .map(|v| v as f32);
                let a = (f64x4::from_array_t(token, c1.map(f64::from))
                    * f64x4::splat_t(token, 255.0)
                    - f64x4::splat_t(token, 128.0))
                .to_array()
                .map(|v| v as f32);
                let b = (f64x4::from_array_t(token, c2.map(f64::from))
                    * f64x4::splat_t(token, 255.0)
                    - f64x4::splat_t(token, 128.0))
                .to_array()
                .map(|v| v as f32);
                (l, a, b)
            }
            Self::Xyz3 | Self::Xyza4 => (
                c0.map(|v| v * MAX_XYZ_F32),
                c1.map(|v| v * MAX_XYZ_F32),
                c2.map(|v| v * MAX_XYZ_F32),
            ),
        };
        let (out_f, _) = dst_chunk.as_chunks_mut::<4>();
        for lane in 0..4 {
            let base = lane * ch;
            out_f[base] = o0[lane].to_le_bytes();
            out_f[base + 1] = o1[lane].to_le_bytes();
            out_f[base + 2] = o2[lane].to_le_bytes();
        }
    }

    #[inline(always)]
    fn pack_1(self, rgb: [f32; 4], dst_px: &mut [u8]) {
        let (o0, o1, o2) = match self {
            Self::Words(n) => {
                let words = rgb.map(|v| crate::fixed::quick_saturate_word(f64::from(v) * 65535.));
                dst_px.copy_from_slice(bytemuck::cast_slice(&words[..n]));
                return;
            }
            Self::Rgb3 | Self::Rgba4 => (
                (f64::from(rgb[0]) * 1.0) as f32,
                (f64::from(rgb[1]) * 1.0) as f32,
                (f64::from(rgb[2]) * 1.0) as f32,
            ),
            Self::Lab3 | Self::Laba4 => (
                (f64::from(rgb[0]) * 100.0) as f32,
                (f64::from(rgb[1]) * 255.0 - 128.0) as f32,
                (f64::from(rgb[2]) * 255.0 - 128.0) as f32,
            ),
            Self::Xyz3 | Self::Xyza4 => (
                rgb[0] * MAX_XYZ_F32,
                rgb[1] * MAX_XYZ_F32,
                rgb[2] * MAX_XYZ_F32,
            ),
        };
        let (d, _) = dst_px[..12].as_chunks_mut::<4>();
        d[0] = o0.to_le_bytes();
        d[1] = o1.to_le_bytes();
        d[2] = o2.to_le_bytes();
    }
}

#[derive(Clone, Copy)]
enum FastStage<'a> {
    Curves {
        curves: [FastCurve; 3],
        raw: &'a [ToneCurve; 3],
    },
    TabCurves(&'a [ToneCurve; 3]),
    Gray {
        matrix: [f64; 3],
        offset: Option<f64>,
        curve: FastCurve,
        raw: &'a ToneCurve,
    },
    Matrix {
        matrix: [[f64; 3]; 3],
        offset: Option<[f64; 3]>,
    },
    Xyz2Lab,
    Lab2Xyz,
    ClipNegatives,
    Raw3(&'a Stage),
    Raw4(&'a Stage),
    Raw4To3(&'a Stage),
}

struct ExactStageChain<'a> {
    stages: [FastStage<'a>; 12],
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    ink: Option<crate::lut::InkTail<'a>>,
    len: usize,
    cbrt_exp: PowExp,
}

impl<'a> ExactStageChain<'a> {
    fn from_pipeline(pipeline: &'a Pipeline, pack: FloatPack) -> Option<Self> {
        // Float packers may include an extra alpha component outside the pipeline.
        if let FloatPack::Words(n) = pack
            && pipeline.output_channels() as usize != n
        {
            return None;
        }
        let (refs, len) = pipeline.float_stage_chain()?;
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        let ink = match pack {
            FloatPack::Words(3 | 4) => crate::lut::InkTail::from_stages(&refs[..len]),
            _ => None,
        };
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        let len = if ink.is_some() { len - 3 } else { len };
        let mut stages = [FastStage::ClipNegatives; 12];
        let mut has_pow_or_lab = false;
        for i in 0..len {
            stages[i] = match refs[i] {
                FloatStageRef::Curves(raw) => {
                    if let (Some(c0), Some(c1), Some(c2)) = (
                        FastCurve::from_tone_curve(&raw[0]),
                        FastCurve::from_tone_curve(&raw[1]),
                        FastCurve::from_tone_curve(&raw[2]),
                    ) {
                        has_pow_or_lab = true;
                        FastStage::Curves {
                            curves: [c0, c1, c2],
                            raw,
                        }
                    } else {
                        FastStage::TabCurves(raw)
                    }
                }
                FloatStageRef::Gray {
                    matrix,
                    offset,
                    curve,
                } => {
                    has_pow_or_lab = true;
                    FastStage::Gray {
                        matrix,
                        offset,
                        curve: FastCurve::from_tone_curve(curve)?,
                        raw: curve,
                    }
                }
                FloatStageRef::Matrix { matrix, offset } => FastStage::Matrix { matrix, offset },
                FloatStageRef::Xyz2Lab => {
                    has_pow_or_lab = true;
                    FastStage::Xyz2Lab
                }
                FloatStageRef::Lab2Xyz => {
                    has_pow_or_lab = true;
                    FastStage::Lab2Xyz
                }
                FloatStageRef::ClipNegatives => FastStage::ClipNegatives,
                FloatStageRef::Raw3(stage) => FastStage::Raw3(stage),
                FloatStageRef::Raw4(stage) => FastStage::Raw4(stage),
                FloatStageRef::Raw4To3(stage) => FastStage::Raw4To3(stage),
            };
        }
        if !has_pow_or_lab {
            return None;
        }
        let cbrt_exp = PowExp::new(1.0 / 3.0)?;
        Some(Self {
            stages,
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            ink,
            len,
            cbrt_exp,
        })
    }
}

#[cfg(target_arch = "x86_64")]
#[archmage::attune(v3)]
fn eval_rgb16_float_x4_v3(
    token: archmage::X64V3Token,
    cluts: FloatStageCluts<'_>,
    st: &Stage,
    c0: &mut [f32; 4],
    c1: &mut [f32; 4],
    c2: &mut [f32; 4],
) -> bool {
    let Some(clut) = cluts.rgb else {
        return false;
    };
    if !Pipeline::is_clut16_in_float(st) {
        return false;
    }
    let tab = clut.table();
    let padded = tab.len();
    if padded == 0 || !padded.is_power_of_two() {
        return false;
    }
    let mask = padded - 1;
    for lane in 0..4 {
        let in16 = [
            crate::fixed::quick_saturate_word(f64::from(c0[lane]) * 65535.0),
            crate::fixed::quick_saturate_word(f64::from(c1[lane]) * 65535.0),
            crate::fixed::quick_saturate_word(f64::from(c2[lane]) * 65535.0),
        ];
        let out = clut.eval16_vec(token, tab, mask, in16).to_array();
        c0[lane] = (out[0] as u16) as f32 / 65535.0;
        c1[lane] = (out[1] as u16) as f32 / 65535.0;
        c2[lane] = (out[2] as u16) as f32 / 65535.0;
    }
    true
}

#[cfg(target_arch = "aarch64")]
#[archmage::attune(neon)]
fn eval_rgb16_float_x4_neon(
    _token: archmage::NeonToken,
    _cluts: FloatStageCluts<'_>,
    _st: &Stage,
    _c0: &mut [f32; 4],
    _c1: &mut [f32; 4],
    _c2: &mut [f32; 4],
) -> bool {
    false
}

#[cfg(target_arch = "wasm32")]
#[archmage::attune(wasm128)]
fn eval_rgb16_float_x4_wasm128(
    _token: archmage::Wasm128Token,
    _cluts: FloatStageCluts<'_>,
    _st: &Stage,
    _c0: &mut [f32; 4],
    _c1: &mut [f32; 4],
    _c2: &mut [f32; 4],
) -> bool {
    false
}

#[cfg(target_arch = "x86_64")]
#[archmage::attune(v3)]
fn eval_cmyk16_float_x4_v3(
    token: archmage::X64V3Token,
    cluts: FloatStageCluts<'_>,
    st: &Stage,
    c0: &mut [f32; 4],
    c1: &mut [f32; 4],
    c2: &mut [f32; 4],
    c3: &[f32; 4],
) -> bool {
    let Some(clut) = cluts.cmyk else {
        return false;
    };
    if !Pipeline::is_clut16_in_float(st) {
        return false;
    }
    let (tab, padded) = clut.table_and_padded();
    if padded == 0 || !padded.is_power_of_two() || tab.len() <= padded {
        return false;
    }
    let tab0 = &tab[..padded];
    let tab1 = &tab[1..=padded];
    let mask = padded - 1;
    for lane in 0..4 {
        let in16 = [
            crate::fixed::quick_saturate_word(f64::from(c0[lane]) * 65535.0),
            crate::fixed::quick_saturate_word(f64::from(c1[lane]) * 65535.0),
            crate::fixed::quick_saturate_word(f64::from(c2[lane]) * 65535.0),
            crate::fixed::quick_saturate_word(f64::from(c3[lane]) * 65535.0),
        ];
        let out = clut.eval16_vec(token, tab0, tab1, mask, in16).to_array();
        c0[lane] = (out[0] as u16) as f32 / 65535.0;
        c1[lane] = (out[1] as u16) as f32 / 65535.0;
        c2[lane] = (out[2] as u16) as f32 / 65535.0;
    }
    true
}

#[cfg(target_arch = "aarch64")]
#[archmage::attune(neon)]
fn eval_cmyk16_float_x4_neon(
    _token: archmage::NeonToken,
    _cluts: FloatStageCluts<'_>,
    _st: &Stage,
    _c0: &mut [f32; 4],
    _c1: &mut [f32; 4],
    _c2: &mut [f32; 4],
    _c3: &[f32; 4],
) -> bool {
    false
}

#[cfg(target_arch = "wasm32")]
#[archmage::attune(wasm128)]
fn eval_cmyk16_float_x4_wasm128(
    _token: archmage::Wasm128Token,
    _cluts: FloatStageCluts<'_>,
    _st: &Stage,
    _c0: &mut [f32; 4],
    _c1: &mut [f32; 4],
    _c2: &mut [f32; 4],
    _c3: &[f32; 4],
) -> bool {
    false
}

#[derive(Clone, Copy, Default)]
pub(crate) struct FloatStageCluts<'a> {
    #[cfg(target_arch = "x86_64")]
    pub(crate) rgb: Option<&'a crate::packed_rgb_clut::PackedRgbClut>,
    #[cfg(target_arch = "x86_64")]
    pub(crate) cmyk: Option<&'a crate::packed_rgb_clut::PackedCmykClut>,
    #[cfg(not(target_arch = "x86_64"))]
    pub(crate) _marker: core::marker::PhantomData<&'a ()>,
}

#[inline(always)]
fn lab_f_x4<T: I64x4Bitcast>(
    token: T,
    t: f64x4<T>,
    cbrt_exp: PowExp,
    pow_fn: &impl Fn(f64x4<T>, PowExp) -> f64x4<T>,
) -> f64x4<T> {
    let le_lim = t.simd_le(f64x4::splat_t(token, LAB_F_LIMIT));
    let lin = f64x4::splat_t(token, LAB_F_SLOPE) * t + f64x4::splat_t(token, LAB_F_OFFSET);
    if f64x4_to_i64x4(token, le_lim).all_true() {
        return lin;
    }
    let base = f64x4::blend(le_lim, f64x4::splat_t(token, DUMMY_BASE), t);
    let p = pow_fn(base, cbrt_exp);
    f64x4::blend(le_lim, lin, p)
}

#[inline(always)]
fn eval_xyz2lab_x4<T: I64x4Bitcast>(
    token: T,
    cbrt_exp: PowExp,
    c0: &mut [f32; 4],
    c1: &mut [f32; 4],
    c2: &mut [f32; 4],
    pow_fn: &impl Fn(f64x4<T>, PowExp) -> f64x4<T>,
) {
    let adj = f64x4::splat_t(token, MAX_ENCODEABLE_XYZ);
    let wp = d50_xyz();
    let tx = (f64x4::from_array_t(token, c0.map(f64::from)) * adj) / f64x4::splat_t(token, wp.X);
    let ty = (f64x4::from_array_t(token, c1.map(f64::from)) * adj) / f64x4::splat_t(token, wp.Y);
    let tz = (f64x4::from_array_t(token, c2.map(f64::from)) * adj) / f64x4::splat_t(token, wp.Z);

    let fx = lab_f_x4(token, tx, cbrt_exp, pow_fn);
    let fy = lab_f_x4(token, ty, cbrt_exp, pow_fn);
    let fz = lab_f_x4(token, tz, cbrt_exp, pow_fn);

    let l = f64x4::splat_t(token, 116.0) * fy - f64x4::splat_t(token, 16.0);
    let a = f64x4::splat_t(token, 500.0) * (fx - fy);
    let b = f64x4::splat_t(token, 200.0) * (fy - fz);

    let inv_100 = f64x4::splat_t(token, 100.0);
    let off_128 = f64x4::splat_t(token, 128.0);
    let div_255 = f64x4::splat_t(token, 255.0);
    *c0 = (l / inv_100).to_array().map(|v| v as f32);
    *c1 = ((a + off_128) / div_255).to_array().map(|v| v as f32);
    *c2 = ((b + off_128) / div_255).to_array().map(|v| v as f32);
}

#[inline(always)]
fn lab_f1_x4<T: I64x4Bitcast>(token: T, t: f64x4<T>) -> f64x4<T> {
    let le_lim = t.simd_le(f64x4::splat_t(token, LAB_F1_LIMIT));
    let lin = f64x4::splat_t(token, LAB_F1_SLOPE) * (t - f64x4::splat_t(token, LAB_F_OFFSET));
    let cub = (t * t) * t;
    f64x4::blend(le_lim, lin, cub)
}

#[inline(always)]
fn eval_lab2xyz_x4<T: I64x4Bitcast>(
    token: T,
    c0: &mut [f32; 4],
    c1: &mut [f32; 4],
    c2: &mut [f32; 4],
) {
    let l = f64x4::from_array_t(token, c0.map(f64::from)) * f64x4::splat_t(token, 100.0);
    let a = f64x4::from_array_t(token, c1.map(f64::from)) * f64x4::splat_t(token, 255.0)
        - f64x4::splat_t(token, 128.0);
    let b = f64x4::from_array_t(token, c2.map(f64::from)) * f64x4::splat_t(token, 255.0)
        - f64x4::splat_t(token, 128.0);

    let y = (l + f64x4::splat_t(token, 16.0)) / f64x4::splat_t(token, 116.0);
    let x = y + f64x4::splat_t(token, 0.002) * a;
    let z = y - f64x4::splat_t(token, 0.005) * b;

    let wp = d50_xyz();
    let adj = f64x4::splat_t(token, MAX_ENCODEABLE_XYZ);
    let xyz_x = lab_f1_x4(token, x) * f64x4::splat_t(token, wp.X);
    let xyz_y = lab_f1_x4(token, y) * f64x4::splat_t(token, wp.Y);
    let xyz_z = lab_f1_x4(token, z) * f64x4::splat_t(token, wp.Z);

    *c0 = (xyz_x / adj).to_array().map(|v| v as f32);
    *c1 = (xyz_y / adj).to_array().map(|v| v as f32);
    *c2 = (xyz_z / adj).to_array().map(|v| v as f32);
}

#[inline(always)]
fn eval_matrix_x4<T: I64x4Bitcast>(
    token: T,
    m: [[f64; 3]; 3],
    offset: Option<[f64; 3]>,
    c0: &mut [f32; 4],
    c1: &mut [f32; 4],
    c2: &mut [f32; 4],
) {
    let zero_v = f64x4::zero_t(token);
    let x = f64x4::from_array_t(token, c0.map(f64::from));
    let y = f64x4::from_array_t(token, c1.map(f64::from));
    let z = f64x4::from_array_t(token, c2.map(f64::from));

    let mut o0 = ((zero_v + x * f64x4::splat_t(token, m[0][0]))
        + y * f64x4::splat_t(token, m[0][1]))
        + z * f64x4::splat_t(token, m[0][2]);
    let mut o1 = ((zero_v + x * f64x4::splat_t(token, m[1][0]))
        + y * f64x4::splat_t(token, m[1][1]))
        + z * f64x4::splat_t(token, m[1][2]);
    let mut o2 = ((zero_v + x * f64x4::splat_t(token, m[2][0]))
        + y * f64x4::splat_t(token, m[2][1]))
        + z * f64x4::splat_t(token, m[2][2]);
    if let Some([f0, f1, f2]) = offset {
        o0 += f64x4::splat_t(token, f0);
        o1 += f64x4::splat_t(token, f1);
        o2 += f64x4::splat_t(token, f2);
    }
    *c0 = o0.to_array().map(|v| v as f32);
    *c1 = o1.to_array().map(|v| v as f32);
    *c2 = o2.to_array().map(|v| v as f32);
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn eval_stage_chain_rows<T: I64x4Bitcast + I32x4Backend>(
    token: T,
    chain: &ExactStageChain<'_>,
    pipeline: &Pipeline,
    unpack: FloatUnpack,
    pack: FloatPack,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    pow_fn: impl Fn(f64x4<T>, PowExp) -> f64x4<T>,
    clut3_fn: impl Fn(&Stage, &mut [f32; 4], &mut [f32; 4], &mut [f32; 4]) -> bool,
    clut4_fn: impl Fn(&Stage, &mut [f32; 4], &mut [f32; 4], &mut [f32; 4], &[f32; 4]) -> bool,
) {
    let in_bytes = unpack.pixel_size();
    let out_bytes = pack.pixel_size();
    let in_row_bytes = ppl as usize * in_bytes;
    let out_row_bytes = ppl as usize * out_bytes;
    let stages = &chain.stages[..chain.len];

    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let src_row = &input[i..i + in_row_bytes];
        let dst_row = &mut output[o..o + out_row_bytes];

        let mut src_chunks = src_row.chunks_exact(in_bytes * 4);
        let mut dst_chunks = dst_row.chunks_exact_mut(out_bytes * 4);

        for (src_c, dst_c) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
            let (mut c0, mut c1, mut c2, mut c3) = unpack.unpack_4(src_c);
            for stage in stages {
                match *stage {
                    FastStage::Curves { curves, raw } => {
                        c0 = eval_curve_x4(token, curves[0], &raw[0], c0, &pow_fn);
                        c1 = eval_curve_x4(token, curves[1], &raw[1], c1, &pow_fn);
                        c2 = eval_curve_x4(token, curves[2], &raw[2], c2, &pow_fn);
                    }
                    FastStage::TabCurves(raw) => {
                        for lane in 0..4 {
                            c0[lane] = raw[0].eval_float(c0[lane]);
                            c1[lane] = raw[1].eval_float(c1[lane]);
                            c2[lane] = raw[2].eval_float(c2[lane]);
                        }
                    }
                    FastStage::Gray {
                        matrix,
                        offset,
                        curve,
                        raw,
                    } => {
                        let mut v = f64x4::zero_t(token);
                        for (ch, factor) in [c0, c1, c2].into_iter().zip(matrix) {
                            v += f64x4::from_array_t(token, ch.map(f64::from))
                                * f64x4::splat_t(token, factor);
                        }
                        if let Some(off) = offset {
                            v += f64x4::splat_t(token, off);
                        }
                        c0 = eval_curve_x4(
                            token,
                            curve,
                            raw,
                            v.to_array().map(|x| x as f32),
                            &pow_fn,
                        );
                    }
                    FastStage::Matrix { matrix, offset } => {
                        eval_matrix_x4(token, matrix, offset, &mut c0, &mut c1, &mut c2);
                    }
                    FastStage::Xyz2Lab => {
                        eval_xyz2lab_x4(token, chain.cbrt_exp, &mut c0, &mut c1, &mut c2, &pow_fn);
                    }
                    FastStage::Lab2Xyz => {
                        eval_lab2xyz_x4(token, &mut c0, &mut c1, &mut c2);
                    }
                    FastStage::ClipNegatives => {
                        for v in &mut c0 {
                            if *v < 0.0 {
                                *v = 0.0;
                            }
                        }
                        for v in &mut c1 {
                            if *v < 0.0 {
                                *v = 0.0;
                            }
                        }
                        for v in &mut c2 {
                            if *v < 0.0 {
                                *v = 0.0;
                            }
                        }
                    }
                    FastStage::Raw3(st) => {
                        if clut3_fn(st, &mut c0, &mut c1, &mut c2) {
                            continue;
                        }
                        let mut out_px = [0.0f32; 3];
                        for lane in 0..4 {
                            let in_px = [c0[lane], c1[lane], c2[lane]];
                            (st.eval_ptr)(&in_px, &mut out_px, st);
                            c0[lane] = out_px[0];
                            c1[lane] = out_px[1];
                            c2[lane] = out_px[2];
                        }
                    }
                    FastStage::Raw4(st) => {
                        let mut out_px = [0.0f32; 4];
                        for lane in 0..4 {
                            let in_px = [c0[lane], c1[lane], c2[lane], c3[lane]];
                            (st.eval_ptr)(&in_px, &mut out_px, st);
                            c0[lane] = out_px[0];
                            c1[lane] = out_px[1];
                            c2[lane] = out_px[2];
                            c3[lane] = out_px[3];
                        }
                    }
                    FastStage::Raw4To3(st) => {
                        if clut4_fn(st, &mut c0, &mut c1, &mut c2, &c3) {
                            continue;
                        }
                        let mut out_px = [0.0f32; 3];
                        for lane in 0..4 {
                            let in_px = [c0[lane], c1[lane], c2[lane], c3[lane]];
                            (st.eval_ptr)(&in_px, &mut out_px, st);
                            c0[lane] = out_px[0];
                            c1[lane] = out_px[1];
                            c2[lane] = out_px[2];
                        }
                    }
                }
            }
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            if let Some(ink) = &chain.ink {
                for i in 0..4 {
                    let pixel = [c0[i], c1[i], c2[i]];
                    if out_bytes == 6 {
                        dst_c.as_chunks_mut::<6>().0[i] =
                            bytemuck::cast(ink.eval::<3>(token, pixel));
                    } else {
                        dst_c.as_chunks_mut::<8>().0[i] =
                            bytemuck::cast(ink.eval::<4>(token, pixel));
                    }
                }
                continue;
            }
            pack.pack_4(token, c0, c1, c2, c3, dst_c);
        }

        eval_float_tail(
            pipeline,
            unpack,
            pack,
            src_chunks.remainder(),
            dst_chunks.into_remainder(),
        );
    }
}

#[allow(clippy::too_many_arguments)]
#[attune(_v3_t, _neon_t, _wasm128_t, -_scalar_t)]
fn run_stage_chain(
    token: Token,
    chain: &ExactStageChain<'_>,
    pipeline: &Pipeline,
    cluts: FloatStageCluts<'_>,
    unpack: FloatUnpack,
    pack: FloatPack,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) -> bool {
    eval_stage_chain_rows(
        token,
        chain,
        pipeline,
        unpack,
        pack,
        input,
        output,
        ppl,
        lines,
        stride,
        |x, e| attuned!(pow_x4(Token, x, e), [_v3, _neon, _wasm128]),
        |st, c0, c1, c2| {
            attuned!(
                eval_rgb16_float_x4(Token, cluts, st, c0, c1, c2),
                [_v3, _neon, _wasm128]
            )
        },
        |st, c0, c1, c2, c3| {
            attuned!(
                eval_cmyk16_float_x4(Token, cluts, st, c0, c1, c2, c3),
                [_v3, _neon, _wasm128]
            )
        },
    );
    true
}

#[allow(clippy::too_many_arguments)]
fn run_stage_chain_scalar_t(
    _token: ScalarToken,
    _chain: &ExactStageChain<'_>,
    _pipeline: &Pipeline,
    _cluts: FloatStageCluts<'_>,
    _unpack: FloatUnpack,
    _pack: FloatPack,
    _input: &[u8],
    _output: &mut [u8],
    _ppl: u32,
    _lines: u32,
    _stride: &Stride,
) -> bool {
    false
}

/// Keep short rows and the remainder on the compact scalar evaluator.
#[inline]
fn eval_float_tail(
    pipeline: &Pipeline,
    unpack: FloatUnpack,
    pack: FloatPack,
    input: &[u8],
    output: &mut [u8],
) {
    for (src_px, dst_px) in input
        .chunks_exact(unpack.pixel_size())
        .zip(output.chunks_exact_mut(pack.pixel_size()))
    {
        let pixel = unpack.unpack_1(src_px);
        let mut out = [0.0f32; 4];
        pipeline.eval_float_compact(&pixel, &mut out);
        pack.pack_1(out, dst_px);
    }
}

/// Evaluate an exact float stage chain (RGB/CMYK/XYZ/Lab
/// with CLUTs, parametric/tabulated curves, matrices, `XYZ2Lab`, `Lab2XYZ`,
/// and negative clipping) using 4-lane SIMD `pow`, returning `true` if handled.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_packed_float_stage_chain(
    pipeline: &Pipeline,
    cluts: FloatStageCluts<'_>,
    unpack: FloatUnpack,
    pack: FloatPack,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) -> bool {
    if ppl < 4 && matches!(pack, FloatPack::Words(_)) {
        for row in 0..lines as usize {
            let i = row * stride.bytes_per_line_in as usize;
            let o = row * stride.bytes_per_line_out as usize;
            eval_float_tail(
                pipeline,
                unpack,
                pack,
                &input[i..i + ppl as usize * unpack.pixel_size()],
                &mut output[o..o + ppl as usize * pack.pixel_size()],
            );
        }
        return true;
    }
    // Word outputs share the packed integer backend's process-wide override.
    #[cfg(target_arch = "x86_64")]
    if matches!(pack, FloatPack::Words(_)) && crate::intrp::x64v3_cached().is_none() {
        return false;
    }
    let Some(chain) = ExactStageChain::from_pipeline(pipeline, pack) else {
        return false;
    };
    attuned!(run_stage_chain(
        &chain, pipeline, cluts, unpack, pack, input, output, ppl, lines, stride
    ))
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
    fn eval_pow_x4_fma_for_test(token: Token, xs: [f64; 4], exp: PowExp) -> [f64; 4] {
        pow_x4_fma_generic::<_, FusedFma, SoftFallback>(token, f64x4::from_array_t(token, xs), exp)
            .to_array()
    }

    #[attune(_*_t)]
    fn eval_pow_x4_nofma_for_test(token: Token, xs: [f64; 4], exp: PowExp) -> [f64; 4] {
        pow_x4_nofma_generic(token, f64x4::from_array_t(token, xs), exp).to_array()
    }

    #[test]
    fn pow_x4_bit_exact_to_scalar() {
        let scalar_uses_fma_oracle = cfg!(any(
            feature = "precise-portable",
            target_arch = "aarch64",
            target_feature = "fma"
        )) || {
            #[cfg(target_arch = "x86_64")]
            {
                archmage::X64V3Token::summon().is_some()
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                false
            }
        };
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
                let got_fma = attuned!(eval_pow_x4_fma_for_test(xs, exp));
                let got_fma_scalar_tok = eval_pow_x4_fma_for_test_scalar_t(ScalarToken, xs, exp);
                let got_nofma = attuned!(eval_pow_x4_nofma_for_test(xs, exp));
                for lane in 0..4 {
                    let want_soft = crate::math_zen::pow_fma_soft(xs[lane], y);
                    assert_eq!(
                        got_fma[lane].to_bits(),
                        want_soft.to_bits(),
                        "FMA edge mismatch vs soft FMA for pow({:?}, {:?})",
                        xs[lane],
                        y
                    );
                    assert_eq!(
                        got_fma_scalar_tok[lane].to_bits(),
                        want_soft.to_bits(),
                        "ScalarToken fused FMA edge mismatch vs soft FMA for pow({:?}, {:?})",
                        xs[lane],
                        y
                    );
                    if scalar_uses_fma_oracle {
                        let want_scalar = pow(xs[lane], y);
                        assert_eq!(
                            got_fma[lane].to_bits(),
                            want_scalar.to_bits(),
                            "FMA edge mismatch vs scalar pow({:?}, {:?})",
                            xs[lane],
                            y
                        );
                    }
                    let want_nofma = crate::math_zen::pow_nofma(xs[lane], y);
                    assert_eq!(
                        got_nofma[lane].to_bits(),
                        want_nofma.to_bits(),
                        "non-FMA edge mismatch for pow({:?}, {:?})",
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
                let got_fma = attuned!(eval_pow_x4_fma_for_test(xs, exp));
                let got_nofma = attuned!(eval_pow_x4_nofma_for_test(xs, exp));
                for lane in 0..4 {
                    let want_soft = crate::math_zen::pow_fma_soft(xs[lane], y);
                    assert_eq!(
                        got_fma[lane].to_bits(),
                        want_soft.to_bits(),
                        "FMA random mismatch vs soft FMA for pow({:016x}, {:016x})",
                        xs[lane].to_bits(),
                        y.to_bits()
                    );
                    if scalar_uses_fma_oracle {
                        let want_scalar = pow(xs[lane], y);
                        assert_eq!(
                            got_fma[lane].to_bits(),
                            want_scalar.to_bits(),
                            "FMA random mismatch vs scalar pow({:016x}, {:016x})",
                            xs[lane].to_bits(),
                            y.to_bits()
                        );
                    }
                    let want_nofma = crate::math_zen::pow_nofma(xs[lane], y);
                    assert_eq!(
                        got_nofma[lane].to_bits(),
                        want_nofma.to_bits(),
                        "non-FMA random mismatch for pow({:016x}, {:016x})",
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

    fn verify_stage_chain_bit_exact(
        name: &str,
        pipe: &Pipeline,
        unpack: FloatUnpack,
        pack: FloatPack,
        scale: f32,
    ) {
        assert!(
            ExactStageChain::from_pipeline(pipe, pack).is_some(),
            "{name}: expected ExactStageChain to accept pipeline"
        );
        let in_ch = unpack.channels();
        let component_bytes = unpack.pixel_size() / in_ch;
        let edge_vals: &[f32] = &[
            0.0,
            -0.0,
            1.0,
            -1.0,
            -0.25,
            1.5,
            0.04045,
            0.008856452,
            f32::from_bits(0.008856452f32.to_bits() - 1),
            0.20689656,
            f32::from_bits(0.20689656f32.to_bits() - 1),
            50.0,
            100.0,
            -128.0,
            127.0,
            f32::from_bits(1),
            f32::MIN_POSITIVE,
            1e10,
            MINUS_INF,
            PLUS_INF,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            f32::from_bits(0x7f80_0001),
        ];
        let mut seed = 0x0123_4567_89ab_cdefu64;
        for &(ppl, lines, pad_in, pad_out) in &[
            (0u32, 1u32, 0u32, 0u32),
            (1, 2, 0, 0),
            (3, 2, 4, 8),
            (4, 1, 0, 0),
            (5, 3, 12, 16),
            (13, 2, 8, 4),
            (257, 2, 0, 12),
        ] {
            let in_row_bytes = ppl as usize * unpack.pixel_size();
            let out_row_bytes = ppl as usize * pack.pixel_size();
            let stride = Stride {
                bytes_per_line_in: in_row_bytes as u32 + pad_in,
                bytes_per_line_out: out_row_bytes as u32 + pad_out,
                bytes_per_plane_in: 0,
                bytes_per_plane_out: 0,
            };
            let mut input = vec![0x3cu8; lines as usize * stride.bytes_per_line_in as usize];
            for row in 0..lines as usize {
                let base = row * stride.bytes_per_line_in as usize;
                for px in 0..ppl as usize {
                    for c in 0..in_ch {
                        let idx = row * ppl as usize * in_ch + px * in_ch + c;
                        let v = if idx < edge_vals.len() * 3 {
                            edge_vals[(idx + c * 7) % edge_vals.len()]
                        } else {
                            let r = splitmix64(&mut seed);
                            ((((r >> 40) as f32) / 16_777_216.0) * 2.0 - 0.5) * scale
                        };
                        let off = base + (px * in_ch + c) * component_bytes;
                        if component_bytes == 8 {
                            input[off..off + 8].copy_from_slice(&f64::from(v).to_le_bytes());
                        } else {
                            input[off..off + 4].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                }
            }
            let init = vec![0xc3u8; lines as usize * stride.bytes_per_line_out as usize];
            let mut out_simd = init.clone();
            let mut out_scalar = init;

            // Scalar reference matching unpack_1 -> eval_float_compact -> pack_1.
            for row in 0..lines as usize {
                let i = row * stride.bytes_per_line_in as usize;
                let o = row * stride.bytes_per_line_out as usize;
                for (src_px, dst_px) in input[i..i + in_row_bytes]
                    .chunks_exact(unpack.pixel_size())
                    .zip(out_scalar[o..o + out_row_bytes].chunks_exact_mut(pack.pixel_size()))
                {
                    let px = unpack.unpack_1(src_px);
                    let mut rgb = [0.0f32; 4];
                    pipe.eval_float_compact(&px, &mut rgb);
                    pack.pack_1(rgb, dst_px);
                }
            }

            let handled = try_packed_float_stage_chain(
                pipe,
                FloatStageCluts::default(),
                unpack,
                pack,
                &input,
                &mut out_simd,
                ppl,
                lines,
                &stride,
            );
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            if matches!(pack, FloatPack::Words(_)) {
                assert_eq!(
                    handled,
                    ppl < 4 || crate::packed_rgb_clut::token().is_some(),
                    "{name}: word batches must respect the selected SIMD backend"
                );
                if !handled {
                    assert!(out_simd.iter().all(|&byte| byte == 0xc3));
                }
            }
            if handled {
                // Compare pixel-by-pixel treating any two quiet NaNs as equal only
                // if their exact bit patterns match (stricter: exact byte equality!).
                assert_eq!(
                    out_simd, out_scalar,
                    "{name} ppl={ppl} lines={lines} pad=({pad_in},{pad_out}): SIMD != scalar"
                );
            }
        }
    }

    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    ))]
    #[test]
    fn stage_chain_separation_matches_scalar_with_and_without_tabulated_curves() {
        use crate::gamma::{build_gamma, build_tabulated_tone_curve16};
        use crate::lut::{stage_alloc_clut16bit, stage_alloc_xyz2lab};
        let points = [0, 32768, 200, 65535];
        let curve = build_tabulated_tone_curve16(None, points.len() as u32, Some(&points)).unwrap();
        let gamma = build_gamma(None, 1.8).unwrap();
        let mut seed = 314159u64;
        let table: Vec<u16> = (0..4 * 5 * 5 * 5)
            .map(|_| splitmix64(&mut seed) as u16)
            .collect();
        for n in [3, 4] {
            let pack = FloatPack::Words(n);
            for (last, tabulated) in [(&curve, true), (&gamma, false)] {
                let mut pipe = pipeline_alloc(None, 3, n as u32).unwrap();
                for stage in [
                    stage_alloc_xyz2lab(None),
                    stage_alloc_tone_curves(None, 3, Some(&[&curve; 3])).unwrap(),
                    stage_alloc_clut16bit(None, 5, 3, n as u32, Some(&table[..125 * n])).unwrap(),
                    stage_alloc_tone_curves(None, n as u32, Some(&[last; 4][..n])).unwrap(),
                ] {
                    assert!(pipe.insert_stage(StageLoc::AtEnd, stage));
                }
                assert_eq!(
                    ExactStageChain::from_pipeline(&pipe, pack)
                        .unwrap()
                        .ink
                        .is_some(),
                    tabulated
                );
                verify_stage_chain_bit_exact(
                    "xyz_to_ink16",
                    &pipe,
                    FloatUnpack::XyzDouble,
                    pack,
                    1.,
                );
                if n == 3 {
                    assert!(
                        ExactStageChain::from_pipeline(&pipe, FloatPack::Rgb3)
                            .unwrap()
                            .ink
                            .is_none()
                    );
                    verify_stage_chain_bit_exact(
                        "xyz_to_rgb_float",
                        &pipe,
                        FloatUnpack::Xyz3,
                        FloatPack::Rgb3,
                        1.,
                    );
                }
            }
        }
    }

    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    ))]
    #[test]
    fn stage_chain_gray_matrix_with_and_without_offset_matches_scalar() {
        let gamma = build_parametric_tone_curve(None, -1, &[2.2]).unwrap();
        for offset in [None, Some([0.015625])] {
            let mut pipe = pipeline_alloc(None, 3, 1).unwrap();
            let matrix = stage_alloc_matrix(
                None,
                1,
                3,
                &[0.125, 0.8125, -0.0625],
                offset.as_ref().map(<[_; 1]>::as_slice),
            )
            .unwrap();
            assert!(pipe.insert_stage(StageLoc::AtEnd, matrix));
            assert!(ExactStageChain::from_pipeline(&pipe, FloatPack::Words(1)).is_none());
            let curve = stage_alloc_tone_curves(None, 1, Some(&[&gamma])).unwrap();
            assert!(pipe.insert_stage(StageLoc::AtEnd, curve));
            verify_stage_chain_bit_exact(
                "xyz_to_gray16",
                &pipe,
                FloatUnpack::XyzDouble,
                FloatPack::Words(1),
                1.,
            );
        }
    }

    #[test]
    fn stage_chain_simd_matches_scalar_for_lab_and_xyz() {
        use crate::lut::{
            stage_alloc_lab_v4_to_v2, stage_alloc_lab2xyz, stage_alloc_xyz2lab,
            stage_clip_negatives,
        };
        let srgb_p = [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045];
        let t4 = build_parametric_tone_curve(None, 4, &srgb_p).unwrap();
        let tm4 = build_parametric_tone_curve(None, -4, &srgb_p).unwrap();
        let srgb_to_xyz = [
            0.4360747, 0.3850649, 0.1430804, 0.2225045, 0.7168786, 0.0606169, 0.0139322, 0.0971045,
            0.7141733,
        ];
        let xyz_to_srgb = [
            3.1338561, -1.6168667, -0.4906146, -0.9787684, 1.9161415, 0.0334540, 0.0719453,
            -0.2289914, 1.4052427,
        ];

        // 1. sRGB RGB_FLT -> Lab4 LAB_FLT (Curves -> Matrix -> Xyz2Lab) + RGBA -> LABA
        let mut p_rgb_lab = pipeline_alloc(None, 3, 3).unwrap();
        assert!(p_rgb_lab.insert_stage(
            StageLoc::AtEnd,
            stage_alloc_tone_curves(None, 3, Some(&[&t4, &t4, &t4])).unwrap(),
        ));
        assert!(p_rgb_lab.insert_stage(
            StageLoc::AtEnd,
            stage_alloc_matrix(None, 3, 3, &srgb_to_xyz, None).unwrap(),
        ));
        assert!(p_rgb_lab.insert_stage(StageLoc::AtEnd, stage_alloc_xyz2lab(None)));
        verify_stage_chain_bit_exact(
            "srgb_to_lab4",
            &p_rgb_lab,
            FloatUnpack::Rgb3,
            FloatPack::Lab3,
            1.0,
        );
        verify_stage_chain_bit_exact(
            "srgba_to_laba4",
            &p_rgb_lab,
            FloatUnpack::Rgba4,
            FloatPack::Laba4,
            1.0,
        );

        // 2. sRGB RGB_FLT -> Lab2 LAB_FLT with ClipNegatives (5 stages)
        let mut p_rgb_lab2 = p_rgb_lab.clone();
        assert!(p_rgb_lab2.insert_stage(StageLoc::AtEnd, stage_clip_negatives(None, 3)));
        assert!(p_rgb_lab2.insert_stage(StageLoc::AtEnd, stage_alloc_lab_v4_to_v2(None).unwrap()));
        verify_stage_chain_bit_exact(
            "srgb_to_lab2_clipped",
            &p_rgb_lab2,
            FloatUnpack::Rgb3,
            FloatPack::Lab3,
            1.0,
        );

        // 3. Lab4 LAB_FLT -> sRGB RGB_FLT (Lab2Xyz -> Matrix -> Curves)
        let mut p_lab_rgb = pipeline_alloc(None, 3, 3).unwrap();
        assert!(p_lab_rgb.insert_stage(StageLoc::AtEnd, stage_alloc_lab2xyz(None)));
        assert!(p_lab_rgb.insert_stage(
            StageLoc::AtEnd,
            stage_alloc_matrix(None, 3, 3, &xyz_to_srgb, Some(&[0.001, -0.002, 0.003])).unwrap(),
        ));
        assert!(p_lab_rgb.insert_stage(
            StageLoc::AtEnd,
            stage_alloc_tone_curves(None, 3, Some(&[&tm4, &tm4, &tm4])).unwrap(),
        ));
        verify_stage_chain_bit_exact(
            "lab4_to_srgb",
            &p_lab_rgb,
            FloatUnpack::Lab3,
            FloatPack::Rgb3,
            100.0,
        );
        #[cfg(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_endian = "little")
        ))]
        verify_stage_chain_bit_exact(
            "lab_double_to_rgb16",
            &p_lab_rgb,
            FloatUnpack::LabDouble,
            FloatPack::Words(3),
            100.0,
        );
        verify_stage_chain_bit_exact(
            "laba4_to_srgba",
            &p_lab_rgb,
            FloatUnpack::Laba4,
            FloatPack::Rgba4,
            100.0,
        );

        // 4. XYZ_FLT -> LAB_FLT and LAB_FLT -> XYZ_FLT
        let mut p_xyz_lab = pipeline_alloc(None, 3, 3).unwrap();
        assert!(p_xyz_lab.insert_stage(StageLoc::AtEnd, stage_alloc_xyz2lab(None)));
        verify_stage_chain_bit_exact(
            "xyz_to_lab4",
            &p_xyz_lab,
            FloatUnpack::Xyz3,
            FloatPack::Lab3,
            1.0,
        );
        let mut p_lab_xyz = pipeline_alloc(None, 3, 3).unwrap();
        assert!(p_lab_xyz.insert_stage(StageLoc::AtEnd, stage_alloc_lab2xyz(None)));
        verify_stage_chain_bit_exact(
            "lab4_to_xyz",
            &p_lab_xyz,
            FloatUnpack::Lab3,
            FloatPack::Xyz3,
            100.0,
        );
    }
}
