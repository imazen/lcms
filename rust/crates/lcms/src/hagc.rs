//! SMPTE ST 2094-50:2026 / ICC.1 `'HAGC'` (`headroomAdaptiveGainCurveType`)
//! and ISO 22028-5 Reference White Tone Mapping Operator (RWTMO).
//!
//! Licensed under MIT OR Apache-2.0 (relicensed from `imazen/zentone` by the
//! copyright holder for inclusion in `lcms` with zero additional dependencies).
//!
//! Implements:
//! - ICC.1 Amendment: Headroom Adaptive Gain Curve Tag and Type (`2026-10-19`)
//! - SMPTE ST 2094-50:2026 binary payload codec, Clause C.3.8 RWTMO, and
//!   Clause C.3.9 PCHIP slope derivation.

#![forbid(unsafe_code)]

use crate::math::{atan, exp2, log2, tan};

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
const MAX_CONTROL_POINT_X: f32 = 64.0;

/// Maximum absolute control point log2 gain `|y|` (`6.0` stops).
const MAX_CONTROL_POINT_Y: f32 = 6.0;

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

/// Chromaticity space in which an HAGC gain curve is applied
/// (ICC `'HAGC'` Gain Curve Chromaticities Mode `0..=3`).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum HagcChromaticities {
    /// Mode 0: ITU-R BT.709 / sRGB primaries.
    Bt709,
    /// Mode 1: SMPTE EG 432-1 Display P3 primaries.
    DisplayP3,
    /// Mode 2: ITU-R BT.2020 primaries.
    Bt2020,
    /// Mode 3: Custom CIE 1931 `(x, y)` coordinates `[xR, yR, xG, yG, xB, yB, xw, yw]`.
    Custom([f32; 8]),
}

impl HagcChromaticities {
    /// Resolve to CIE 1931 `(x, y)` coordinates `[xR, yR, xG, yG, xB, yB, xw, yw]`.
    #[must_use]
    pub const fn xy_coords_f64(self) -> [f64; 8] {
        match self {
            Self::Bt709 => [0.64, 0.33, 0.30, 0.60, 0.15, 0.06, 0.3127, 0.3290],
            Self::DisplayP3 => [0.68, 0.32, 0.265, 0.69, 0.15, 0.06, 0.3127, 0.3290],
            Self::Bt2020 => [0.708, 0.292, 0.170, 0.797, 0.131, 0.046, 0.3127, 0.3290],
            Self::Custom(c) => [
                c[0] as f64,
                c[1] as f64,
                c[2] as f64,
                c[3] as f64,
                c[4] as f64,
                c[5] as f64,
                c[6] as f64,
                c[7] as f64,
            ],
        }
    }

    /// Validate per SMPTE ST 2094-50 §6.5.2:
    /// coordinates in `[0, 1]`, non-degenerate primary triangle, white point strictly inside.
    fn validate(self) -> Result<(), &'static str> {
        let Self::Custom(c) = self else {
            return Ok(());
        };
        if c.iter()
            .any(|&v| !v.is_finite() || !(0.0..=1.0).contains(&v))
        {
            return Err("HAGC custom chromaticity coordinates must be finite in [0, 1]");
        }
        let [xr, yr, xg, yg, xb, yb, xw, yw] = c;
        let v0x = (xg - xr) as f64;
        let v0y = (yg - yr) as f64;
        let v1x = (xb - xr) as f64;
        let v1y = (yb - yr) as f64;
        let det = v0x * v1y - v0y * v1x;
        if det.abs() <= 1e-6 {
            return Err("HAGC custom primary chromaticities are degenerate");
        }
        let dx = (xw - xr) as f64;
        let dy = (yw - yr) as f64;
        let u = (dx * v1y - dy * v1x) / det;
        let v = (v0x * dy - v0y * dx) / det;
        let w = 1.0 - u - v;
        if u <= 0.0 || v <= 0.0 || w <= 0.0 {
            return Err("HAGC custom white point must lie inside the primary triangle");
        }
        Ok(())
    }

    const fn mode_bits(self) -> u8 {
        match self {
            Self::Bt709 => 0,
            Self::DisplayP3 => 1,
            Self::Bt2020 => 2,
            Self::Custom(_) => 3,
        }
    }
}

/// Input component mixing mode for HAGC (Component Mixing Type `0..=3`).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum HagcComponentMixing {
    /// Type 0: `max(R, G, B)` applied uniformly to all three channels.
    MaxRgb,
    /// Type 1: per-component `[R, G, B]` evaluated independently.
    PerComponent,
    /// Type 2: `(R + G + B) / 6 + max(R, G, B) / 2` applied uniformly.
    MaxAndMean,
    /// Type 3: weighted combination `(kR*R + kG*G + kB*B + kMax*max + kMin*min + kComp*C) / sum`.
    Custom {
        /// Weight for red channel (`k_Red` in `[0, 1]`).
        red: f32,
        /// Weight for green channel (`k_Green` in `[0, 1]`).
        green: f32,
        /// Weight for blue channel (`k_Blue` in `[0, 1]`).
        blue: f32,
        /// Weight for `max(R, G, B)` (`k_Max` in `[0, 1]`).
        max: f32,
        /// Weight for `min(R, G, B)` (`k_Min` in `[0, 1]`).
        min: f32,
        /// Weight for each component independently (`k_Component` in `[0, 1]`).
        component: f32,
    },
}

#[derive(Clone, Copy, Debug)]
enum CompiledMixing {
    MaxRgb,
    PerComponent,
    MaxAndMean,
    Custom([f32; 6]),
}

impl CompiledMixing {
    #[inline]
    const fn is_achromatic(&self) -> bool {
        match self {
            Self::MaxRgb | Self::MaxAndMean => true,
            Self::PerComponent => false,
            Self::Custom(w) => w[5] == 0.0,
        }
    }

    /// Mix `[R, G, B]` without ever multiplying a zero weight by a non-finite channel.
    #[inline]
    fn mix_rgb(&self, rgb: [f32; 3]) -> [f32; 3] {
        match *self {
            Self::MaxRgb => {
                let m = rgb[0].max(rgb[1]).max(rgb[2]);
                [m, m, m]
            }
            Self::PerComponent => rgb,
            Self::MaxAndMean => {
                let max_c = rgb[0].max(rgb[1]).max(rgb[2]);
                let common = (rgb[0] + rgb[1] + rgb[2]) * (1.0 / 6.0) + max_c * 0.5;
                [common, common, common]
            }
            Self::Custom([kr, kg, kb, kmax, kmin, kcomp]) => {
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

impl HagcComponentMixing {
    fn compile(self) -> Result<CompiledMixing, &'static str> {
        match self {
            Self::MaxRgb => Ok(CompiledMixing::MaxRgb),
            Self::PerComponent => Ok(CompiledMixing::PerComponent),
            Self::MaxAndMean => Ok(CompiledMixing::MaxAndMean),
            Self::Custom {
                red,
                green,
                blue,
                max,
                min,
                component,
            } => {
                let w = [red, green, blue, max, min, component];
                if w.iter()
                    .any(|&v| !v.is_finite() || !(0.0..=1.0).contains(&v))
                {
                    return Err("HAGC component mixing weights must be finite in [0, 1]");
                }
                let sum: f32 = w.iter().sum();
                if sum <= 0.0 || !sum.is_finite() {
                    return Err("HAGC component mixing weights must sum to a positive value");
                }
                let inv = 1.0 / sum;
                Ok(CompiledMixing::Custom([
                    w[0] * inv,
                    w[1] * inv,
                    w[2] * inv,
                    w[3] * inv,
                    w[4] * inv,
                    w[5] * inv,
                ]))
            }
        }
    }
}

/// A single control point `(x, y, m)` on an HAGC log2-gain curve.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HagcControlPoint {
    /// Input linear value `x` (`0.0..=64.0`, reference-white-normalized).
    pub x: f32,
    /// Log2 gain `y` (`-6.0..=6.0`, `output = input * 2^y`).
    pub y: f32,
    /// Tangent slope `m = dy/dx` at `x`.
    pub m: f32,
}

/// Piecewise cubic Hermite log2-gain curve (`1..=32` control points).
#[derive(Clone, Debug, PartialEq)]
pub struct HagcGainCurve {
    points: Vec<HagcControlPoint>,
    pchip_slopes: bool,
}

fn validate_points(points: &[HagcControlPoint]) -> Result<(), &'static str> {
    if points.is_empty() || points.len() > MAX_CONTROL_POINTS {
        return Err("HAGC gain curve requires 1..=32 control points");
    }
    for (i, p) in points.iter().enumerate() {
        if !p.x.is_finite()
            || !(0.0..=MAX_CONTROL_POINT_X).contains(&p.x)
            || !p.y.is_finite()
            || !(-MAX_CONTROL_POINT_Y..=MAX_CONTROL_POINT_Y).contains(&p.y)
            || !p.m.is_finite()
        {
            return Err("HAGC control point coordinates out of normative range");
        }
        if i > 0 {
            let prev = points[i - 1];
            if p.x < prev.x || (p.x == prev.x && p.y != prev.y) {
                return Err("HAGC control point X must be non-decreasing with matching Y on ties");
            }
        }
    }
    Ok(())
}

impl HagcGainCurve {
    /// Construct a gain curve from explicit `(x, y, m)` control points.
    pub fn new(points: Vec<HagcControlPoint>) -> Result<Self, &'static str> {
        validate_points(&points)?;
        Ok(Self {
            points,
            pchip_slopes: false,
        })
    }

    /// Construct a gain curve from `(x, y)` pairs with PCHIP slopes (ST 2094-50 C.3.9).
    pub fn from_pchip_points(xy: &[(f32, f32)]) -> Result<Self, &'static str> {
        let mut pts: Vec<HagcControlPoint> = xy
            .iter()
            .map(|&(x, y)| HagcControlPoint { x, y, m: 0.0 })
            .collect();
        validate_points(&pts)?;
        populate_pchip_slopes(&mut pts);
        Ok(Self {
            points: pts,
            pchip_slopes: true,
        })
    }

    /// Control points of this gain curve.
    #[must_use]
    pub fn points(&self) -> &[HagcControlPoint] {
        &self.points
    }

    /// Whether this curve was constructed with PCHIP slopes (Clause C.3.9).
    #[must_use]
    pub const fn is_pchip(&self) -> bool {
        self.pchip_slopes
    }

    /// Evaluate the log2 gain `G(x)` at input `x` (SMPTE ST 2094-50 Formula (11) /
    /// ICC HAGC Annex 1).
    #[inline]
    #[must_use]
    pub fn eval(&self, x: f32) -> f32 {
        let pts = &self.points;
        let first = pts[0];
        if x.is_nan() || x <= first.x {
            return first.y;
        }
        let last = pts[pts.len() - 1];
        if x >= last.x {
            if x > last.x && last.x > 0.0 {
                return last.y + log2((last.x / x) as f64) as f32;
            }
            return last.y;
        }
        let mut lo = 0usize;
        let mut hi = pts.len() - 1;
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if pts[mid].x <= x {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let p0 = pts[lo];
        let p1 = pts[lo + 1];
        let h = p1.x - p0.x;
        if h <= 0.0 {
            return p0.y;
        }
        let t = (x - p0.x) / h;
        let m0 = h * p0.m;
        let m1 = h * p1.m;
        let c3 = 2.0 * p0.y + m0 - 2.0 * p1.y + m1;
        let c2 = -3.0 * p0.y + 3.0 * p1.y - 2.0 * m0 - m1;
        let c1 = m0;
        let c0 = p0.y;
        ((c3 * t + c2) * t + c1) * t + c0
    }
}

fn populate_pchip_slopes(pts: &mut [HagcControlPoint]) {
    let n = pts.len();
    if n <= 1 {
        if n == 1 {
            pts[0].m = 0.0;
        }
        return;
    }
    let mut h = [0.0f32; MAX_CONTROL_POINTS];
    let mut s = [0.0f32; MAX_CONTROL_POINTS];
    for i in 0..n - 1 {
        h[i] = pts[i + 1].x - pts[i].x;
        s[i] = if h[i] != 0.0 {
            (pts[i + 1].y - pts[i].y) / h[i]
        } else {
            0.0
        };
    }

    let endpoint_slope = |h0: f32, h1: f32, s0: f32, s1: f32| -> f32 {
        let mut m = ((2.0 * h0 + h1) * s0 - h0 * s1) / (h0 + h1);
        if m.is_sign_negative() != s0.is_sign_negative() {
            m = 0.0;
        } else if m.is_sign_negative() != s1.is_sign_negative() && m.abs() > 3.0 * s0.abs() {
            m = 3.0 * s0;
        }
        m
    };

    for i in 0..n {
        if i > 0 && i + 1 < n && pts[i - 1].x < pts[i].x && pts[i].x < pts[i + 1].x {
            if s[i - 1].is_sign_negative() != s[i].is_sign_negative()
                || (s[i - 1] == 0.0 && s[i] == 0.0)
            {
                pts[i].m = 0.0;
            } else {
                let num = 3.0 * (h[i - 1] + h[i]) * s[i - 1] * s[i];
                let den = (2.0 * h[i - 1] + h[i]) * s[i - 1] + (h[i - 1] + 2.0 * h[i]) * s[i];
                pts[i].m = if den != 0.0 { num / den } else { 0.0 };
            }
        } else if i + 1 < n && pts[i].x < pts[i + 1].x {
            if i + 2 < n && pts[i + 1].x < pts[i + 2].x {
                pts[i].m = endpoint_slope(h[i], h[i + 1], s[i], s[i + 1]);
            } else {
                pts[i].m = s[i];
            }
        } else if i > 0 && pts[i - 1].x < pts[i].x {
            if i >= 2 && pts[i - 2].x < pts[i - 1].x {
                pts[i].m = endpoint_slope(h[i - 1], h[i - 2], s[i - 1], s[i - 2]);
            } else {
                pts[i].m = s[i - 1];
            }
        } else {
            pts[i].m = 0.0;
        }
    }
}

/// A single alternate image gain function in HAGC metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct HagcAlternate {
    /// Target headroom for this alternate image, in log2 stops (`0.0..=6.0`).
    pub hdr_headroom: f32,
    /// Input component mixing function.
    pub mixing: HagcComponentMixing,
    /// Piecewise cubic Hermite log2-gain curve.
    pub curve: HagcGainCurve,
}

/// Complete SMPTE ST 2094-50:2026 / ICC `'HAGC'` Headroom Adaptive Gain Curve metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct HagcMetadata {
    hdr_reference_white: f32,
    has_custom_reference_white: bool,
    tone_map_enabled: bool,
    baseline_hdr_headroom: f32,
    use_reference_white_tone_mapping: bool,
    chromaticities: HagcChromaticities,
    alternates: Vec<HagcAlternate>,
}

impl HagcMetadata {
    fn validate_parts(
        baseline_hdr_headroom: f32,
        chromaticities: HagcChromaticities,
        alternates: &[HagcAlternate],
    ) -> Result<(), &'static str> {
        if !baseline_hdr_headroom.is_finite()
            || !(0.0..=MAX_HDR_HEADROOM_STOPS).contains(&baseline_hdr_headroom)
        {
            return Err("HAGC baseline headroom must be finite and in 0.0..=6.0");
        }
        if alternates.len() > MAX_ALTERNATE_IMAGES {
            return Err("HAGC supports at most 4 alternate images");
        }
        chromaticities.validate()?;
        for (i, alt) in alternates.iter().enumerate() {
            if !alt.hdr_headroom.is_finite()
                || !(0.0..=MAX_HDR_HEADROOM_STOPS).contains(&alt.hdr_headroom)
                || alt.hdr_headroom == baseline_hdr_headroom
            {
                return Err(
                    "HAGC alternate headrooms must be in 0.0..=6.0 and distinct from baseline",
                );
            }
            if i > 0 && alt.hdr_headroom <= alternates[i - 1].hdr_headroom {
                return Err("HAGC alternate headrooms must be strictly increasing");
            }
            let _ = alt.mixing.compile()?;
        }
        Ok(())
    }

    /// Construct HAGC metadata using SMPTE ST 2094-50 Clause C.3.8 / ISO 22028-5 RWTMO.
    pub fn reference_white_tone_map(baseline_hdr_headroom: f32) -> Result<Self, &'static str> {
        if !baseline_hdr_headroom.is_finite()
            || !(0.0..=MAX_HDR_HEADROOM_STOPS).contains(&baseline_hdr_headroom)
        {
            return Err("HAGC baseline headroom must be finite and in 0.0..=6.0");
        }
        let alternates = build_rwtmo_alternates(baseline_hdr_headroom);
        Ok(Self {
            hdr_reference_white: DEFAULT_HDR_REFERENCE_WHITE_NITS,
            has_custom_reference_white: false,
            tone_map_enabled: true,
            baseline_hdr_headroom,
            use_reference_white_tone_mapping: true,
            chromaticities: HagcChromaticities::Bt2020,
            alternates,
        })
    }

    /// Construct explicit HAGC metadata with custom alternate images.
    pub fn new(
        baseline_hdr_headroom: f32,
        chromaticities: HagcChromaticities,
        alternates: Vec<HagcAlternate>,
    ) -> Result<Self, &'static str> {
        Self::validate_parts(baseline_hdr_headroom, chromaticities, &alternates)?;
        Ok(Self {
            hdr_reference_white: DEFAULT_HDR_REFERENCE_WHITE_NITS,
            has_custom_reference_white: false,
            tone_map_enabled: true,
            baseline_hdr_headroom,
            use_reference_white_tone_mapping: false,
            chromaticities,
            alternates,
        })
    }

    /// Override the HDR Reference White luminance (in cd/m², default `203.0`).
    pub fn with_hdr_reference_white(mut self, nits: f32) -> Result<Self, &'static str> {
        if !nits.is_finite() || nits <= 0.0 || nits > 10_000.0 {
            return Err("HDR reference white luminance must be in (0, 10000]");
        }
        self.hdr_reference_white = nits;
        self.has_custom_reference_white = true;
        Ok(self)
    }

    /// HDR Reference White luminance in cd/m² (default `203.0`).
    #[must_use]
    pub const fn hdr_reference_white(&self) -> f32 {
        self.hdr_reference_white
    }

    /// Whether the metadata carries headroom-adaptive tone mapping parameters.
    #[must_use]
    pub const fn tone_map_enabled(&self) -> bool {
        self.tone_map_enabled
    }

    /// Baseline HDR headroom in log2 stops (`0.0..=6.0`).
    #[must_use]
    pub const fn baseline_hdr_headroom(&self) -> f32 {
        self.baseline_hdr_headroom
    }

    /// Whether the Reference White Tone Mapping flag (Clause C.3.8) is set.
    #[must_use]
    pub const fn uses_reference_white_tone_mapping(&self) -> bool {
        self.use_reference_white_tone_mapping
    }

    /// Gain application color space chromaticities.
    #[must_use]
    pub const fn chromaticities(&self) -> HagcChromaticities {
        self.chromaticities
    }

    /// Alternate image gain functions (sorted by `hdr_headroom`).
    #[must_use]
    pub fn alternates(&self) -> &[HagcAlternate] {
        &self.alternates
    }

    /// Compile an evaluator per **SMPTE ST 2094-50:2026** (0 alternates = identity).
    #[must_use]
    pub(crate) fn compile(&self, target_headroom_stops: f32) -> HagcTonemapper {
        HagcTonemapper::from_metadata(self, target_headroom_stops, false)
    }

    /// Compile an evaluator per **ICC `'HAGC'` §0.1.2.6** (0 alternates = clamp to `[0, 2^H]`).
    #[must_use]
    pub(crate) fn compile_icc(&self, target_headroom_stops: f32) -> HagcTonemapper {
        HagcTonemapper::from_metadata(self, target_headroom_stops, true)
    }

    /// Parse raw SMPTE ST 2094-50:2026 payload bytes.
    pub fn from_st2094_50_bytes(bytes: &[u8]) -> Result<Self, &'static str> {
        let mut r = Reader::new(bytes);
        let gen_info = r.u8()?;
        let min_app_version = (gen_info >> 2) & 0x07;
        if min_app_version > 0 {
            return Err("unsupported SMPTE ST 2094-50 minimum application version");
        }
        if (gen_info & 0x03) != 0 {
            return Err("non-zero reserved bits in HAGC general info");
        }

        let flags = r.u8()?;
        let custom_ref_white = (flags >> 7) & 1 != 0;
        let tone_map_enabled = (flags >> 6) & 1 != 0;
        if (flags & 0x3F) != 0 {
            return Err("non-zero reserved bits in HAGC global flags");
        }

        let hdr_reference_white = if custom_ref_white {
            r.u16()?.clamp(1, 50_000) as f32 / 5.0
        } else {
            DEFAULT_HDR_REFERENCE_WHITE_NITS
        };

        if !tone_map_enabled {
            return Ok(Self {
                hdr_reference_white,
                has_custom_reference_white: custom_ref_white,
                tone_map_enabled: false,
                baseline_hdr_headroom: 0.0,
                use_reference_white_tone_mapping: false,
                chromaticities: HagcChromaticities::Bt2020,
                alternates: Vec::new(),
            });
        }

        let baseline_hdr_headroom = r.u16()?.min(60_000) as f32 / 10_000.0;

        let hdr_flags = r.u8()?;
        let rwtm_flag = (hdr_flags >> 7) & 1 != 0;
        // ST 2094-50 C.2.3 / C.3.4: clamp 3-bit alternate count to min(raw, 4).
        let num_alts = (((hdr_flags >> 4) & 0x07) as usize).min(MAX_ALTERNATE_IMAGES);
        let chrom_mode = (hdr_flags >> 2) & 0x03;
        let common_mixing = (hdr_flags >> 1) & 1 != 0;
        let common_curve = hdr_flags & 1 != 0;

        if rwtm_flag {
            if (hdr_flags & 0x7F) != 0 {
                return Err("non-zero bits alongside HAGC Reference White Tone Mapping flag");
            }
            return Ok(Self {
                hdr_reference_white,
                has_custom_reference_white: custom_ref_white,
                tone_map_enabled: true,
                baseline_hdr_headroom,
                use_reference_white_tone_mapping: true,
                chromaticities: HagcChromaticities::Bt2020,
                alternates: build_rwtmo_alternates(baseline_hdr_headroom),
            });
        }

        let chromaticities = match chrom_mode {
            0 => HagcChromaticities::Bt709,
            1 => HagcChromaticities::DisplayP3,
            2 => HagcChromaticities::Bt2020,
            3 => {
                let mut coords = [0.0f32; 8];
                for c in &mut coords {
                    *c = r.u16()?.min(50_000) as f32 / 50_000.0;
                }
                let custom = HagcChromaticities::Custom(coords);
                custom.validate()?;
                custom
            }
            _ => unreachable!(),
        };

        let mut alternates: Vec<HagcAlternate> = Vec::with_capacity(num_alts);
        let mut first_mixing: Option<HagcComponentMixing> = None;
        let mut first_xs: Option<Vec<f32>> = None;
        let mut first_pchip = false;

        for a in 0..num_alts {
            let alt_headroom = r.u16()?.min(60_000) as f32 / 10_000.0;
            if alt_headroom == baseline_hdr_headroom {
                return Err("HAGC alternate headroom equals baseline headroom");
            }
            if a > 0 && alt_headroom <= alternates[a - 1].hdr_headroom {
                return Err("HAGC alternate headrooms must be strictly increasing");
            }

            let mixing = if a == 0 || !common_mixing {
                let mix_byte = r.u8()?;
                let mix_type = (mix_byte >> 6) & 0x03;
                let coeff_flags = mix_byte & 0x3F;
                let m = match mix_type {
                    0 => {
                        // ST 2094-50 C.2.4: reserved bits must be zero for types 0..=2.
                        if coeff_flags != 0 {
                            return Err("non-zero reserved bits in HAGC component mixing header");
                        }
                        HagcComponentMixing::MaxRgb
                    }
                    1 => {
                        if coeff_flags != 0 {
                            return Err("non-zero reserved bits in HAGC component mixing header");
                        }
                        HagcComponentMixing::PerComponent
                    }
                    2 => {
                        if coeff_flags != 0 {
                            return Err("non-zero reserved bits in HAGC component mixing header");
                        }
                        HagcComponentMixing::MaxAndMean
                    }
                    3 => {
                        let mut coeffs = [0.0f32; 6];
                        for (idx, c) in coeffs.iter_mut().enumerate() {
                            if (coeff_flags >> (5 - idx)) & 1 != 0 {
                                *c = r.u16()?.min(50_000) as f32 / 50_000.0;
                            }
                        }
                        HagcComponentMixing::Custom {
                            red: coeffs[0],
                            green: coeffs[1],
                            blue: coeffs[2],
                            max: coeffs[3],
                            min: coeffs[4],
                            component: coeffs[5],
                        }
                    }
                    _ => unreachable!(),
                };
                let _ = m.compile()?;
                if a == 0 {
                    first_mixing = Some(m);
                }
                m
            } else {
                first_mixing.ok_or("missing HAGC first-alternate component mixing")?
            };

            let (xs, pchip) = if a == 0 || !common_curve {
                let curve_byte = r.u8()?;
                let last_idx = ((curve_byte >> 3) & 0x1F) as usize;
                let pchip_flag = (curve_byte >> 2) & 1 != 0;
                if (curve_byte & 0x03) != 0 {
                    return Err("non-zero reserved bits in HAGC curve header");
                }
                let count = last_idx + 1;
                let mut xs = Vec::with_capacity(count);
                for _ in 0..count {
                    xs.push(r.u16()?.min(64_000) as f32 / 1_000.0);
                }
                if a == 0 {
                    first_xs = Some(xs.clone());
                    first_pchip = pchip_flag;
                }
                (xs, pchip_flag)
            } else {
                (
                    first_xs
                        .clone()
                        .ok_or("missing HAGC first-alternate curve parameters")?,
                    first_pchip,
                )
            };

            let sign = if baseline_hdr_headroom < alt_headroom {
                1.0f32
            } else {
                -1.0f32
            };
            let count = xs.len();
            let mut ys = Vec::with_capacity(count);
            for _ in 0..count {
                ys.push(sign * (r.u16()?.min(60_000) as f32 / 10_000.0));
            }

            let curve = if pchip {
                let pairs: Vec<(f32, f32)> = xs.into_iter().zip(ys).collect();
                HagcGainCurve::from_pchip_points(&pairs)?
            } else {
                let mut pts = Vec::with_capacity(count);
                for (x, y) in xs.into_iter().zip(ys) {
                    let theta = r.u16()?.clamp(1, 35_999) as f64;
                    let angle = (theta - 18_000.0) * (std::f64::consts::PI / 36_000.0);
                    pts.push(HagcControlPoint {
                        x,
                        y,
                        m: tan(angle) as f32,
                    });
                }
                HagcGainCurve::new(pts)?
            };

            alternates.push(HagcAlternate {
                hdr_headroom: alt_headroom,
                mixing,
                curve,
            });
        }

        Self::validate_parts(baseline_hdr_headroom, chromaticities, &alternates)?;
        Ok(Self {
            hdr_reference_white,
            has_custom_reference_white: custom_ref_white,
            tone_map_enabled: true,
            baseline_hdr_headroom,
            use_reference_white_tone_mapping: false,
            chromaticities,
            alternates,
        })
    }

    /// Serialize to raw SMPTE ST 2094-50:2026 payload bytes.
    ///
    /// Re-encodes floating-point parameters into SMPTE ST 2094-50 fixed-point
    /// wire precision. Rejects wrong-sign gains, post-quantization headroom
    /// collisions, or custom mixing weights that round to all zeros.
    pub fn to_st2094_50_bytes(&self) -> Result<Vec<u8>, &'static str> {
        let mut out = Vec::new();
        out.push(0u8);
        let mut flags = 0u8;
        if self.has_custom_reference_white {
            flags |= 1 << 7;
        }
        if self.tone_map_enabled {
            flags |= 1 << 6;
        }
        out.push(flags);

        if self.has_custom_reference_white {
            let raw = (self.hdr_reference_white * 5.0)
                .round()
                .clamp(1.0, 50_000.0) as u16;
            out.extend_from_slice(&raw.to_be_bytes());
        }

        if !self.tone_map_enabled {
            return Ok(out);
        }

        let base_raw = (self.baseline_hdr_headroom * 10_000.0)
            .round()
            .clamp(0.0, 60_000.0) as u16;
        out.extend_from_slice(&base_raw.to_be_bytes());

        if self.use_reference_white_tone_mapping {
            out.push(1u8 << 7);
            return Ok(out);
        }

        if self.alternates.len() > MAX_ALTERNATE_IMAGES {
            return Err("HAGC supports at most 4 alternate images");
        }
        let num_alts = self.alternates.len() as u8;
        out.push((num_alts << 4) | (self.chromaticities.mode_bits() << 2));

        if let HagcChromaticities::Custom(coords) = self.chromaticities {
            self.chromaticities.validate()?;
            for c in coords {
                let raw = (c * 50_000.0).round().clamp(0.0, 50_000.0) as u16;
                out.extend_from_slice(&raw.to_be_bytes());
            }
        }

        let mut prev_alt_raw: Option<u16> = None;
        for alt in &self.alternates {
            let alt_raw = (alt.hdr_headroom * 10_000.0).round().clamp(0.0, 60_000.0) as u16;
            if alt_raw == base_raw {
                return Err("HAGC alternate headroom collides with baseline after quantization");
            }
            if let Some(prev) = prev_alt_raw
                && alt_raw <= prev
            {
                return Err("HAGC alternate headrooms collide after quantization");
            }
            prev_alt_raw = Some(alt_raw);

            let expect_non_negative = base_raw < alt_raw;
            let pts = alt.curve.points();
            for p in pts {
                if expect_non_negative && p.y < 0.0 || !expect_non_negative && p.y > 0.0 {
                    return Err("HAGC control point gain sign cannot be encoded in wire format");
                }
            }

            out.extend_from_slice(&alt_raw.to_be_bytes());

            match alt.mixing {
                HagcComponentMixing::MaxRgb => out.push(0u8 << 6),
                HagcComponentMixing::PerComponent => out.push(1u8 << 6),
                HagcComponentMixing::MaxAndMean => out.push(2u8 << 6),
                HagcComponentMixing::Custom {
                    red,
                    green,
                    blue,
                    max,
                    min,
                    component,
                } => {
                    let coeffs = [red, green, blue, max, min, component];
                    let mut raw_coeffs = [0u16; 6];
                    let mut mask = 0u8;
                    for (idx, &v) in coeffs.iter().enumerate() {
                        let q = (v * 50_000.0).round().clamp(0.0, 50_000.0) as u16;
                        if q > 0 {
                            mask |= 1u8 << (5 - idx);
                            raw_coeffs[idx] = q;
                        }
                    }
                    if mask == 0 {
                        return Err("HAGC custom mixing weights quantize to all zeros");
                    }
                    out.push((3u8 << 6) | mask);
                    for (idx, &q) in raw_coeffs.iter().enumerate() {
                        if (mask >> (5 - idx)) & 1 != 0 {
                            out.extend_from_slice(&q.to_be_bytes());
                        }
                    }
                }
            }

            let last_idx = (pts.len() - 1).min(31) as u8;
            let pchip = alt.curve.is_pchip();
            out.push((last_idx << 3) | ((pchip as u8) << 2));

            for p in pts {
                let raw_x = (p.x * 1_000.0).round().clamp(0.0, 64_000.0) as u16;
                out.extend_from_slice(&raw_x.to_be_bytes());
            }
            for p in pts {
                let raw_y = (p.y.abs() * 10_000.0).round().clamp(0.0, 60_000.0) as u16;
                out.extend_from_slice(&raw_y.to_be_bytes());
            }
            if !pchip {
                for p in pts {
                    let theta = (atan(p.m as f64) * (36_000.0 / std::f64::consts::PI) + 18_000.0)
                        .round()
                        .clamp(1.0, 35_999.0) as u16;
                    out.extend_from_slice(&theta.to_be_bytes());
                }
            }
        }

        Ok(out)
    }

    /// Parse a full ICC `'hagc'` tag (`b"hagc"`, 4 zero bytes, 4-byte length, ST 2094-50 payload).
    pub fn from_icc_tag_bytes(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() < 12 {
            return Err("truncated ICC 'hagc' tag");
        }
        if &bytes[0..4] != b"hagc" || bytes[4..8] != [0, 0, 0, 0] {
            return Err("invalid ICC 'hagc' header");
        }
        let payload_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        let payload = bytes
            .get(12..12usize.saturating_add(payload_len))
            .ok_or("truncated SMPTE ST 2094-50 payload in ICC 'hagc' tag")?;
        Self::from_st2094_50_bytes(payload)
    }

    /// Serialize to a 4-byte-aligned ICC `'hagc'` tag payload.
    pub fn to_icc_tag_bytes(&self) -> Result<Vec<u8>, &'static str> {
        let payload = self.to_st2094_50_bytes()?;
        let mut out = Vec::with_capacity(12 + ((payload.len() + 3) & !3));
        out.extend_from_slice(b"hagc");
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&payload);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        Ok(out)
    }
}

fn build_rwtmo_alternates(baseline_hdr_headroom: f32) -> Vec<HagcAlternate> {
    if baseline_hdr_headroom <= 0.0 {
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
            pts.push(HagcControlPoint {
                x: x as f32,
                y: log_y as f32,
                m: log_m as f32,
            });
        }
        out.push(HagcAlternate {
            hdr_headroom: h_alt as f32,
            mixing: HagcComponentMixing::MaxRgb,
            curve: HagcGainCurve {
                points: pts,
                pchip_slopes: false,
            },
        });
    }
    out
}

#[derive(Clone, Debug)]
struct WeightedCurve {
    weight: f32,
    mixing: CompiledMixing,
    curve: HagcGainCurve,
}

impl WeightedCurve {
    #[inline]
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
    pub(crate) fn from_metadata(
        meta: &HagcMetadata,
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
                mixing: alt.mixing.compile().unwrap_or(CompiledMixing::MaxRgb),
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

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn u8(&mut self) -> Result<u8, &'static str> {
        let b = *self
            .buf
            .get(self.pos)
            .ok_or("unexpected end of HAGC data")?;
        self.pos += 1;
        Ok(b)
    }

    fn u16(&mut self) -> Result<u16, &'static str> {
        let slice = self
            .buf
            .get(self.pos..self.pos + 2)
            .ok_or("unexpected end of HAGC data")?;
        self.pos += 2;
        Ok(u16::from_be_bytes([slice[0], slice[1]]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_fixed_vectors_and_security_regressions() {
        // Shared RWTMO byte vector matching zentone#61.
        let rwtmo_bytes: [u8; 5] = [0x00, 0x40, 0x59, 0xDC, 0x80];
        let meta = HagcMetadata::from_st2094_50_bytes(&rwtmo_bytes).unwrap();
        assert_eq!(meta.to_st2094_50_bytes().unwrap(), rwtmo_bytes);
        let sdr = meta.compile(0.0);
        assert!((sdr.map_rgb([1.0, 1.0, 1.0])[0] - 0.5).abs() < 1e-3);

        // Shared 1-alternate PCHIP byte vector matching zentone#61.
        let pchip_bytes: [u8; 17] = [
            0x00, 0x40, 0x4E, 0x20, 0x14, 0x00, 0x00, 0x00, 0x0C, 0x03, 0xE8, 0x0F, 0xA0, 0x00,
            0x00, 0x4E, 0x20,
        ];
        let p_meta = HagcMetadata::from_st2094_50_bytes(&pchip_bytes).unwrap();
        assert_eq!(p_meta.to_st2094_50_bytes().unwrap(), pchip_bytes);
        let p_tm = p_meta.compile(0.0);
        let out = p_tm.map_rgb([2.5, 1.25, 0.5]);
        assert!((out[0] - 1.25).abs() < 1e-4);

        // M1: 1-point curve + NaN/Inf never panics.
        let one_pt = HagcMetadata::new(
            2.0,
            HagcChromaticities::Bt2020,
            vec![HagcAlternate {
                hdr_headroom: 0.0,
                mixing: HagcComponentMixing::MaxRgb,
                curve: HagcGainCurve::new(vec![HagcControlPoint {
                    x: 1.0,
                    y: -1.0,
                    m: 0.0,
                }])
                .unwrap(),
            }],
        )
        .unwrap();
        let tm1 = one_pt.compile_icc(0.0);
        for s in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let _ = tm1.map_rgb([s, 0.5, 0.5]);
            let _ = tm1.map_rgb([s, s, s]);
        }

        // M2: Steep wire slopes produce finite outputs for finite pixels.
        let mut steep = vec![0x00, 0x40];
        steep.extend_from_slice(&20_000u16.to_be_bytes());
        steep.push((1u8 << 4) | (2u8 << 2));
        steep.extend_from_slice(&0u16.to_be_bytes());
        steep.push(0x00);
        steep.push(1u8 << 3);
        steep.extend_from_slice(&0u16.to_be_bytes());
        steep.extend_from_slice(&64_000u16.to_be_bytes());
        steep.extend_from_slice(&0u16.to_be_bytes());
        steep.extend_from_slice(&0u16.to_be_bytes());
        steep.extend_from_slice(&35_999u16.to_be_bytes());
        steep.extend_from_slice(&35_999u16.to_be_bytes());
        let tm2 = HagcMetadata::from_st2094_50_bytes(&steep)
            .unwrap()
            .compile_icc(0.0);
        let mapped = tm2.map_rgb([1.0, 0.0, 0.5]);
        assert!(mapped.iter().all(|v| v.is_finite()));
        assert_eq!(mapped[1], 0.0);

        // M4: Alternate count 5 clamped to 4; non-zero reserved mixing bits rejected.
        let mut five = vec![0x00, 0x40];
        five.extend_from_slice(&50_000u16.to_be_bytes());
        five.push((5u8 << 4) | (2u8 << 2));
        for i in 0..4u16 {
            five.extend_from_slice(&(i * 10_000).to_be_bytes());
            five.push(0x00);
            five.push(0x04);
            five.extend_from_slice(&1_000u16.to_be_bytes());
            five.extend_from_slice(&5_000u16.to_be_bytes());
        }
        assert_eq!(
            HagcMetadata::from_st2094_50_bytes(&five)
                .unwrap()
                .alternates()
                .len(),
            4
        );
        let mut bad_mix = vec![0x00, 0x40];
        bad_mix.extend_from_slice(&20_000u16.to_be_bytes());
        bad_mix.push((1u8 << 4) | (2u8 << 2));
        bad_mix.extend_from_slice(&0u16.to_be_bytes());
        bad_mix.push(0x01); // MaxRgb with non-zero reserved bit
        bad_mix.push(0x04);
        bad_mix.extend_from_slice(&1_000u16.to_be_bytes());
        bad_mix.extend_from_slice(&0u16.to_be_bytes());
        assert!(HagcMetadata::from_st2094_50_bytes(&bad_mix).is_err());

        // M5: Wrong-sign Y fails serialization.
        let bad_sign = HagcMetadata::new(
            2.0,
            HagcChromaticities::Bt2020,
            vec![HagcAlternate {
                hdr_headroom: 0.0,
                mixing: HagcComponentMixing::MaxRgb,
                curve: HagcGainCurve::from_pchip_points(&[(1.0, 1.0)]).unwrap(),
            }],
        )
        .unwrap();
        assert!(bad_sign.to_st2094_50_bytes().is_err());

        // M7: Zero-alternate SMPTE identity vs ICC clamp.
        let zero_alt = HagcMetadata::new(2.0, HagcChromaticities::Bt2020, Vec::new()).unwrap();
        assert_eq!(
            zero_alt.compile(1.0).map_rgb([-0.5, 1.2, 5.0]),
            [-0.5, 1.2, 5.0]
        );
        assert_eq!(
            zero_alt.compile_icc(1.0).map_rgb([-0.5, 1.2, 5.0]),
            [0.0, 1.2, 2.0]
        );

        // S3: +inf target headroom clamps to 6.0, not SDR.
        assert_eq!(
            meta.compile(f32::INFINITY).map_rgb([3.0, 1.5, 0.5]),
            [3.0, 1.5, 0.5]
        );
    }
}
