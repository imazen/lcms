//! HAGC metadata, alternate images, and gain-application chromaticities.

use whereat::{At, at};

use super::rwtmo::build_rwtmo_alternates;
use super::{
    ComponentMixing, DEFAULT_HDR_REFERENCE_WHITE_NITS, Error, GainCurve, HagcTonemapper,
    MAX_ALTERNATE_IMAGES, MAX_HDR_HEADROOM_STOPS,
};

/// Chromaticity space in which an HAGC gain curve is applied
/// (ICC `'HAGC'` Gain Curve Chromaticities Mode `0..=3`).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Chromaticities {
    /// Mode 0: ITU-R BT.709 / sRGB primaries.
    Bt709,
    /// Mode 1: SMPTE EG 432-1 Display P3 primaries.
    DisplayP3,
    /// Mode 2: ITU-R BT.2020 primaries.
    Bt2020,
    /// Mode 3: Custom CIE 1931 `(x, y)` coordinates `[xR, yR, xG, yG, xB, yB, xw, yw]`.
    Custom([f32; 8]),
}

impl Chromaticities {
    /// Resolve to CIE 1931 `(x, y)` coordinates `[xR, yR, xG, yG, xB, yB, xw, yw]`.
    #[inline]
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

    /// Validate per SMPTE ST 2094-50 §6.5.2.
    #[cfg_attr(has_optimize_attr, optimize(size))]
    pub(crate) fn validate(self) -> Result<(), At<Error>> {
        let Self::Custom(c) = self else {
            return Ok(());
        };
        if c.iter()
            .any(|&v| !v.is_finite() || !(0.0..=1.0).contains(&v))
        {
            return Err(at!(Error::InvalidChromaticities));
        }
        let [xr, yr, xg, yg, xb, yb, xw, yw] = c;
        let v0x = (xg - xr) as f64;
        let v0y = (yg - yr) as f64;
        let v1x = (xb - xr) as f64;
        let v1y = (yb - yr) as f64;
        let det = v0x * v1y - v0y * v1x;
        if det.abs() <= 1e-6 {
            return Err(at!(Error::InvalidChromaticities));
        }
        let dx = (xw - xr) as f64;
        let dy = (yw - yr) as f64;
        let u = (dx * v1y - dy * v1x) / det;
        let v = (v0x * dy - v0y * dx) / det;
        let w = 1.0 - u - v;
        if u <= 0.0 || v <= 0.0 || w <= 0.0 {
            return Err(at!(Error::InvalidChromaticities));
        }
        Ok(())
    }

    #[inline]
    pub(crate) const fn mode_bits(self) -> u8 {
        match self {
            Self::Bt709 => 0,
            Self::DisplayP3 => 1,
            Self::Bt2020 => 2,
            Self::Custom(_) => 3,
        }
    }
}

/// A single alternate image gain function in HAGC metadata.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Alternate {
    /// Target headroom for this alternate image, in log2 stops (`0.0..=6.0`).
    pub hdr_headroom: f32,
    /// Input component mixing function.
    pub mixing: ComponentMixing,
    /// Piecewise cubic Hermite log2-gain curve.
    pub curve: GainCurve,
}

impl Alternate {
    /// Construct an alternate image gain function.
    #[inline]
    #[must_use]
    pub const fn new(hdr_headroom: f32, mixing: ComponentMixing, curve: GainCurve) -> Self {
        Self {
            hdr_headroom,
            mixing,
            curve,
        }
    }
}

/// Complete SMPTE ST 2094-50:2026 / ICC `'HAGC'` Headroom Adaptive Gain Curve metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct Metadata {
    pub(crate) hdr_reference_white: f32,
    pub(crate) has_custom_reference_white: bool,
    pub(crate) tone_map_enabled: bool,
    pub(crate) baseline_hdr_headroom: f32,
    pub(crate) use_reference_white_tone_mapping: bool,
    pub(crate) chromaticities: Chromaticities,
    pub(crate) alternates: Vec<Alternate>,
}

impl Metadata {
    #[cfg_attr(has_optimize_attr, optimize(size))]
    pub(crate) fn validate_parts(
        baseline_hdr_headroom: f32,
        chromaticities: Chromaticities,
        alternates: &[Alternate],
    ) -> Result<(), At<Error>> {
        if !baseline_hdr_headroom.is_finite()
            || !(0.0..=MAX_HDR_HEADROOM_STOPS).contains(&baseline_hdr_headroom)
        {
            return Err(at!(Error::InvalidHeadroom));
        }
        if alternates.len() > MAX_ALTERNATE_IMAGES {
            return Err(at!(Error::TooManyAlternates(alternates.len())));
        }
        chromaticities.validate()?;
        for (i, alt) in alternates.iter().enumerate() {
            if !alt.hdr_headroom.is_finite()
                || !(0.0..=MAX_HDR_HEADROOM_STOPS).contains(&alt.hdr_headroom)
                || alt.hdr_headroom == baseline_hdr_headroom
            {
                return Err(at!(Error::InvalidHeadroom));
            }
            if i > 0 && alt.hdr_headroom <= alternates[i - 1].hdr_headroom {
                return Err(at!(Error::InvalidHeadroom));
            }
        }
        Ok(())
    }

    /// Construct HAGC metadata using SMPTE ST 2094-50 Clause C.3.8 / ISO 22028-5 RWTMO.
    #[cfg_attr(has_optimize_attr, optimize(size))]
    pub fn reference_white_tone_map(baseline_hdr_headroom: f32) -> Result<Self, At<Error>> {
        if !baseline_hdr_headroom.is_finite()
            || !(0.0..=MAX_HDR_HEADROOM_STOPS).contains(&baseline_hdr_headroom)
        {
            return Err(at!(Error::InvalidHeadroom));
        }
        let alternates = build_rwtmo_alternates(baseline_hdr_headroom);
        Ok(Self {
            hdr_reference_white: DEFAULT_HDR_REFERENCE_WHITE_NITS,
            has_custom_reference_white: false,
            tone_map_enabled: true,
            baseline_hdr_headroom,
            use_reference_white_tone_mapping: true,
            chromaticities: Chromaticities::Bt2020,
            alternates,
        })
    }

    /// Construct explicit HAGC metadata with custom alternate images.
    #[cfg_attr(has_optimize_attr, optimize(size))]
    pub fn new(
        baseline_hdr_headroom: f32,
        chromaticities: Chromaticities,
        alternates: Vec<Alternate>,
    ) -> Result<Self, At<Error>> {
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
    #[cfg_attr(has_optimize_attr, optimize(size))]
    pub fn with_hdr_reference_white(mut self, nits: f32) -> Result<Self, At<Error>> {
        if !nits.is_finite() || nits <= 0.0 || nits > 10_000.0 {
            return Err(at!(Error::InvalidReferenceWhite));
        }
        self.hdr_reference_white = nits;
        self.has_custom_reference_white = true;
        Ok(self)
    }

    /// HDR Reference White luminance in cd/m² (default `203.0`).
    #[inline]
    #[must_use]
    pub const fn hdr_reference_white(&self) -> f32 {
        self.hdr_reference_white
    }

    /// Whether the metadata carries headroom-adaptive tone mapping parameters.
    #[inline]
    #[must_use]
    pub const fn tone_map_enabled(&self) -> bool {
        self.tone_map_enabled
    }

    /// Baseline HDR headroom in log2 stops (`0.0..=6.0`).
    #[inline]
    #[must_use]
    pub const fn baseline_hdr_headroom(&self) -> f32 {
        self.baseline_hdr_headroom
    }

    /// Whether the Reference White Tone Mapping flag (Clause C.3.8) is set.
    #[inline]
    #[must_use]
    pub const fn uses_reference_white_tone_mapping(&self) -> bool {
        self.use_reference_white_tone_mapping
    }

    /// Gain application color space chromaticities.
    #[inline]
    #[must_use]
    pub const fn chromaticities(&self) -> Chromaticities {
        self.chromaticities
    }

    /// Alternate image gain functions (sorted by `hdr_headroom`).
    #[inline]
    #[must_use]
    pub fn alternates(&self) -> &[Alternate] {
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
}
