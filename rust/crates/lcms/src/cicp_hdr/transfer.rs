//! ITU-T H.273 Table 3 transfer functions + cross-channel BT.2100 HLG OOTF.

use crate::math::{exp, ln, log2, log10, pow};

const PQ_M1: f64 = 2610.0 / 16384.0;
const PQ_M2: f64 = 2523.0 / 4096.0 * 128.0;
const PQ_C1: f64 = 3424.0 / 4096.0;
const PQ_C2: f64 = 2413.0 / 4096.0 * 32.0;
const PQ_C3: f64 = 2392.0 / 4096.0 * 32.0;

const HLG_A: f64 = 0.178_832_77;
const HLG_B: f64 = 1.0 - 4.0 * HLG_A;
const HLG_C: f64 = 0.559_910_73;

const BT_ALPHA: f64 = 1.099_296_826_809_44;
const BT_BETA: f64 = 0.018_053_968_510_807;

#[inline]
#[cfg_attr(has_optimize_attr, optimize(speed))]
fn pq_eotf(v: f64) -> f64 {
    if v.is_nan() || v <= 0.0 {
        return 0.0;
    }
    // ST 2084 / H.273 transfer 16 peaks at v = 1.0 (10,000 cd/m²); values >= ~1.99
    // would otherwise hit the denominator singularity (C2 - C3 * v^(1/m2) <= 0).
    let vc = v.min(1.0);
    let vp = pow(vc, 1.0 / PQ_M2);
    let num = (vp - PQ_C1).max(0.0);
    let den = (PQ_C2 - PQ_C3 * vp).max(1e-12);
    pow(num / den, 1.0 / PQ_M1)
}

#[inline]
#[cfg_attr(has_optimize_attr, optimize(speed))]
fn pq_oetf(y: f64) -> f64 {
    if y.is_nan() || y <= 0.0 {
        return 0.0;
    }
    let yc = y.min(1.0);
    let ym = pow(yc, PQ_M1);
    pow((PQ_C1 + PQ_C2 * ym) / (1.0 + PQ_C3 * ym), PQ_M2)
}

#[inline]
#[cfg_attr(has_optimize_attr, optimize(speed))]
fn hlg_inv_oetf(v: f64) -> f64 {
    if v.is_nan() || v <= 0.0 {
        0.0
    } else if v <= 0.5 {
        (v * v) / 3.0
    } else {
        let vc = v.min(2.0);
        (exp((vc - HLG_C) / HLG_A) + HLG_B) / 12.0
    }
}

#[inline]
#[cfg_attr(has_optimize_attr, optimize(speed))]
fn hlg_oetf(e: f64) -> f64 {
    if e.is_nan() || e <= 0.0 {
        0.0
    } else if e <= 1.0 / 12.0 {
        (3.0 * e).sqrt()
    } else {
        HLG_A * ln(12.0 * e - HLG_B) + HLG_C
    }
}

/// ITU-R BT.2100-2 Table 5 / Note 5f HLG system gamma.
///
/// Uses `1.2 + 0.42 * log10(Lw / 1000)` within `400..=2000 cd/m²` and the
/// strictly-positive extended formula `1.2 * 1.111^log2(Lw / 1000)` outside
/// that range, clamping `Lw` to `[10.0, 100_000.0] cd/m²`.
#[inline]
fn hlg_system_gamma(lw_nits: f64) -> f64 {
    let lw = if lw_nits.is_finite() {
        lw_nits.clamp(10.0, 100_000.0)
    } else {
        1000.0
    };
    if (400.0..=2000.0).contains(&lw) {
        1.2 + 0.42 * log10(lw / 1000.0)
    } else {
        (1.2 * pow(1.111, log2(lw / 1000.0))).clamp(0.5, 2.5)
    }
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

#[inline]
#[cfg_attr(has_optimize_attr, optimize(speed))]
fn transfer_decode_scalar(tc: u8, v: f64, crwl_nits: f64) -> f64 {
    match tc {
        8 => v,
        13 => {
            if v < 0.0 {
                -srgb_eotf(-v)
            } else {
                srgb_eotf(v)
            }
        }
        // ITU-T H.273 Table 3 transfers 1/6/14/15 use the inverse OETF
        // (matching zenpixels-convert and web image pipelines rather than BT.1886).
        1 | 6 | 14 | 15 => {
            if v <= 0.0 || v.is_nan() {
                0.0
            } else {
                bt709_eotf(v)
            }
        }
        11 => {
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
            if v <= 0.0 {
                0.0
            } else if v < 0.0913 {
                v / 4.0
            } else {
                pow((v + 0.1115) / 1.1115, 1.0 / 0.45)
            }
        }
        9 => {
            if v <= 0.0 {
                0.0
            } else {
                pow(10.0, 2.0 * (v - 1.0))
            }
        }
        10 => {
            if v <= 0.0 {
                0.0
            } else {
                pow(10.0, 2.5 * (v - 1.0))
            }
        }
        12 => {
            // ITU-R BT.1361 / H.273 Table 3 row 12: linear segment around 0
            // covers [-4.5 * BT_BETA / 4, 4.5 * BT_BETA], clamping below -0.25.
            let neg_knee = -(4.5 * BT_BETA) / 4.0;
            if v.is_nan() {
                0.0
            } else if v >= 0.0 {
                bt709_eotf(v)
            } else if v >= neg_knee {
                v / 4.5
            } else {
                let vc = v.max(-0.25);
                -pow((-4.0 * vc + (BT_ALPHA - 1.0)) / BT_ALPHA, 1.0 / 0.45) / 4.0
            }
        }
        16 => pq_eotf(v) * (10_000.0 / crwl_nits),
        17 => {
            if v <= 0.0 {
                0.0
            } else {
                (52.37 / 48.0) * pow(v, 2.6)
            }
        }
        _ => v,
    }
}

#[inline]
#[cfg_attr(has_optimize_attr, optimize(speed))]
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
            let neg_beta = -BT_BETA / 4.0;
            if l.is_nan() {
                0.0
            } else if l >= 0.0 {
                bt709_oetf(l)
            } else if l >= neg_beta {
                4.5 * l
            } else {
                let lc = l.max(-0.25);
                -(BT_ALPHA * pow(-4.0 * lc, 0.45) - (BT_ALPHA - 1.0)) / 4.0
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
#[cfg_attr(has_optimize_attr, optimize(speed))]
pub(crate) fn transfer_decode_rgb(
    tc: u8,
    rgb: [f64; 3],
    crwl_nits: f64,
    lw_nits: f64,
    luma: [f64; 3],
) -> [f64; 3] {
    if tc == 18 {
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
#[cfg_attr(has_optimize_attr, optimize(speed))]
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
