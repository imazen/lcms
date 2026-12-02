//! Deterministic, table-driven `f64` `pow`, `exp`, `exp2`, `log`, and `log2`
//! in safe Rust (`#![forbid(unsafe_code)]`).
//!
//! Ported from Arm Optimized Routines (`ARM-software/optimized-routines`,
//! `math/scalar/ha/{pow,exp,exp2,log,log2}.c` and `math/scalar/math_err.c`),
//! non-FMA (`HAVE_FAST_FMA = 0`), non-`TOINT_INTRINSICS` (`Shift = 0x1.8p52`),
//! `WANT_ERRNO = 0`, IEEE-754 round-to-nearest-even configuration.
//!
//! Because Rust never contracts `a * b + c` into FMA and every operation here
//! is standard IEEE-754 `f64` arithmetic or integer bit manipulation, every
//! target (x86-64, aarch64, i686, Windows, macOS, wasm32) produces identical
//! bits.
//!
//! Documented worst-case errors (Arm Optimized Routines, non-FMA, RNE):
//! - `pow`:  <= 0.54 ULP
//! - `exp`:  <= 0.511 ULP
//! - `exp2`: <= 0.511 ULP
//! - `log`:  <= 0.52 ULP
//! - `log2`: <= 0.55 ULP
//!
//! Copyright (c) 2018-2026, Arm Limited.
//! SPDX-License-Identifier: MIT OR Apache-2.0 WITH LLVM-exception

#![forbid(unsafe_code)]

use crate::math_zen_tables::{
    EXP_INVLN2N, EXP_NEGLN2HIN, EXP_NEGLN2LON, EXP_POLY, EXP_SHIFT, EXP_TAB, EXP2_POLY, EXP2_SHIFT,
    LOG_LN2HI, LOG_LN2LO, LOG_POLY, LOG_POLY1, LOG_TAB, LOG2_INVLN2HI, LOG2_INVLN2LO, LOG2_POLY,
    LOG2_POLY1, LOG2_TAB, POW_LOG_LN2HI, POW_LOG_LN2LO, POW_LOG_POLY, POW_LOG_TAB,
};

pub(crate) const POW_LOG_OFF: u64 = 0x3fe6_9555_0000_0000;
const LOG_OFF: u64 = 0x3fe6_0000_0000_0000;
const SIGN_BIAS: u32 = 0x800 << 7; // 0x4_0000
const INF_BITS: u64 = f64::INFINITY.to_bits();
const NEG_INF_BITS: u64 = f64::NEG_INFINITY.to_bits();
const ONE_BITS: u64 = 1.0_f64.to_bits();
const SCALE_UP_52: f64 = f64::from_bits(0x4330_0000_0000_0000); // 0x1p52
const SCALE_UP_27: f64 = f64::from_bits(0x41a0_0000_0000_0000); // 0x1p27
const SCALE_UP_1009: f64 = f64::from_bits(0x7f00_0000_0000_0000); // 0x1p1009
const SCALE_DOWN_1022: f64 = f64::from_bits(0x0010_0000_0000_0000); // 0x1p-1022

// Deterministic negative quiet NaN matching x86-64 `0.0 / 0.0` and
// `crate::types::domain_nan()` across all ISAs (aarch64 hardware `0.0 / 0.0`
// otherwise produces positive quiet NaN `0x7ff8_0000_0000_0000`).
const DOMAIN_NAN: f64 = f64::from_bits(0xfff8_0000_0000_0000);

#[inline(always)]
pub(crate) fn top12(x: f64) -> u32 {
    (x.to_bits() >> 52) as u32
}

#[inline(always)]
fn top16(x: f64) -> u32 {
    (x.to_bits() >> 48) as u32
}

/// Returns 0 if not an integer, 1 if an odd integer, 2 if an even integer.
/// Input must be the bit pattern of a non-zero finite `f64`.
#[inline(always)]
fn checkint(iy: u64) -> i32 {
    let e = ((iy >> 52) & 0x7ff) as i32;
    if e < 0x3ff {
        return 0;
    }
    if e > 0x3ff + 52 {
        return 2;
    }
    let shift = (0x3ff + 52 - e) as u32;
    if (iy & ((1u64 << shift) - 1)) != 0 {
        return 0;
    }
    if (iy & (1u64 << shift)) != 0 { 1 } else { 2 }
}

/// True if `i` is the bit representation of `±0.0`, `±inf`, or `NaN`.
#[inline(always)]
fn zeroinfnan(i: u64) -> bool {
    i.wrapping_mul(2).wrapping_sub(1) >= INF_BITS.wrapping_mul(2).wrapping_sub(1)
}

/// True if `x` is an IEEE-754-2008 signaling NaN.
#[inline(always)]
fn issignaling(x: f64) -> bool {
    let ix = x.to_bits();
    (ix ^ 0x0008_0000_0000_0000).wrapping_mul(2) > 0xfff0_0000_0000_0000
}

#[cold]
#[inline(never)]
fn math_uflow(sign: u32) -> f64 {
    if sign != 0 { -0.0 } else { 0.0 }
}

#[cold]
#[inline(never)]
fn math_oflow(sign: u32) -> f64 {
    if sign != 0 {
        f64::NEG_INFINITY
    } else {
        f64::INFINITY
    }
}

#[cold]
#[inline(never)]
fn math_divzero(sign: u32) -> f64 {
    if sign != 0 {
        f64::NEG_INFINITY
    } else {
        f64::INFINITY
    }
}

#[cold]
#[inline(never)]
fn math_invalid(x: f64) -> f64 {
    if x.is_nan() { x + x } else { DOMAIN_NAN }
}

// ---------------------------------------------------------------------------
// pow(x, y)
// ---------------------------------------------------------------------------

/// Compute `y + tail = log(x)` where `y` is the rounded result and `tail`
/// carries ~15 additional bits of precision. `ix` is the bit representation
/// of `|x|`, with subnormals pre-normalized into the sign bit.
#[inline(always)]
fn pow_log_inline(ix: u64) -> (f64, f64) {
    let tmp = ix.wrapping_sub(POW_LOG_OFF);
    let i = ((tmp >> (52 - 7)) & 127) as usize;
    let k = (tmp as i64) >> 52; // arithmetic shift
    let iz = ix.wrapping_sub(tmp & (0xfffu64 << 52));
    let z = f64::from_bits(iz);
    let kd = k as f64;

    let tab = POW_LOG_TAB[i];
    let invc = tab.invc;
    let logc = tab.logc;
    let logctail = tab.logctail;

    // Non-FMA split: rhi, rlo, and rhi*rhi are exact and |rlo| <= |r|.
    let zhi = f64::from_bits(iz.wrapping_add(1u64 << 31) & (!0u64 << 32));
    let zlo = z - zhi;
    let rhi = zhi * invc - 1.0;
    let rlo = zlo * invc;
    let r = rhi + rlo;

    let t1 = kd * POW_LOG_LN2HI + logc;
    let t2 = t1 + r;
    let lo1 = kd * POW_LOG_LN2LO + logctail;
    let lo2 = t1 - t2 + r;

    let ar = POW_LOG_POLY[0] * r; // POW_LOG_POLY[0] == -0.5
    let ar2 = r * ar;
    let ar3 = r * ar2;

    let arhi = POW_LOG_POLY[0] * rhi;
    let arhi2 = rhi * arhi;
    let hi = t2 + arhi2;
    let lo3 = rlo * (ar + arhi);
    let lo4 = t2 - hi + arhi2;

    let p = ar3
        * (POW_LOG_POLY[1]
            + r * POW_LOG_POLY[2]
            + ar2
                * (POW_LOG_POLY[3]
                    + r * POW_LOG_POLY[4]
                    + ar2 * (POW_LOG_POLY[5] + r * POW_LOG_POLY[6])));
    let lo = lo1 + lo2 + lo3 + lo4 + p;
    let y = hi + lo;
    let tail = hi - y + lo;
    (y, tail)
}

#[cold]
#[inline(never)]
fn pow_exp_specialcase(tmp: f64, mut sbits: u64, ki: u64) -> f64 {
    if (ki & 0x8000_0000) == 0 {
        sbits = sbits.wrapping_sub(1009u64 << 52);
        let scale = f64::from_bits(sbits);
        let y = scale + scale * tmp;
        return y * SCALE_UP_1009;
    }
    sbits = sbits.wrapping_add(1022u64 << 52);
    let scale = f64::from_bits(sbits);
    let mut y = scale + scale * tmp;
    if y.abs() < 1.0 {
        let one = if y < 0.0 { -1.0 } else { 1.0 };
        let lo = scale - y + scale * tmp;
        let hi = one + y;
        let lo = one - hi + y + lo;
        y = (hi + lo) - one;
        if y == 0.0 {
            y = f64::from_bits(sbits & 0x8000_0000_0000_0000);
        }
    }
    SCALE_DOWN_1022 * y
}

#[inline(always)]
pub(crate) fn pow_exp_inline(x: f64, xtail: f64, sign_bias: u32) -> f64 {
    let mut abstop = top12(x) & 0x7ff;
    // top12(0x1p-54) = 0x3c9, top12(512.0) = 0x408, top12(1024.0) = 0x409
    if abstop.wrapping_sub(0x3c9) >= 0x408 - 0x3c9 {
        if abstop.wrapping_sub(0x3c9) >= 0x8000_0000 {
            let one = 1.0 + x;
            return if sign_bias != 0 { -one } else { one };
        }
        if abstop >= 0x409 {
            return if (x.to_bits() >> 63) != 0 {
                math_uflow(sign_bias)
            } else {
                math_oflow(sign_bias)
            };
        }
        abstop = 0;
    }

    let z = EXP_INVLN2N * x;
    let mut kd = z + EXP_SHIFT;
    let ki = kd.to_bits();
    kd -= EXP_SHIFT;
    let mut r = x + kd * EXP_NEGLN2HIN + kd * EXP_NEGLN2LON;
    r += xtail;
    let idx = 2 * ((ki as usize) & 127);
    let top = ki.wrapping_add(sign_bias as u64).wrapping_shl(52 - 7);
    let tail = f64::from_bits(EXP_TAB[idx]);
    let sbits = EXP_TAB[idx + 1].wrapping_add(top);
    let r2 = r * r;
    let tmp =
        tail + r + r2 * (EXP_POLY[0] + r * EXP_POLY[1]) + r2 * r2 * (EXP_POLY[2] + r * EXP_POLY[3]);
    if abstop == 0 {
        return pow_exp_specialcase(tmp, sbits, ki);
    }
    let scale = f64::from_bits(sbits);
    scale + scale * tmp
}

/// Deterministic `x.powf(y)` (non-FMA Arm Optimized Routines, <= 0.54 ULP).
#[inline]
pub fn pow(x: f64, y: f64) -> f64 {
    let mut sign_bias: u32 = 0;
    let mut ix = x.to_bits();
    let iy = y.to_bits();
    let mut topx = top12(x);
    let topy = top12(y);

    if topx.wrapping_sub(0x001) >= 0x7ff - 0x001
        || (topy & 0x7ff).wrapping_sub(0x3be) >= 0x43e - 0x3be
    {
        if zeroinfnan(iy) {
            if iy.wrapping_mul(2) == 0 {
                return if issignaling(x) { x + y } else { 1.0 };
            }
            if ix == ONE_BITS {
                return if issignaling(y) { x + y } else { 1.0 };
            }
            if ix.wrapping_mul(2) > INF_BITS.wrapping_mul(2)
                || iy.wrapping_mul(2) > INF_BITS.wrapping_mul(2)
            {
                return x + y;
            }
            if ix.wrapping_mul(2) == ONE_BITS.wrapping_mul(2) {
                return 1.0;
            }
            if (ix.wrapping_mul(2) < ONE_BITS.wrapping_mul(2)) == ((iy >> 63) == 0) {
                return 0.0;
            }
            return y * y;
        }
        if zeroinfnan(ix) {
            let mut x2 = x * x;
            if (ix >> 63) != 0 && checkint(iy) == 1 {
                x2 = -x2;
            }
            return if (iy >> 63) != 0 { 1.0 / x2 } else { x2 };
        }
        if (ix >> 63) != 0 {
            let yint = checkint(iy);
            if yint == 0 {
                return math_invalid(x);
            }
            if yint == 1 {
                sign_bias = SIGN_BIAS;
            }
            ix &= 0x7fff_ffff_ffff_ffff;
            topx &= 0x7ff;
        }
        if (topy & 0x7ff).wrapping_sub(0x3be) >= 0x43e - 0x3be {
            if ix == ONE_BITS {
                return 1.0;
            }
            if (topy & 0x7ff) < 0x3be {
                return if ix > ONE_BITS { 1.0 + y } else { 1.0 - y };
            }
            return if (ix > ONE_BITS) == (topy < 0x800) {
                math_oflow(0)
            } else {
                math_uflow(0)
            };
        }
        if topx == 0 {
            ix = (x * SCALE_UP_52).to_bits();
            ix &= 0x7fff_ffff_ffff_ffff;
            ix = ix.wrapping_sub(52u64 << 52);
        }
    }

    let (hi, lo) = pow_log_inline(ix);
    let yhi = f64::from_bits(iy & (!0u64 << 27));
    let ylo = y - yhi;
    let lhi = f64::from_bits(hi.to_bits() & (!0u64 << 27));
    let llo = hi - lhi + lo;
    let ehi = yhi * lhi;
    let elo = ylo * lhi + y * llo;
    pow_exp_inline(ehi, elo, sign_bias)
}

// ---------------------------------------------------------------------------
// exp(x)
// ---------------------------------------------------------------------------

#[cold]
#[inline(never)]
fn exp_specialcase(tmp: f64, mut sbits: u64, ki: u64) -> f64 {
    if (ki & 0x8000_0000) == 0 {
        sbits = sbits.wrapping_sub(1009u64 << 52);
        let scale = f64::from_bits(sbits);
        return SCALE_UP_1009 * (scale + scale * tmp);
    }
    sbits = sbits.wrapping_add(1022u64 << 52);
    let scale = f64::from_bits(sbits);
    let mut y = scale + scale * tmp;
    if y < 1.0 {
        let lo = scale - y + scale * tmp;
        let hi = 1.0 + y;
        let lo = 1.0 - hi + y + lo;
        y = (hi + lo) - 1.0;
        if y == 0.0 {
            y = 0.0;
        }
    }
    SCALE_DOWN_1022 * y
}

/// Deterministic `e^x` (non-FMA Arm Optimized Routines, <= 0.511 ULP).
#[inline]
pub fn exp(x: f64) -> f64 {
    let mut abstop = top12(x) & 0x7ff;
    if abstop.wrapping_sub(0x3c9) >= 0x408 - 0x3c9 {
        if abstop.wrapping_sub(0x3c9) >= 0x8000_0000 {
            return 1.0 + x;
        }
        if abstop >= 0x409 {
            if x.to_bits() == NEG_INF_BITS {
                return 0.0;
            }
            if abstop >= 0x7ff {
                return 1.0 + x;
            }
            return if (x.to_bits() >> 63) != 0 {
                math_uflow(0)
            } else {
                math_oflow(0)
            };
        }
        abstop = 0;
    }

    let z = EXP_INVLN2N * x;
    let mut kd = z + EXP_SHIFT;
    let ki = kd.to_bits();
    kd -= EXP_SHIFT;
    let r = x + kd * EXP_NEGLN2HIN + kd * EXP_NEGLN2LON;
    let idx = 2 * ((ki as usize) & 127);
    let top = ki.wrapping_shl(52 - 7);
    let tail = f64::from_bits(EXP_TAB[idx]);
    let sbits = EXP_TAB[idx + 1].wrapping_add(top);
    let r2 = r * r;
    let tmp =
        tail + r + r2 * (EXP_POLY[0] + r * EXP_POLY[1]) + r2 * r2 * (EXP_POLY[2] + r * EXP_POLY[3]);
    if abstop == 0 {
        return exp_specialcase(tmp, sbits, ki);
    }
    let scale = f64::from_bits(sbits);
    scale + scale * tmp
}

// ---------------------------------------------------------------------------
// exp2(x)
// ---------------------------------------------------------------------------

#[cold]
#[inline(never)]
fn exp2_specialcase(tmp: f64, mut sbits: u64, ki: u64) -> f64 {
    if (ki & 0x8000_0000) == 0 {
        sbits = sbits.wrapping_sub(1u64 << 52);
        let scale = f64::from_bits(sbits);
        return 2.0 * (scale + scale * tmp);
    }
    sbits = sbits.wrapping_add(1022u64 << 52);
    let scale = f64::from_bits(sbits);
    let mut y = scale + scale * tmp;
    if y < 1.0 {
        let lo = scale - y + scale * tmp;
        let hi = 1.0 + y;
        let lo = 1.0 - hi + y + lo;
        y = (hi + lo) - 1.0;
        if y == 0.0 {
            y = 0.0;
        }
    }
    SCALE_DOWN_1022 * y
}

/// Deterministic `2^x` (non-FMA Arm Optimized Routines, <= 0.511 ULP).
#[inline]
pub fn exp2(x: f64) -> f64 {
    let mut abstop = top12(x) & 0x7ff;
    if abstop.wrapping_sub(0x3c9) >= 0x408 - 0x3c9 {
        if abstop.wrapping_sub(0x3c9) >= 0x8000_0000 {
            return 1.0 + x;
        }
        if abstop >= 0x409 {
            if x.to_bits() == NEG_INF_BITS {
                return 0.0;
            }
            if abstop >= 0x7ff {
                return 1.0 + x;
            }
            if (x.to_bits() >> 63) == 0 {
                return math_oflow(0);
            } else if x.to_bits() >= 0xc090_cc00_0000_0000 {
                // x <= -1075.0
                return math_uflow(0);
            }
        }
        if x.to_bits().wrapping_mul(2) > 0x408d_0000_0000_0000u64.wrapping_mul(2) {
            // |x| > 928.0
            abstop = 0;
        }
    }

    let mut kd = x + EXP2_SHIFT;
    let ki = kd.to_bits();
    kd -= EXP2_SHIFT;
    let r = x - kd;
    let idx = 2 * ((ki as usize) & 127);
    let top = ki.wrapping_shl(52 - 7);
    let tail = f64::from_bits(EXP_TAB[idx]);
    let sbits = EXP_TAB[idx + 1].wrapping_add(top);
    let r2 = r * r;
    let tmp = tail
        + r * EXP2_POLY[0]
        + r2 * (EXP2_POLY[1] + r * EXP2_POLY[2])
        + r2 * r2 * (EXP2_POLY[3] + r * EXP2_POLY[4]);
    if abstop == 0 {
        return exp2_specialcase(tmp, sbits, ki);
    }
    let scale = f64::from_bits(sbits);
    scale + scale * tmp
}

// ---------------------------------------------------------------------------
// log(x)
// ---------------------------------------------------------------------------

/// Deterministic natural logarithm `ln(x)` (non-FMA Arm Optimized Routines,
/// <= 0.52 ULP).
#[inline]
pub fn log(x: f64) -> f64 {
    let mut ix = x.to_bits();
    let top = top16(x);

    // 1.0 - 0x1p-4 .. 1.0 + 0x1.09p-4
    const LO: u64 = 0x3fee_0000_0000_0000;
    const HI: u64 = 0x3ff1_0900_0000_0000;
    if ix.wrapping_sub(LO) < HI.wrapping_sub(LO) {
        if ix == ONE_BITS {
            return 0.0;
        }
        let r = x - 1.0;
        let r2 = r * r;
        let r3 = r * r2;
        let mut y = r3
            * (LOG_POLY1[1]
                + r * LOG_POLY1[2]
                + r2 * LOG_POLY1[3]
                + r3 * (LOG_POLY1[4]
                    + r * LOG_POLY1[5]
                    + r2 * LOG_POLY1[6]
                    + r3 * (LOG_POLY1[7]
                        + r * LOG_POLY1[8]
                        + r2 * LOG_POLY1[9]
                        + r3 * LOG_POLY1[10])));
        let w = r * SCALE_UP_27;
        let rhi = r + w - w;
        let rlo = r - rhi;
        let w = rhi * rhi * LOG_POLY1[0]; // LOG_POLY1[0] == -0.5
        let hi = r + w;
        let mut lo = r - hi + w;
        lo += LOG_POLY1[0] * rlo * (rhi + r);
        y += lo;
        y += hi;
        return y;
    }

    if top.wrapping_sub(0x0010) >= 0x7ff0 - 0x0010 {
        if ix.wrapping_mul(2) == 0 {
            return math_divzero(1);
        }
        if ix == INF_BITS {
            return x;
        }
        if (top & 0x8000) != 0 || (top & 0x7ff0) == 0x7ff0 {
            return math_invalid(x);
        }
        ix = (x * SCALE_UP_52).to_bits();
        ix = ix.wrapping_sub(52u64 << 52);
    }

    let tmp = ix.wrapping_sub(LOG_OFF);
    let i = ((tmp >> (52 - 7)) & 127) as usize;
    let k = (tmp as i64) >> 52;
    let iz = ix.wrapping_sub(tmp & (0xfffu64 << 52));
    let entry = LOG_TAB[i];
    let z = f64::from_bits(iz);

    let r = (z - entry.chi - entry.clo) * entry.invc;
    let kd = k as f64;

    let w = kd * LOG_LN2HI + entry.logc;
    let hi = w + r;
    let lo = w - hi + r + kd * LOG_LN2LO;

    let r2 = r * r;
    lo + r2 * LOG_POLY[0]
        + r * r2 * (LOG_POLY[1] + r * LOG_POLY[2] + r2 * (LOG_POLY[3] + r * LOG_POLY[4]))
        + hi
}

// ---------------------------------------------------------------------------
// log2(x)
// ---------------------------------------------------------------------------

/// Deterministic base-2 logarithm `log2(x)` (non-FMA Arm Optimized Routines,
/// <= 0.55 ULP).
#[inline]
pub fn log2(x: f64) -> f64 {
    let mut ix = x.to_bits();
    let top = top16(x);

    // 1.0 - 0x1.5b51p-5 .. 1.0 + 0x1.6ab2p-5
    const LO: u64 = 0x3fee_a4af_0000_0000;
    const HI: u64 = 0x3ff0_b559_0000_0000;
    if ix.wrapping_sub(LO) < HI.wrapping_sub(LO) {
        if ix == ONE_BITS {
            return 0.0;
        }
        let r = x - 1.0;
        let rhi = f64::from_bits(r.to_bits() & (!0u64 << 32));
        let rlo = r - rhi;
        let hi = rhi * LOG2_INVLN2HI;
        let mut lo = rlo * LOG2_INVLN2HI + r * LOG2_INVLN2LO;
        let r2 = r * r;
        let r4 = r2 * r2;
        let p = r2 * (LOG2_POLY1[0] + r * LOG2_POLY1[1]);
        let mut y = hi + p;
        lo += hi - y + p;
        lo += r4
            * (LOG2_POLY1[2]
                + r * LOG2_POLY1[3]
                + r2 * (LOG2_POLY1[4] + r * LOG2_POLY1[5])
                + r4 * (LOG2_POLY1[6]
                    + r * LOG2_POLY1[7]
                    + r2 * (LOG2_POLY1[8] + r * LOG2_POLY1[9])));
        y += lo;
        return y;
    }

    if top.wrapping_sub(0x0010) >= 0x7ff0 - 0x0010 {
        if ix.wrapping_mul(2) == 0 {
            return math_divzero(1);
        }
        if ix == INF_BITS {
            return x;
        }
        if (top & 0x8000) != 0 || (top & 0x7ff0) == 0x7ff0 {
            return math_invalid(x);
        }
        ix = (x * SCALE_UP_52).to_bits();
        ix = ix.wrapping_sub(52u64 << 52);
    }

    let tmp = ix.wrapping_sub(LOG_OFF);
    let i = ((tmp >> (52 - 6)) & 63) as usize;
    let k = (tmp as i64) >> 52;
    let iz = ix.wrapping_sub(tmp & (0xfffu64 << 52));
    let entry = LOG2_TAB[i];
    let z = f64::from_bits(iz);
    let kd = k as f64;

    let r = (z - entry.chi - entry.clo) * entry.invc;
    let rhi = f64::from_bits(r.to_bits() & (!0u64 << 32));
    let rlo = r - rhi;
    let t1 = rhi * LOG2_INVLN2HI;
    let t2 = rlo * LOG2_INVLN2HI + r * LOG2_INVLN2LO;

    let t3 = kd + entry.logc;
    let hi = t3 + t1;
    let lo = t3 - hi + t1 + t2;

    let r2 = r * r;
    let r4 = r2 * r2;
    let p = LOG2_POLY[0]
        + r * LOG2_POLY[1]
        + r2 * (LOG2_POLY[2] + r * LOG2_POLY[3])
        + r4 * (LOG2_POLY[4] + r * LOG2_POLY[5]);
    lo + r2 * p + hi
}

#[cfg(test)]
#[path = "math_zen_tests.rs"]
mod tests;
