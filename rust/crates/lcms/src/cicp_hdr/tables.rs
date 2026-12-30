//! ITU-T H.273 Table 2 chromaticities and ICC.1 `cicpType` Annex 1 D50 matrices.

/// ICC.1:2022 Annex E.3 linear Bradford cone-response matrix.
const M_BFD: [[f64; 3]; 3] = [
    [0.8951000, 0.2664000, -0.1614000],
    [-0.7502000, 1.7135000, 0.0367000],
    [0.0389000, -0.0685000, 1.0296000],
];

/// ICC.1:2022 §7.2.16 D50 PCS adopted white.
pub(crate) const D50_XYZ: [f64; 3] = [0.9642, 1.0000, 0.8249];

/// ITU-T H.273 Table 2 colour primary chromaticity coordinates `[xR, yR, xG, yG, xB, yB, xw, yw]`.
#[must_use]
pub const fn primaries_xy_from_h273(code: u8) -> Option<[f64; 8]> {
    match code {
        1 => Some([0.640, 0.330, 0.300, 0.600, 0.150, 0.060, 0.3127, 0.3290]),
        4 => Some([0.670, 0.330, 0.210, 0.710, 0.140, 0.080, 0.3100, 0.3160]),
        5 => Some([0.640, 0.330, 0.290, 0.600, 0.150, 0.060, 0.3127, 0.3290]),
        6 | 7 => Some([0.630, 0.340, 0.310, 0.595, 0.155, 0.070, 0.3127, 0.3290]),
        8 => Some([0.681, 0.319, 0.243, 0.692, 0.145, 0.049, 0.3100, 0.3160]),
        9 => Some([0.708, 0.292, 0.170, 0.797, 0.131, 0.046, 0.3127, 0.3290]),
        11 => Some([0.680, 0.320, 0.265, 0.690, 0.150, 0.060, 0.3140, 0.3510]),
        12 => Some([0.680, 0.320, 0.265, 0.690, 0.150, 0.060, 0.3127, 0.3290]),
        22 => Some([0.630, 0.340, 0.295, 0.605, 0.155, 0.077, 0.3127, 0.3290]),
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

#[inline]
fn xy_to_xyz(x: f64, y: f64) -> Option<[f64; 3]> {
    if !x.is_finite() || !y.is_finite() || y == 0.0 {
        return None;
    }
    Some([x / y, 1.0, (1.0 - x - y) / y])
}

#[cfg_attr(has_optimize_attr, optimize(size))]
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
#[cfg_attr(has_optimize_attr, optimize(speed))]
pub(crate) fn mat3_vec(a: [[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        a[0][0] * v[0] + a[0][1] * v[1] + a[0][2] * v[2],
        a[1][0] * v[0] + a[1][1] * v[1] + a[1][2] * v[2],
        a[2][0] * v[0] + a[2][1] * v[1] + a[2][2] * v[2],
    ]
}

#[cfg_attr(has_optimize_attr, optimize(size))]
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
#[cfg_attr(has_optimize_attr, optimize(size))]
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
#[cfg_attr(has_optimize_attr, optimize(size))]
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
#[cfg_attr(has_optimize_attr, optimize(size))]
pub(crate) fn primaries_to_xyz_d50_matrix(xy: [f64; 8]) -> Option<[[f64; 3]; 3]> {
    let m_native = primaries_to_native_matrix(xy)?;
    let m_adapt = bradford_adapt_to_d50(xy[6], xy[7])?;
    Some(mat3_mul(m_adapt, m_native))
}
