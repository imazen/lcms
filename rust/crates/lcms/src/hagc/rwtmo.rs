//! ISO 22028-5 Annex G / SMPTE ST 2094-50 Clause C.3.8 Reference White Tone
//! Mapping Operator (RWTMO) curve synthesis.

use crate::math::{exp2, log2};

use super::{
    Alternate, ComponentMixing, ControlPoint, DEFAULT_HDR_REFERENCE_WHITE_NITS, GainCurve,
};

#[cfg_attr(has_optimize_attr, optimize(size))]
pub(crate) fn build_rwtmo_alternates(baseline_hdr_headroom: f32) -> Vec<Alternate> {
    // Headrooms below one ST 2094-50 wire step (1e-4 stops) collapse all synthesized
    // knots onto x = 1.0 in f32 and carry negligible HDR headroom above SDR.
    if baseline_hdr_headroom < 1e-4 {
        return Vec::new();
    }
    let h_base = baseline_hdr_headroom as f64;
    let scale = (h_base / log2(1000.0 / DEFAULT_HDR_REFERENCE_WHITE_NITS as f64)).min(1.0);
    let alt_headrooms = [0.0f64, log2(8.0 / 3.0) * scale];
    let kappa = 0.65f64;
    let x_knee = 1.0f64;
    let x_max = exp2(h_base);
    let ln2 = std::f64::consts::LN_2;

    let mut out = Vec::with_capacity(2);
    for (a, &h_alt) in alt_headrooms.iter().enumerate() {
        if (h_alt - h_base).abs() < 1e-6 {
            continue;
        }
        let y_white = if a == 1 { 1.0 } else { 1.0 - 0.5 * scale };
        let y_knee = y_white;
        let y_max = exp2(h_alt);

        let x_mid = (1.0 - kappa) * x_knee + kappa * (x_knee * y_max / y_knee);
        let y_mid = (1.0 - kappa) * y_knee + kappa * y_max;

        let x_a = x_knee - 2.0 * x_mid + x_max;
        let y_a = y_knee - 2.0 * y_mid + y_max;
        let x_b = 2.0 * x_mid - 2.0 * x_knee;
        let y_b = 2.0 * y_mid - 2.0 * y_knee;
        let x_c = x_knee;
        let y_c = y_knee;

        let mut pts = Vec::with_capacity(8);
        for c in 0..8usize {
            let t = c as f64 / 7.0;
            let x = x_c + t * (x_b + t * x_a);
            let y = y_c + t * (y_b + t * y_a);
            let dx = 2.0 * x_a * t + x_b;
            let dy = 2.0 * y_a * t + y_b;
            let m = if dx != 0.0 { dy / dx } else { 0.0 };
            let log_y = log2(y / x);
            let log_m = (x * m - y) / (ln2 * x * y);
            pts.push(ControlPoint {
                x: x as f32,
                y: log_y as f32,
                m: log_m as f32,
            });
        }
        out.push(Alternate {
            hdr_headroom: h_alt as f32,
            mixing: ComponentMixing::max_rgb(),
            curve: GainCurve::from_synthesized(pts),
        });
    }
    out
}
