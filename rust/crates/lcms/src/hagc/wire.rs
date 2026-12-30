//! Binary parser and serializer for SMPTE ST 2094-50:2026 payloads and
//! ICC `'hagc'` tags.

use whereat::{At, at};

use crate::math::{atan, tan};

use super::rwtmo::build_rwtmo_alternates;
use super::{
    Alternate, Chromaticities, ComponentMixing, ControlPoint, DEFAULT_HDR_REFERENCE_WHITE_NITS,
    Error, GainCurve, MAX_ALTERNATE_IMAGES, Metadata,
};

impl Metadata {
    /// Parse raw SMPTE ST 2094-50:2026 payload bytes.
    #[cfg_attr(has_optimize_attr, optimize(size))]
    pub fn from_st2094_50_bytes(bytes: &[u8]) -> Result<Self, At<Error>> {
        let mut r = Reader::new(bytes);
        let gen_info = r.u8()?;
        let min_app_version = (gen_info >> 2) & 0x07;
        if min_app_version > 0 {
            return Err(at!(Error::UnsupportedVersion(min_app_version)));
        }
        if (gen_info & 0x03) != 0 {
            return Err(at!(Error::NonZeroReservedBits));
        }

        let flags = r.u8()?;
        let custom_ref_white = (flags >> 7) & 1 != 0;
        let tone_map_enabled = (flags >> 6) & 1 != 0;
        if (flags & 0x3F) != 0 {
            return Err(at!(Error::NonZeroReservedBits));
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
                chromaticities: Chromaticities::Bt2020,
                alternates: Vec::new(),
            });
        }

        let baseline_hdr_headroom = r.u16()?.min(60_000) as f32 / 10_000.0;

        let hdr_flags = r.u8()?;
        let rwtm_flag = (hdr_flags >> 7) & 1 != 0;
        let num_alts = (((hdr_flags >> 4) & 0x07) as usize).min(MAX_ALTERNATE_IMAGES);
        let chrom_mode = (hdr_flags >> 2) & 0x03;
        let common_mixing = (hdr_flags >> 1) & 1 != 0;
        let common_curve = hdr_flags & 1 != 0;

        if rwtm_flag {
            if (hdr_flags & 0x7F) != 0 {
                return Err(at!(Error::NonZeroReservedBits));
            }
            return Ok(Self {
                hdr_reference_white,
                has_custom_reference_white: custom_ref_white,
                tone_map_enabled: true,
                baseline_hdr_headroom,
                use_reference_white_tone_mapping: true,
                chromaticities: Chromaticities::Bt2020,
                alternates: build_rwtmo_alternates(baseline_hdr_headroom),
            });
        }

        let chromaticities = match chrom_mode {
            0 => Chromaticities::Bt709,
            1 => Chromaticities::DisplayP3,
            2 => Chromaticities::Bt2020,
            3 => {
                let mut coords = [0.0f32; 8];
                for c in &mut coords {
                    *c = r.u16()?.min(50_000) as f32 / 50_000.0;
                }
                let custom = Chromaticities::Custom(coords);
                custom.validate()?;
                custom
            }
            _ => unreachable!(),
        };

        let mut alternates: Vec<Alternate> = Vec::with_capacity(num_alts);
        let mut first_mixing: Option<ComponentMixing> = None;
        let mut first_xs: Option<Vec<f32>> = None;
        let mut first_pchip = false;

        for a in 0..num_alts {
            let alt_headroom = r.u16()?.min(60_000) as f32 / 10_000.0;
            if alt_headroom == baseline_hdr_headroom {
                return Err(at!(Error::InvalidHeadroom));
            }
            if a > 0 && alt_headroom <= alternates[a - 1].hdr_headroom {
                return Err(at!(Error::InvalidHeadroom));
            }

            let mixing = if a == 0 || !common_mixing {
                let mix_byte = r.u8()?;
                let mix_type = (mix_byte >> 6) & 0x03;
                let coeff_flags = mix_byte & 0x3F;
                let m = match mix_type {
                    0 => {
                        if coeff_flags != 0 {
                            return Err(at!(Error::NonZeroReservedBits));
                        }
                        ComponentMixing::max_rgb()
                    }
                    1 => {
                        if coeff_flags != 0 {
                            return Err(at!(Error::NonZeroReservedBits));
                        }
                        ComponentMixing::per_component()
                    }
                    2 => {
                        if coeff_flags != 0 {
                            return Err(at!(Error::NonZeroReservedBits));
                        }
                        ComponentMixing::max_and_mean()
                    }
                    3 => {
                        let mut coeffs = [0.0f32; 6];
                        for (idx, c) in coeffs.iter_mut().enumerate() {
                            if (coeff_flags >> (5 - idx)) & 1 != 0 {
                                *c = r.u16()?.min(50_000) as f32 / 50_000.0;
                            }
                        }
                        ComponentMixing::custom(
                            coeffs[0], coeffs[1], coeffs[2], coeffs[3], coeffs[4], coeffs[5],
                        )?
                    }
                    _ => unreachable!(),
                };
                if a == 0 {
                    first_mixing = Some(m);
                }
                m
            } else {
                first_mixing.ok_or_else(|| at!(Error::InvalidComponentMixing))?
            };

            let (xs, pchip) = if a == 0 || !common_curve {
                let curve_byte = r.u8()?;
                let last_idx = ((curve_byte >> 3) & 0x1F) as usize;
                let pchip_flag = (curve_byte >> 2) & 1 != 0;
                if (curve_byte & 0x03) != 0 {
                    return Err(at!(Error::NonZeroReservedBits));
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
                        .ok_or_else(|| at!(Error::InvalidControlPointCount(0)))?,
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
                GainCurve::from_pchip_points(&pairs)?
            } else {
                let mut pts = Vec::with_capacity(count);
                for (x, y) in xs.into_iter().zip(ys) {
                    let theta = r.u16()?.clamp(1, 35_999) as f64;
                    let angle = (theta - 18_000.0) * (std::f64::consts::PI / 36_000.0);
                    pts.push(ControlPoint {
                        x,
                        y,
                        m: tan(angle) as f32,
                    });
                }
                GainCurve::new(pts)?
            };

            alternates.push(Alternate {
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
    #[cfg_attr(has_optimize_attr, optimize(size))]
    pub fn to_st2094_50_bytes(&self) -> Result<Vec<u8>, At<Error>> {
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
            return Err(at!(Error::TooManyAlternates(self.alternates.len())));
        }
        let num_alts = self.alternates.len() as u8;
        out.push((num_alts << 4) | (self.chromaticities.mode_bits() << 2));

        if let Chromaticities::Custom(coords) = self.chromaticities {
            self.chromaticities.validate()?;
            let mut raw_coords = [0u16; 8];
            let mut quant_coords = [0.0f32; 8];
            for (k, &c) in coords.iter().enumerate() {
                let raw = (c * 50_000.0).round().clamp(0.0, 50_000.0) as u16;
                raw_coords[k] = raw;
                quant_coords[k] = raw as f32 / 50_000.0;
            }
            // Re-validate post-quantization so serialized bytes always re-parse.
            Chromaticities::Custom(quant_coords).validate()?;
            for raw in raw_coords {
                out.extend_from_slice(&raw.to_be_bytes());
            }
        }

        let mut prev_alt_raw: Option<u16> = None;
        for (a_idx, alt) in self.alternates.iter().enumerate() {
            let alt_raw = (alt.hdr_headroom * 10_000.0).round().clamp(0.0, 60_000.0) as u16;
            if alt_raw == base_raw {
                return Err(at!(Error::QuantizationCollision));
            }
            if let Some(prev) = prev_alt_raw
                && alt_raw <= prev
            {
                return Err(at!(Error::QuantizationCollision));
            }
            prev_alt_raw = Some(alt_raw);

            let expect_non_negative = base_raw < alt_raw;
            let pts = alt.curve.points();
            for (p_idx, p) in pts.iter().enumerate() {
                if expect_non_negative && p.y < 0.0 || !expect_non_negative && p.y > 0.0 {
                    return Err(at!(Error::UnrepresentableGainSign {
                        alternate: a_idx,
                        index: p_idx,
                    }));
                }
            }

            out.extend_from_slice(&alt_raw.to_be_bytes());

            match alt.mixing.mixing_type() {
                0 => out.push(0u8 << 6),
                1 => out.push(1u8 << 6),
                2 => out.push(2u8 << 6),
                3 => {
                    let coeffs = alt.mixing.raw_weights();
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
                        return Err(at!(Error::InvalidComponentMixing));
                    }
                    out.push((3u8 << 6) | mask);
                    for (idx, &q) in raw_coeffs.iter().enumerate() {
                        if (mask >> (5 - idx)) & 1 != 0 {
                            out.extend_from_slice(&q.to_be_bytes());
                        }
                    }
                }
                _ => unreachable!(),
            }

            let last_idx = (pts.len() - 1).min(31) as u8;
            let pchip = alt.curve.is_pchip();
            out.push((last_idx << 3) | ((pchip as u8) << 2));

            let mut raw_xs = Vec::with_capacity(pts.len());
            let mut raw_ys = Vec::with_capacity(pts.len());
            for p in pts {
                let raw_x = (p.x * 1_000.0).round().clamp(0.0, 64_000.0) as u16;
                let raw_y = (p.y.abs() * 10_000.0).round().clamp(0.0, 60_000.0) as u16;
                if let (Some(&px), Some(&py)) = (raw_xs.last(), raw_ys.last())
                    && (raw_x < px || (raw_x == px && raw_y != py))
                {
                    return Err(at!(Error::QuantizationCollision));
                }
                raw_xs.push(raw_x);
                raw_ys.push(raw_y);
            }
            for raw_x in raw_xs {
                out.extend_from_slice(&raw_x.to_be_bytes());
            }
            for raw_y in raw_ys {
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
    #[cfg_attr(has_optimize_attr, optimize(size))]
    pub fn from_icc_tag_bytes(bytes: &[u8]) -> Result<Self, At<Error>> {
        if bytes.len() < 12 {
            return Err(at!(Error::UnexpectedEof));
        }
        if &bytes[0..4] != b"hagc" || bytes[4..8] != [0, 0, 0, 0] {
            return Err(at!(Error::InvalidHeader));
        }
        let payload_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        let payload = bytes
            .get(12..12usize.saturating_add(payload_len))
            .ok_or_else(|| at!(Error::UnexpectedEof))?;
        Self::from_st2094_50_bytes(payload)
    }

    /// Serialize to a 4-byte-aligned ICC `'hagc'` tag payload.
    #[cfg_attr(has_optimize_attr, optimize(size))]
    pub fn to_icc_tag_bytes(&self) -> Result<Vec<u8>, At<Error>> {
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

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn u8(&mut self) -> Result<u8, At<Error>> {
        let b = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| at!(Error::UnexpectedEof))?;
        self.pos += 1;
        Ok(b)
    }

    fn u16(&mut self) -> Result<u16, At<Error>> {
        let slice = self
            .buf
            .get(self.pos..self.pos + 2)
            .ok_or_else(|| at!(Error::UnexpectedEof))?;
        self.pos += 2;
        Ok(u16::from_be_bytes([slice[0], slice[1]]))
    }
}
