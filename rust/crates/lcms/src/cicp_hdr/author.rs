//! Conforming ICC.1 Clause 8.7.1 High Dynamic Range (HDR) ColorSpace Profile authoring.

use crate::fixed::{double_to_s15_fixed16, quick_saturate_word};
use crate::gamma::{build_gamma, build_tabulated_tone_curve16};
use crate::hagc::{Metadata, SIG_HAGC_TAG};
use crate::lut::{
    MAX_ENCODEABLE_XYZ, StageLoc, pipeline_alloc, stage_alloc_clut16bit,
    stage_alloc_identity_curves, stage_alloc_matrix, stage_alloc_tone_curves,
    stage_sample_clut16bit,
};
use crate::math::pow;
use crate::named::{Wchar, dict_add_entry, dict_alloc, mlu_alloc, mlu_set_wide};
use crate::profile::{self, IccProfile};
use crate::signatures::colorspace as cs;
use crate::signatures::profileclass as pc;
use crate::signatures::tag as tags;
use crate::tagtypes::TagObject;
use crate::types::{CieXyz, INTENT_RELATIVE_COLORIMETRIC};

use super::stage::try_build_cicp_input_pipeline;
use super::tables::{D50_XYZ, is_supported_transfer, mat3_inv};
use super::transfer::{transfer_encode_rgb, transfer_encode_scalar};
use super::{CicpInfo, CicpPolicy, HdrImageMetadata, HdrToneMap};

/// Build a conforming ICC.1 Clause 8.7.1 High Dynamic Range (HDR) ColorSpace Profile.
#[cfg_attr(has_optimize_attr, optimize(size))]
pub(crate) fn create_hdr_colorspace_profile(
    ctx: Option<crate::context::Context>,
    description: &str,
    cicp: &CicpInfo,
    hagc: Option<&Metadata>,
    meta: Option<&HdrImageMetadata>,
    image_specific: bool,
) -> Option<Box<IccProfile>> {
    if cicp.signal.matrix_coefficients != 0
        || cicp.signal.video_full_range_flag > 1
        || !is_supported_transfer(cicp.signal.transfer_characteristics)
        || (!cicp.is_hdr_transfer() && hagc.is_none())
    {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_NOT_SUITABLE,
            "HDR ColorSpace Profile requires RGB CICP with Linear/PQ/HLG transfer or an HAGC tag",
        );
        return None;
    }
    if cicp.signal.colour_primaries == 2 && cicp.chromaticities.is_none() {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_NOT_SUITABLE,
            "ColourPrimaries 2 in an HDR ColorSpace Profile requires 44-byte custom chromaticities",
        );
        return None;
    }
    if cicp.signal.colour_primaries != 2 && cicp.chromaticities.is_some() {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_NOT_SUITABLE,
            "custom CICP chromaticities are only valid when colour_primaries == 2",
        );
        return None;
    }
    if let Some(coords) = cicp.chromaticities
        && coords
            .iter()
            .any(|&v| !v.is_finite() || !(-32_768.0..=32_767.999_985).contains(&v))
    {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_RANGE,
            "custom CICP chromaticity coordinates must be finite s15Fixed16 values",
        );
        return None;
    }
    if image_specific && hagc.is_none() {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_NOT_SUITABLE,
            "image_specific requires an HAGC tag",
        );
        return None;
    }
    if let (Some(h), Some(m)) = (hagc, meta)
        && let Some(crwl) = m.content_reference_white_nits
        && crwl.is_finite()
        && crwl > 0.0
        && (h.hdr_reference_white() - crwl).abs() > 0.5
    {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_RANGE,
            "HAGC hdr_reference_white conflicts with meta CRWL (must match within 0.5 cd/m²)",
        );
        return None;
    }
    let Some(m_d50) = cicp.to_xyz_d50_matrix() else {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_NOT_SUITABLE,
            "CICP primaries are unsupported or degenerate",
        );
        return None;
    };
    let Some(m_d50_inv) = mat3_inv(m_d50) else {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_NOT_SUITABLE,
            "CICP primaries matrix is singular",
        );
        return None;
    };
    let Some(luma) = cicp.native_luma_weights() else {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_NOT_SUITABLE,
            "CICP primaries cannot derive luminance weights",
        );
        return None;
    };

    let mut icc = profile::create_profile_placeholder(ctx);
    icc.version = 0x0440_0000;
    icc.device_class = pc::SigColorSpaceClass;
    icc.color_space = cs::SigRgbData;
    icc.pcs = cs::SigXYZData;
    icc.rendering_intent = INTENT_RELATIVE_COLORIMETRIC;
    if image_specific && hagc.is_some() {
        icc.flags |= 0x3;
    }

    let to_wide = |s: &str| -> Vec<Wchar> { s.chars().map(|c| c as Wchar).collect() };

    let mut desc = mlu_alloc(None, 1)?;
    let mut cprt = mlu_alloc(None, 1)?;
    if !mlu_set_wide(&mut desc, b"en", b"US", &to_wide(description))
        || !mlu_set_wide(
            &mut cprt,
            b"en",
            b"US",
            &to_wide("No copyright, use freely"),
        )
    {
        return None;
    }
    if !profile::cms_write_tag(
        &mut icc,
        tags::SigProfileDescriptionTag,
        Some(TagObject::Mlu(desc)),
    ) || !profile::cms_write_tag(&mut icc, tags::SigCopyrightTag, Some(TagObject::Mlu(cprt)))
    {
        return None;
    }

    let d50 = CieXyz {
        X: D50_XYZ[0],
        Y: D50_XYZ[1],
        Z: D50_XYZ[2],
    };
    if !profile::cms_write_tag(
        &mut icc,
        tags::SigMediaWhitePointTag,
        Some(TagObject::Xyz(d50)),
    ) {
        return None;
    }
    if let Some(brad) = cicp.bradford_to_d50() {
        let is_identity = (0..3).all(|r| {
            (0..3).all(|c| {
                let target = if r == c { 1.0 } else { 0.0 };
                (brad[r][c] - target).abs() < 1e-4
            })
        });
        if !is_identity {
            let flat = vec![
                brad[0][0], brad[0][1], brad[0][2], brad[1][0], brad[1][1], brad[1][2], brad[2][0],
                brad[2][1], brad[2][2],
            ];
            if !profile::cms_write_tag(
                &mut icc,
                tags::SigChromaticAdaptationTag,
                Some(TagObject::S15Fixed16(flat)),
            ) {
                return None;
            }
        }
    }

    if !profile::cms_write_tag(
        &mut icc,
        tags::SigcicpTag,
        Some(TagObject::VideoSignal(cicp.signal)),
    ) {
        return None;
    }
    if let Some(coords) = cicp.chromaticities {
        let fixed: [i32; 8] = std::array::from_fn(|k| double_to_s15_fixed16(coords[k]));
        let raw = crate::spec::encode_cicp(cicp.signal, Some(fixed));
        let idx = profile::search_tag(&icc, tags::SigcicpTag, true) as usize;
        icc.tag_sizes[idx] = raw.len() as u32;
        icc.tag_raw[idx] = Some(raw);
        if !crate::spec::enabled(icc.ctx.as_ref()) {
            icc.tag_save_as_raw[idx] = true;
        }
    }

    if let Some(h) = hagc {
        let raw = match h.to_icc_tag_bytes() {
            Ok(b) => b,
            Err(e) => {
                crate::err::signal_error(
                    icc.ctx.as_ref(),
                    crate::types::ERROR_RANGE,
                    &format!("invalid HAGC metadata: {}", e.error()),
                );
                return None;
            }
        };
        if !profile::cms_write_raw_tag(&mut icc, SIG_HAGC_TAG, &raw) {
            return None;
        }
    }

    if let Some(m) = meta {
        let pos = |opt: Option<f32>| opt.filter(|v| v.is_finite() && *v > 0.0);
        let nonneg = |opt: Option<f32>| opt.filter(|v| v.is_finite() && *v >= 0.0);
        let has_crwl = pos(m.content_reference_white_nits).is_some();
        let has_mdcv = pos(m.mastering_display_max_nits).is_some()
            || pos(m.mastering_display_min_nits).is_some()
            || m.mastering_display_primaries.is_some();
        let has_cll = pos(m.content_light_level_max_nits).is_some()
            || pos(m.content_light_level_avg_nits).is_some()
            || m.content_light_level_primaries.is_some();
        let has_ccv = pos(m.content_color_volume_max_nits).is_some()
            || pos(m.content_color_volume_avg_nits).is_some()
            || pos(m.content_color_volume_min_nits).is_some()
            || m.content_color_volume_primaries.is_some();

        if has_crwl || has_mdcv || has_cll || has_ccv {
            let mut dict = dict_alloc(None);
            if let Some(crwl) = pos(m.content_reference_white_nits) {
                let v = format!("{crwl}");
                dict_add_entry(&mut dict, &to_wide("CRWL"), Some(&to_wide(&v)), None, None);
            }
            if has_mdcv {
                let max_l = nonneg(m.mastering_display_max_nits).unwrap_or(0.0);
                let min_l = nonneg(m.mastering_display_min_nits).unwrap_or(0.0);
                let prim = m
                    .mastering_display_primaries
                    .unwrap_or(cicp.signal.colour_primaries);
                let v = format!("{max_l}, {min_l}, {prim}");
                dict_add_entry(&mut dict, &to_wide("MDCV"), Some(&to_wide(&v)), None, None);
            }
            if has_cll {
                let max_l = nonneg(m.content_light_level_max_nits).unwrap_or(0.0);
                let avg_l = nonneg(m.content_light_level_avg_nits).unwrap_or(0.0);
                let prim = m
                    .content_light_level_primaries
                    .unwrap_or(cicp.signal.colour_primaries);
                let v = format!("{max_l}, {avg_l}, {prim}");
                dict_add_entry(&mut dict, &to_wide("CLL"), Some(&to_wide(&v)), None, None);
            }
            if has_ccv {
                let max_l = nonneg(m.content_color_volume_max_nits).unwrap_or(0.0);
                let avg_l = nonneg(m.content_color_volume_avg_nits).unwrap_or(0.0);
                let min_l = nonneg(m.content_color_volume_min_nits).unwrap_or(0.0);
                let prim = m
                    .content_color_volume_primaries
                    .unwrap_or(cicp.signal.colour_primaries);
                let v = format!("{max_l}, {avg_l}, {min_l}, {prim}");
                dict_add_entry(&mut dict, &to_wide("CCV"), Some(&to_wide(&v)), None, None);
            }
            if !profile::cms_write_tag(
                &mut icc,
                tags::SigMetaTag,
                Some(TagObject::Dictionary(dict)),
            ) {
                return None;
            }
        }
    }

    let sdr_in_pipe = try_build_cicp_input_pipeline(
        &mut icc,
        CicpPolicy::HdrColorSpaceOnly,
        HdrToneMap::TargetHeadroom { stops: 0.0 },
        false,
        true,
    )?;

    // Effective luminances for fallback LUT generation (matching stage.rs precedence).
    let eff_meta = HdrImageMetadata::from_profile(&icc);
    let crwl_nits = (hagc
        .map(|h| h.hdr_reference_white())
        .unwrap_or_else(|| eff_meta.effective_reference_white_nits()) as f64)
        .clamp(1.0, 10_000.0);
    let lw_nits = (eff_meta.effective_mastering_max_nits() as f64).clamp(10.0, 100_000.0);
    let tc = cicp.signal.transfer_characteristics;
    let narrow = cicp.signal.video_full_range_flag == 0;

    // AToB0 (Device RGB -> PCSXYZ, SDR tone-mapped):
    // Keep CLUT outputs in perceptual PCSXYZ^(1/3) space and apply exact
    // parametric gamma 3.0 in B-curves so dark shadows are tightly resolved on 17^3.
    // For linear input (tc == 8), also shape input with A-curves = gamma (1/3).
    const FALLBACK_SHAPER_GAMMA: f64 = 3.0;
    let gamma_fwd = build_gamma(icc.ctx.as_ref(), FALLBACK_SHAPER_GAMMA)?;
    let gamma_inv = build_gamma(icc.ctx.as_ref(), 1.0 / FALLBACK_SHAPER_GAMMA)?;

    let mut a2b0 = pipeline_alloc(icc.ctx.as_ref(), 3, 3)?;
    let a_in = if tc == 8 {
        stage_alloc_tone_curves(
            icc.ctx.as_ref(),
            3,
            Some(&[&gamma_inv, &gamma_inv, &gamma_inv]),
        )?
    } else {
        stage_alloc_identity_curves(icc.ctx.as_ref(), 3)?
    };
    let mut a_clut = stage_alloc_clut16bit(icc.ctx.as_ref(), 17, 3, 3, None)?;
    let a_out = stage_alloc_tone_curves(
        icc.ctx.as_ref(),
        3,
        Some(&[&gamma_fwd, &gamma_fwd, &gamma_fwd]),
    )?;
    let ok_a = stage_sample_clut16bit(
        &mut a_clut,
        &mut |inp, out| {
            let mut f_in = [
                inp[0] as f32 / 65535.0,
                inp[1] as f32 / 65535.0,
                inp[2] as f32 / 65535.0,
            ];
            if tc == 8 {
                for ch in &mut f_in {
                    *ch = pow(*ch as f64, FALLBACK_SHAPER_GAMMA) as f32;
                }
            }
            let mut f_out = [0.0f32; 3];
            sdr_in_pipe.eval_float(&f_in, &mut f_out);
            for k in 0..3 {
                let y = (f_out[k] as f64).clamp(0.0, 1.0);
                let shaped = if y <= 0.0 {
                    0.0
                } else {
                    pow(y, 1.0 / FALLBACK_SHAPER_GAMMA)
                };
                out[k] = quick_saturate_word(shaped * 65535.0);
            }
            1
        },
        0,
    );
    if !ok_a
        || !a2b0.insert_stage(StageLoc::AtEnd, a_in)
        || !a2b0.insert_stage(StageLoc::AtEnd, a_clut)
        || !a2b0.insert_stage(StageLoc::AtEnd, a_out)
    {
        return None;
    }

    // BToA0 (PCSXYZ -> Device RGB, SDR diffuse white Y = 1.0 -> CRWL):
    // Use B(identity) -> Matrix(M_d50_inv * MAX_ENCODEABLE_XYZ) to convert linear
    // PCSXYZ directly to linear device RGB [0, 1], then:
    // - For separable transfers (PQ, Linear, sRGB, BT.709, ...): M-curves hold an
    //   exact 4096-entry 1D encode curve (no CLUT quantization at all!).
    // - For HLG (cross-channel inverse OOTF): M-curves apply x^(1/2.4) perceptual
    //   shaping into a 17^3 CLUT -> A(identity), keeping shadow accuracy tight.
    let mut b2a0 = pipeline_alloc(icc.ctx.as_ref(), 3, 3)?;
    let b_in = stage_alloc_identity_curves(icc.ctx.as_ref(), 3)?;
    let mat_flat = [
        m_d50_inv[0][0] * MAX_ENCODEABLE_XYZ,
        m_d50_inv[0][1] * MAX_ENCODEABLE_XYZ,
        m_d50_inv[0][2] * MAX_ENCODEABLE_XYZ,
        m_d50_inv[1][0] * MAX_ENCODEABLE_XYZ,
        m_d50_inv[1][1] * MAX_ENCODEABLE_XYZ,
        m_d50_inv[1][2] * MAX_ENCODEABLE_XYZ,
        m_d50_inv[2][0] * MAX_ENCODEABLE_XYZ,
        m_d50_inv[2][1] * MAX_ENCODEABLE_XYZ,
        m_d50_inv[2][2] * MAX_ENCODEABLE_XYZ,
    ];
    let b_mat = stage_alloc_matrix(icc.ctx.as_ref(), 3, 3, &mat_flat, None)?;
    if tc != 18 {
        const N: usize = 4096;
        let mut tbl = vec![0u16; N];
        for (i, slot) in tbl.iter_mut().enumerate() {
            let l = i as f64 / (N - 1) as f64;
            let mut enc = transfer_encode_scalar(tc, l, crwl_nits);
            if narrow {
                enc = enc * (56064.0 / 65535.0) + (4096.0 / 65535.0);
            }
            *slot = quick_saturate_word(enc * 65535.0);
        }
        let enc_curve = build_tabulated_tone_curve16(icc.ctx.as_ref(), N as u32, Some(&tbl))?;
        let b_m = stage_alloc_tone_curves(
            icc.ctx.as_ref(),
            3,
            Some(&[&enc_curve, &enc_curve, &enc_curve]),
        )?;
        if !b2a0.insert_stage(StageLoc::AtEnd, b_in)
            || !b2a0.insert_stage(StageLoc::AtEnd, b_mat)
            || !b2a0.insert_stage(StageLoc::AtEnd, b_m)
        {
            return None;
        }
    } else {
        let b_m = stage_alloc_tone_curves(
            icc.ctx.as_ref(),
            3,
            Some(&[&gamma_inv, &gamma_inv, &gamma_inv]),
        )?;
        let mut b_clut = stage_alloc_clut16bit(icc.ctx.as_ref(), 17, 3, 3, None)?;
        let b_a = stage_alloc_identity_curves(icc.ctx.as_ref(), 3)?;
        let ok_b = stage_sample_clut16bit(
            &mut b_clut,
            &mut |inp, out| {
                let lin = [
                    pow(inp[0] as f64 / 65535.0, FALLBACK_SHAPER_GAMMA),
                    pow(inp[1] as f64 / 65535.0, FALLBACK_SHAPER_GAMMA),
                    pow(inp[2] as f64 / 65535.0, FALLBACK_SHAPER_GAMMA),
                ];
                let mut enc = transfer_encode_rgb(18, lin, crwl_nits, lw_nits, luma);
                if narrow {
                    for c in &mut enc {
                        *c = *c * (56064.0 / 65535.0) + (4096.0 / 65535.0);
                    }
                }
                for k in 0..3 {
                    out[k] = quick_saturate_word(enc[k] * 65535.0);
                }
                1
            },
            0,
        );
        if !ok_b
            || !b2a0.insert_stage(StageLoc::AtEnd, b_in)
            || !b2a0.insert_stage(StageLoc::AtEnd, b_mat)
            || !b2a0.insert_stage(StageLoc::AtEnd, b_m)
            || !b2a0.insert_stage(StageLoc::AtEnd, b_clut)
            || !b2a0.insert_stage(StageLoc::AtEnd, b_a)
        {
            return None;
        }
    }

    if !profile::cms_write_tag(&mut icc, tags::SigAToB0Tag, Some(TagObject::LutA2B(a2b0)))
        || !profile::cms_write_tag(&mut icc, tags::SigBToA0Tag, Some(TagObject::LutB2A(b2a0)))
    {
        return None;
    }

    Some(icc)
}
