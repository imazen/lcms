//! Conforming ICC.1 Clause 8.7.1 High Dynamic Range (HDR) ColorSpace Profile authoring.

use crate::fixed::{double_to_s15_fixed16, quick_saturate_word};
use crate::hagc::{Metadata, SIG_HAGC_TAG};
use crate::lut::{
    StageLoc, pipeline_alloc, stage_alloc_clut16bit, stage_alloc_identity_curves,
    stage_sample_clut16bit,
};
use crate::named::{Wchar, dict_add_entry, dict_alloc, mlu_alloc, mlu_set_wide};
use crate::profile::{self, IccProfile};
use crate::signatures::colorspace as cs;
use crate::signatures::profileclass as pc;
use crate::signatures::tag as tags;
use crate::tagtypes::TagObject;
use crate::types::{CieXyz, INTENT_RELATIVE_COLORIMETRIC};

use super::stage::{try_build_cicp_input_pipeline, try_build_cicp_output_pipeline};
use super::tables::{D50_XYZ, is_supported_transfer};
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
    let _m_d50 = cicp.to_xyz_d50_matrix()?;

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
        let raw = h.to_icc_tag_bytes().ok()?;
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
    let sdr_out_pipe = try_build_cicp_output_pipeline(
        &mut icc,
        CicpPolicy::HdrColorSpaceOnly,
        HdrToneMap::TargetHeadroom { stops: 0.0 },
        true,
    )?;

    let mut a2b0 = pipeline_alloc(icc.ctx.as_ref(), 3, 3)?;
    let a_in = stage_alloc_identity_curves(icc.ctx.as_ref(), 3)?;
    let mut a_clut = stage_alloc_clut16bit(icc.ctx.as_ref(), 17, 3, 3, None)?;
    let a_out = stage_alloc_identity_curves(icc.ctx.as_ref(), 3)?;
    let ok_a = stage_sample_clut16bit(
        &mut a_clut,
        &mut |inp, out| {
            let f_in = [
                inp[0] as f32 / 65535.0,
                inp[1] as f32 / 65535.0,
                inp[2] as f32 / 65535.0,
            ];
            let mut f_out = [0.0f32; 3];
            sdr_in_pipe.eval_float(&f_in, &mut f_out);
            out[0] = quick_saturate_word(f_out[0] as f64 * 65535.0);
            out[1] = quick_saturate_word(f_out[1] as f64 * 65535.0);
            out[2] = quick_saturate_word(f_out[2] as f64 * 65535.0);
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

    let mut b2a0 = pipeline_alloc(icc.ctx.as_ref(), 3, 3)?;
    let b_in = stage_alloc_identity_curves(icc.ctx.as_ref(), 3)?;
    let mut b_clut = stage_alloc_clut16bit(icc.ctx.as_ref(), 17, 3, 3, None)?;
    let b_out = stage_alloc_identity_curves(icc.ctx.as_ref(), 3)?;
    let ok_b = stage_sample_clut16bit(
        &mut b_clut,
        &mut |inp, out| {
            let f_in = [
                inp[0] as f32 / 65535.0,
                inp[1] as f32 / 65535.0,
                inp[2] as f32 / 65535.0,
            ];
            let mut f_out = [0.0f32; 3];
            sdr_out_pipe.eval_float(&f_in, &mut f_out);
            out[0] = quick_saturate_word(f_out[0] as f64 * 65535.0);
            out[1] = quick_saturate_word(f_out[1] as f64 * 65535.0);
            out[2] = quick_saturate_word(f_out[2] as f64 * 65535.0);
            1
        },
        0,
    );
    if !ok_b
        || !b2a0.insert_stage(StageLoc::AtEnd, b_in)
        || !b2a0.insert_stage(StageLoc::AtEnd, b_clut)
        || !b2a0.insert_stage(StageLoc::AtEnd, b_out)
    {
        return None;
    }

    if !profile::cms_write_tag(&mut icc, tags::SigAToB0Tag, Some(TagObject::LutA2B(a2b0)))
        || !profile::cms_write_tag(&mut icc, tags::SigBToA0Tag, Some(TagObject::LutB2A(b2a0)))
    {
        return None;
    }

    Some(icc)
}
