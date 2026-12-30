//! CICP profile inspection, Clause 8.7.1 checks, and `StageData::CicpEval` execution.

use crate::fixed::s15_fixed16_to_double;
use crate::hagc::{
    HagcTonemapper, MAX_HDR_HEADROOM_STOPS, Metadata, SIG_HAGC_TAG, sanitize_target_headroom,
};
use crate::lut::{MAX_ENCODEABLE_XYZ, Pipeline, Stage, StageData, StageLoc, pipeline_alloc};
use crate::math::log2;
use crate::profile::{self, IccProfile};
use crate::signatures::colorspace as cs;
use crate::signatures::profileclass as pc;
use crate::signatures::tag as tags;
use crate::tagtypes::{TagObject, VideoSignal};

use super::tables::{
    is_supported_transfer, mat3_inv, mat3_mul, mat3_vec, primaries_to_xyz_d50_matrix,
};
use super::transfer::{transfer_decode_rgb, transfer_encode_rgb};
use super::{CicpInfo, CicpPolicy, HdrImageMetadata, HdrToneMap};

const INP_ADJ: f64 = 1.0 / MAX_ENCODEABLE_XYZ;
const OUTP_ADJ: f64 = MAX_ENCODEABLE_XYZ;

fn raw_tag_slice(icc: &IccProfile, idx: usize) -> Option<&[u8]> {
    if let Some(ref b) = icc.tag_raw[idx] {
        return Some(b.as_slice());
    }
    if let Some(io) = icc.io.as_ref()
        && let crate::io::IoStream::Mem(mem) = &io.stream
    {
        let off = icc.tag_offsets[idx] as usize;
        let size = icc.tag_sizes[idx] as usize;
        return mem.block.get(off..off.checked_add(size)?);
    }
    None
}

/// Read `CicpInfo` from an `IccProfile`, preserving 44-byte custom chromaticities.
#[cfg_attr(has_optimize_attr, optimize(size))]
pub(crate) fn read_profile_cicp_info(icc: &IccProfile) -> Option<CicpInfo> {
    let idx = profile::search_tag(icc, tags::SigcicpTag, true);
    if idx < 0 {
        return None;
    }
    let i = idx as usize;
    if let Some(bytes) = raw_tag_slice(icc, i)
        && bytes.get(..8) == Some(b"cicp\0\0\0\0")
        && matches!(bytes.len(), 12 | 44)
    {
        let signal = VideoSignal {
            colour_primaries: bytes[8],
            transfer_characteristics: bytes[9],
            matrix_coefficients: bytes[10],
            video_full_range_flag: bytes[11],
        };
        if signal.video_full_range_flag > 1 {
            return None;
        }
        let chromaticities = if bytes.len() == 44 {
            if signal.colour_primaries != 2 {
                return None;
            }
            let mut coords = [0.0f64; 8];
            for k in 0..8 {
                let raw = i32::from_be_bytes([
                    bytes[12 + 4 * k],
                    bytes[13 + 4 * k],
                    bytes[14 + 4 * k],
                    bytes[15 + 4 * k],
                ]);
                coords[k] = s15_fixed16_to_double(raw);
            }
            Some(coords)
        } else {
            None
        };
        return Some(CicpInfo {
            signal,
            chromaticities,
        });
    }

    let TagObject::VideoSignal(signal) = profile::read_tag_frozen(icc, tags::SigcicpTag)? else {
        return None;
    };
    if signal.video_full_range_flag > 1 {
        return None;
    }
    let chromaticities = crate::spec::cicp_chromaticities(icc)
        .map(|arr| std::array::from_fn(|k| s15_fixed16_to_double(arr[k])));
    Some(CicpInfo {
        signal: *signal,
        chromaticities,
    })
}

/// Read `'HAGC'` (`headroomAdaptiveGainCurveTag`) from an `IccProfile`.
#[cfg_attr(has_optimize_attr, optimize(size))]
pub(crate) fn read_profile_hagc(icc: &IccProfile) -> Option<Metadata> {
    let idx = profile::search_tag(icc, SIG_HAGC_TAG, true);
    if idx < 0 {
        return None;
    }
    let bytes = raw_tag_slice(icc, idx as usize)?;
    Metadata::from_icc_tag_bytes(bytes).ok()
}

/// Check ICC.1 Clause 9.2.17 placement eligibility for a CICP-driven RGB transform:
/// Input (`'scnr'`), Display (`'mntr'`), or ColorSpace (`'spac'`) class, RGB data,
/// and ICC v4 (`>= 4.0`, or `>= 4.4` in `SpecExact`).
#[inline]
fn is_cicp_transform_eligible(icc: &IccProfile) -> bool {
    let class_ok = matches!(
        icc.device_class,
        pc::SigInputClass | pc::SigDisplayClass | pc::SigColorSpaceClass
    );
    let min_ver =
        if crate::api::BehaviorMode::of(icc.ctx.as_ref()) == crate::api::BehaviorMode::SpecExact {
            0x0440_0000
        } else {
            0x0400_0000
        };
    class_ok && icc.color_space == cs::SigRgbData && icc.version >= min_ver
}

/// Check ICC.1 Clause 8.7.1.2 encoding criteria for an HDR ColorSpace Profile.
#[cfg_attr(has_optimize_attr, optimize(size))]
pub(crate) fn is_hdr_colorspace_profile(icc: &IccProfile) -> bool {
    if icc.device_class != pc::SigColorSpaceClass
        || icc.color_space != cs::SigRgbData
        || icc.pcs != cs::SigXYZData
        || icc.version < 0x0440_0000
    {
        return false;
    }
    let Some(info) = read_profile_cicp_info(icc) else {
        return false;
    };
    if info.signal.matrix_coefficients != 0 {
        return false;
    }
    if info.to_xyz_d50_matrix().is_none()
        || !is_supported_transfer(info.signal.transfer_characteristics)
    {
        return false;
    }
    info.is_hdr_transfer() || read_profile_hagc(icc).is_some()
}

/// Check full ICC.1 Clause 8.7.1 required-tag conformance for an HDR ColorSpace Profile.
#[cfg_attr(has_optimize_attr, optimize(size))]
pub(crate) fn has_hdr_colorspace_required_tags(icc: &IccProfile) -> bool {
    if !is_hdr_colorspace_profile(icc) {
        return false;
    }
    if profile::search_tag(icc, tags::SigAToB0Tag, true) < 0
        || profile::search_tag(icc, tags::SigBToA0Tag, true) < 0
    {
        return false;
    }
    if let Some(info) = read_profile_cicp_info(icc) {
        let non_d50_white = if info.signal.colour_primaries == 10 {
            true
        } else if let Some(xy) = info.primaries_xy() {
            (xy[6] - 0.3457).abs() > 1e-3 || (xy[7] - 0.3585).abs() > 1e-3
        } else {
            false
        };
        if non_d50_white && profile::search_tag(icc, tags::SigChromaticAdaptationTag, true) < 0 {
            return false;
        }
    }
    true
}

#[derive(Clone, Debug)]
struct CompiledToneMap {
    to_gain_space: Option<[[f64; 3]; 3]>,
    mapper: HagcTonemapper,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CicpStageDir {
    Input,
    Output,
}

/// Pipeline stage executing an ICC.1 `'cicp'` (+ optional `'HAGC'` / RWTMO) transform.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct CicpStage {
    dir: CicpStageDir,
    transfer: u8,
    crwl_nits: f64,
    lw_nits: f64,
    luma: [f64; 3],
    narrow: Option<(f64, f64)>,
    tone_map: Option<CompiledToneMap>,
    matrix: [[f64; 3]; 3],
}

impl CicpStage {
    #[cfg_attr(has_optimize_attr, optimize(speed))]
    pub(crate) fn eval(&self, input: &[f32], output: &mut [f32]) {
        match self.dir {
            CicpStageDir::Input => {
                let mut rgb = [input[0] as f64, input[1] as f64, input[2] as f64];
                if let Some((black, inv_range)) = self.narrow {
                    rgb[0] = (rgb[0] - black) * inv_range;
                    rgb[1] = (rgb[1] - black) * inv_range;
                    rgb[2] = (rgb[2] - black) * inv_range;
                }
                let mut lin = transfer_decode_rgb(
                    self.transfer,
                    rgb,
                    self.crwl_nits,
                    self.lw_nits,
                    self.luma,
                );
                if let Some(tm) = &self.tone_map {
                    if let Some(m) = tm.to_gain_space {
                        lin = mat3_vec(m, lin);
                    }
                    let mapped = tm
                        .mapper
                        .map_rgb([lin[0] as f32, lin[1] as f32, lin[2] as f32]);
                    lin = [mapped[0] as f64, mapped[1] as f64, mapped[2] as f64];
                }
                let pcs = mat3_vec(self.matrix, lin);
                output[0] = pcs[0] as f32;
                output[1] = pcs[1] as f32;
                output[2] = pcs[2] as f32;
            }
            CicpStageDir::Output => {
                let pcs = [input[0] as f64, input[1] as f64, input[2] as f64];
                let lin = mat3_vec(self.matrix, pcs);
                let mut enc = transfer_encode_rgb(
                    self.transfer,
                    lin,
                    self.crwl_nits,
                    self.lw_nits,
                    self.luma,
                );
                if let Some((black, range)) = self.narrow {
                    enc[0] = enc[0] * range + black;
                    enc[1] = enc[1] * range + black;
                    enc[2] = enc[2] * range + black;
                }
                output[0] = enc[0] as f32;
                output[1] = enc[1] as f32;
                output[2] = enc[2] as f32;
            }
        }
    }
}

fn narrow_range_params(is_input: bool, is_16bit: bool) -> (f64, f64) {
    let (black, range) = if is_16bit {
        (4096.0 / 65535.0, 56064.0 / 65535.0)
    } else {
        (16.0 / 255.0, 219.0 / 255.0)
    };
    if is_input {
        (black, 1.0 / range)
    } else {
        (black, range)
    }
}

/// Try to build a CICP-driven **Input** pipeline (`Device RGB → PCS`).
#[cfg_attr(has_optimize_attr, optimize(size))]
pub(crate) fn try_build_cicp_input_pipeline(
    icc: &mut IccProfile,
    policy: CicpPolicy,
    tone_map: HdrToneMap,
    force_sdr_for_lab_dst: bool,
    is_16bit_input: bool,
) -> Option<Pipeline> {
    if policy == CicpPolicy::Ignore || tone_map == HdrToneMap::FallbackTags {
        return None;
    }
    if !is_cicp_transform_eligible(icc) {
        return None;
    }
    let is_hdr_cs = is_hdr_colorspace_profile(icc);
    if policy == CicpPolicy::HdrColorSpaceOnly && !is_hdr_cs {
        return None;
    }
    let info = read_profile_cicp_info(icc)?;
    if info.signal.matrix_coefficients != 0 {
        return None;
    }
    if !is_supported_transfer(info.signal.transfer_characteristics) {
        return None;
    }
    let m_d50 = info.to_xyz_d50_matrix()?;
    let luma = info.native_luma_weights()?;

    let meta = HdrImageMetadata::from_profile(icc);
    let hagc = read_profile_hagc(icc);

    let crwl_nits = (hagc
        .as_ref()
        .map(|h| h.hdr_reference_white())
        .unwrap_or_else(|| meta.effective_reference_white_nits()) as f64)
        .clamp(1.0, 10_000.0);
    let lw_nits = (meta.effective_mastering_max_nits() as f64).clamp(10.0, 100_000.0);

    let effective_target_stops: Option<f32> = match tone_map {
        HdrToneMap::FallbackTags => return None,
        HdrToneMap::None => {
            if force_sdr_for_lab_dst && (info.is_hdr_transfer() || hagc.is_some()) {
                Some(0.0)
            } else {
                None
            }
        }
        HdrToneMap::TargetHeadroom { stops } => {
            let s = if force_sdr_for_lab_dst {
                0.0
            } else {
                sanitize_target_headroom(stops)
            };
            Some(s)
        }
    };

    let (compiled_tm, final_m_d50) = if let Some(target_stops) = effective_target_stops {
        // When an HAGC tag carries only a reference white (tone_map_enabled == false),
        // fall back to RWTMO using its reference white rather than emitting unmapped HDR.
        let (active_hagc, from_icc_tag) = if let Some(h) = hagc
            && h.tone_map_enabled()
        {
            (Some(h), true)
        } else if info.is_hdr_transfer() {
            let ratio = (lw_nits / crwl_nits).max(1.0);
            let h_base = (log2(ratio) as f32).clamp(0.0, MAX_HDR_HEADROOM_STOPS);
            (Metadata::reference_white_tone_map(h_base).ok(), false)
        } else {
            (None, false)
        };

        if let Some(h) = active_hagc {
            let mapper = if from_icc_tag {
                h.compile_icc(target_stops)
            } else {
                h.compile(target_stops)
            };
            let gain_xy = h.chromaticities().xy_coords_f64();
            let same_primaries = info.primaries_xy().is_some_and(|src_xy| {
                src_xy
                    .iter()
                    .zip(gain_xy.iter())
                    .all(|(a, b)| (a - b).abs() < 1e-4)
            });
            if same_primaries {
                (
                    Some(CompiledToneMap {
                        to_gain_space: None,
                        mapper,
                    }),
                    m_d50,
                )
            } else if let Some(m_gain_d50) = primaries_to_xyz_d50_matrix(gain_xy)
                && let Some(m_gain_d50_inv) = mat3_inv(m_gain_d50)
            {
                let to_gain = mat3_mul(m_gain_d50_inv, m_d50);
                (
                    Some(CompiledToneMap {
                        to_gain_space: Some(to_gain),
                        mapper,
                    }),
                    m_gain_d50,
                )
            } else {
                (
                    Some(CompiledToneMap {
                        to_gain_space: None,
                        mapper,
                    }),
                    m_d50,
                )
            }
        } else {
            (None, m_d50)
        }
    } else {
        (None, m_d50)
    };

    let mut scaled = final_m_d50;
    for row in &mut scaled {
        for cell in row {
            *cell *= INP_ADJ;
        }
    }

    let narrow =
        (info.signal.video_full_range_flag == 0).then(|| narrow_range_params(true, is_16bit_input));

    let stage = CicpStage {
        dir: CicpStageDir::Input,
        transfer: info.signal.transfer_characteristics,
        crwl_nits,
        lw_nits,
        luma,
        narrow,
        tone_map: compiled_tm,
        matrix: scaled,
    };

    let ctx = icc.ctx.as_ref();
    let mut lut = pipeline_alloc(ctx, 3, 3)?;
    let st = crate::lut::stage_alloc_cicp(stage);
    if !lut.insert_stage(StageLoc::AtEnd, st) {
        return None;
    }
    if icc.pcs == cs::SigLabData {
        let lab = crate::lut::stage_alloc_xyz2lab(ctx);
        if !lut.insert_stage(StageLoc::AtEnd, lab) {
            return None;
        }
    }
    Some(lut)
}

/// Try to build a CICP-driven **Output** pipeline (`PCS → Device RGB`).
#[cfg_attr(has_optimize_attr, optimize(size))]
pub(crate) fn try_build_cicp_output_pipeline(
    icc: &mut IccProfile,
    policy: CicpPolicy,
    tone_map: HdrToneMap,
    is_16bit_output: bool,
) -> Option<Pipeline> {
    if policy == CicpPolicy::Ignore || tone_map == HdrToneMap::FallbackTags {
        return None;
    }
    if !is_cicp_transform_eligible(icc) {
        return None;
    }
    let is_hdr_cs = is_hdr_colorspace_profile(icc);
    if policy == CicpPolicy::HdrColorSpaceOnly && !is_hdr_cs {
        return None;
    }
    let info = read_profile_cicp_info(icc)?;
    if info.signal.matrix_coefficients != 0 {
        return None;
    }
    if !is_supported_transfer(info.signal.transfer_characteristics) {
        return None;
    }
    let m_d50 = info.to_xyz_d50_matrix()?;
    let m_inv = mat3_inv(m_d50)?;
    let luma = info.native_luma_weights()?;

    let meta = HdrImageMetadata::from_profile(icc);
    let hagc = read_profile_hagc(icc);
    let crwl_nits = (hagc
        .as_ref()
        .map(|h| h.hdr_reference_white())
        .unwrap_or_else(|| meta.effective_reference_white_nits()) as f64)
        .clamp(1.0, 10_000.0);
    let lw_nits = (meta.effective_mastering_max_nits() as f64).clamp(10.0, 100_000.0);

    let mut scaled = m_inv;
    for row in &mut scaled {
        for cell in row {
            *cell *= OUTP_ADJ;
        }
    }

    let narrow = (info.signal.video_full_range_flag == 0)
        .then(|| narrow_range_params(false, is_16bit_output));

    let stage = CicpStage {
        dir: CicpStageDir::Output,
        transfer: info.signal.transfer_characteristics,
        crwl_nits,
        lw_nits,
        luma,
        narrow,
        tone_map: None,
        matrix: scaled,
    };

    let ctx = icc.ctx.as_ref();
    let mut lut = pipeline_alloc(ctx, 3, 3)?;
    if icc.pcs == cs::SigLabData {
        let xyz = crate::lut::stage_alloc_lab2xyz(ctx);
        if !lut.insert_stage(StageLoc::AtEnd, xyz) {
            return None;
        }
    }
    let st = crate::lut::stage_alloc_cicp(stage);
    if !lut.insert_stage(StageLoc::AtEnd, st) {
        return None;
    }
    Some(lut)
}

/// Helper called by `lut.rs` when evaluating a `StageData::CicpEval` stage.
#[cfg_attr(has_optimize_attr, optimize(speed))]
pub(crate) fn evaluate_cicp_stage(input: &[f32], output: &mut [f32], stage: &Stage) {
    if let StageData::CicpEval(c) = &stage.data {
        c.eval(input, output);
    }
}
