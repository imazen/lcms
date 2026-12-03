//! Differential gates for u16/u8/f32 optimized-route parity against C 2.20.

use lcms::{profile, types::*, xform};
use lcms_cref as c;

const TYPE_RGB_8: u32 = (4 << 16) | (3 << 3) | 1;
const TYPE_RGB_16: u32 = (4 << 16) | (3 << 3) | 2;
const TYPE_RGB_FLT: u32 = (1 << 22) | (4 << 16) | (3 << 3) | 4;
const TYPE_CMYK_8: u32 = (6 << 16) | (4 << 3) | 1;
const TYPE_CMYK_16: u32 = (6 << 16) | (4 << 3) | 2;
const TYPE_CMYK_FLT: u32 = (1 << 22) | (6 << 16) | (4 << 3) | 4;

fn test_pixels_u16() -> Vec<u16> {
    let mut px = Vec::with_capacity(1024 * 3);
    // Endpoints, corners, gray ramp
    for i in 0..16u16 {
        let v = ((i as u32 * 65535) / 15) as u16;
        px.extend_from_slice(&[v, v, v]);
    }
    for r in [0u16, 65535] {
        for g in [0u16, 65535] {
            for b in [0u16, 65535] {
                px.extend_from_slice(&[r, g, b]);
            }
        }
    }
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    while px.len() < 1024 * 3 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        px.push((s >> 48) as u16);
    }
    px
}

fn test_pixels_u8() -> Vec<u8> {
    let mut px = Vec::with_capacity(1024 * 3);
    for i in 0..16u8 {
        let v = ((i as u16 * 255) / 15) as u8;
        px.extend_from_slice(&[v, v, v]);
    }
    let mut s = 0x1234_5678_9abc_def0u64;
    while px.len() < 1024 * 3 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        px.push((s >> 56) as u8);
    }
    px
}

fn test_pixels_f32() -> Vec<f32> {
    let mut px = Vec::with_capacity(1024 * 3);
    for i in 0..16 {
        let v = i as f32 / 15.0;
        px.extend_from_slice(&[v, v, v]);
    }
    let mut s = 0xfedc_ba98_7654_3210u64;
    while px.len() < 1024 * 3 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        let v = ((s >> 40) as f32) / ((1u32 << 24) as f32);
        px.push(v);
    }
    px
}

fn find_corpus_file(name: &str) -> std::path::PathBuf {
    let val = std::env::var("LCMS_ICC_CORPUS").unwrap_or_else(|_| {
        panic!(
            "LCMS_ICC_CORPUS must be set to a colon-separated list of directories containing {name}"
        )
    });
    let dirs: Vec<&str> = val.split(':').collect();
    for d in &dirs {
        let p = std::path::Path::new(d).join(name);
        if p.is_file() {
            return p;
        }
    }
    panic!("corpus file {name} not found in LCMS_ICC_CORPUS ({dirs:?})");
}

fn assert_c_parity_u16(
    label: &str,
    src_bytes: &[u8],
    dst_bytes: &[u8],
    in_fmt: u32,
    out_fmt: u32,
    out_ch: usize,
    intent: u32,
    flags: u32,
    inp: &[u16],
) {
    let n = inp.len() / 3;
    let mut c_out = vec![0u16; n * out_ch];
    unsafe {
        let h1 = c::cmsOpenProfileFromMem(src_bytes.as_ptr() as _, src_bytes.len() as u32);
        let h2 = c::cmsOpenProfileFromMem(dst_bytes.as_ptr() as _, dst_bytes.len() as u32);
        assert!(!h1.is_null() && !h2.is_null(), "{label}: C open failed");
        let t = c::cmsCreateTransform(h1, in_fmt, h2, out_fmt, intent, flags);
        c::cmsCloseProfile(h1);
        c::cmsCloseProfile(h2);
        assert!(!t.is_null(), "{label}: C transform failed");
        c::cmsDoTransform(t, inp.as_ptr() as _, c_out.as_mut_ptr() as _, n as u32);
        c::cmsDeleteTransform(t);
    }

    let rp1 = profile::open_profile_from_mem(None, src_bytes).unwrap();
    let rp2 = profile::open_profile_from_mem(None, dst_bytes).unwrap();
    let mut profs = vec![rp1, rp2];
    let bpc_flag = (flags & FLAGS_BLACKPOINTCOMPENSATION) != 0;
    let mut bpc = [bpc_flag; 2];
    let intents = [intent; 2];
    let adapt = [1.0f64; 2];
    let mut rt = xform::create_extended_transform(
        None, &mut profs, &mut bpc, &intents, &adapt, None, 0, in_fmt, out_fmt, flags,
    )
    .unwrap_or_else(|| panic!("{label}: Rust transform failed"));
    let mut r_out = vec![0u16; n * out_ch];
    let in_bytes: &[u8] = bytemuck::cast_slice(inp);
    let out_bytes: &mut [u8] = bytemuck::cast_slice_mut(&mut r_out);
    rt.do_transform(in_bytes, out_bytes, n as u32);

    if r_out != c_out {
        let mut max_diff = 0i32;
        let mut first = None;
        let mut bad_px = 0usize;
        for i in 0..n {
            let mut px_bad = false;
            for ch in 0..out_ch {
                let a = r_out[i * out_ch + ch] as i32;
                let b = c_out[i * out_ch + ch] as i32;
                let d = (a - b).abs();
                if d != 0 {
                    px_bad = true;
                    if d > max_diff {
                        max_diff = d;
                    }
                    if first.is_none() {
                        first = Some((i, ch, a, b));
                    }
                }
            }
            if px_bad {
                bad_px += 1;
            }
        }
        panic!(
            "{label} intent={intent} flags={flags:#x}: {bad_px}/{n} pixels differ, max_diff={max_diff}, first={first:?}"
        );
    }
}

#[test]
fn compact_srgb_v2_magic_and_micro_u16() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let srgb_v4 = std::fs::read(dir.join("sRGB-v4.icc")).unwrap();
    let inp = test_pixels_u16();
    for name in ["sRGB-v2-magic.icc", "sRGB-v2-micro.icc"] {
        let other = std::fs::read(dir.join(name)).unwrap();
        for (label, src, dst) in [
            (format!("sRGB-v4 -> {name}"), &srgb_v4, &other),
            (format!("{name} -> sRGB-v4"), &other, &srgb_v4),
        ] {
            for intent in 0..4 {
                for bpc in [false, true] {
                    let flags = if bpc { FLAGS_BLACKPOINTCOMPENSATION } else { 0 };
                    assert_c_parity_u16(
                        &label,
                        src,
                        dst,
                        TYPE_RGB_16,
                        TYPE_RGB_16,
                        3,
                        intent,
                        flags,
                        &inp,
                    );
                }
            }
        }
    }
}

#[test]
#[ignore = "requires local staged ICC corpus (run `just test-staged-corpus` with LCMS_ICC_CORPUS)"]
fn stage_camera_sd1_merrill_u16() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let srgb_v4 = std::fs::read(dir.join("sRGB-v4.icc")).unwrap();
    let cam = std::fs::read(find_corpus_file(
        "sd1_merrill_tungsten8130-CROP-WP10_201ff5c9.icc",
    ))
    .unwrap();
    let inp = test_pixels_u16();
    for (label, src, dst) in [
        ("sd1_merrill -> sRGB-v4", &cam, &srgb_v4),
        ("sRGB-v4 -> sd1_merrill", &srgb_v4, &cam),
    ] {
        for intent in 0..4 {
            for bpc in [false, true] {
                let flags = if bpc { FLAGS_BLACKPOINTCOMPENSATION } else { 0 };
                assert_c_parity_u16(
                    label,
                    src,
                    dst,
                    TYPE_RGB_16,
                    TYPE_RGB_16,
                    3,
                    intent,
                    flags,
                    &inp,
                );
            }
        }
    }
}

#[test]
#[ignore = "requires local staged ICC corpus (run `just test-staged-corpus` with LCMS_ICC_CORPUS)"]
fn stage_xrite_gracol7_saturation_bpc() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let srgb_v4 = std::fs::read(dir.join("sRGB-v4.icc")).unwrap();
    let cmyk = std::fs::read(find_corpus_file("XRite_GRACol7_340_CMYK_2a058bd8.icc")).unwrap();
    let flags = FLAGS_BLACKPOINTCOMPENSATION;
    let intent = 2; // Saturation

    // u16
    let inp16 = test_pixels_u16();
    assert_c_parity_u16(
        "sRGB-v4 -> XRite_GRACol7 u16",
        &srgb_v4,
        &cmyk,
        TYPE_RGB_16,
        TYPE_CMYK_16,
        4,
        intent,
        flags,
        &inp16,
    );

    // u8
    let inp8 = test_pixels_u8();
    let n = inp8.len() / 3;
    let mut c_out8 = vec![0u8; n * 4];
    unsafe {
        let h1 = c::cmsOpenProfileFromMem(srgb_v4.as_ptr() as _, srgb_v4.len() as u32);
        let h2 = c::cmsOpenProfileFromMem(cmyk.as_ptr() as _, cmyk.len() as u32);
        let t = c::cmsCreateTransform(h1, TYPE_RGB_8, h2, TYPE_CMYK_8, intent, flags);
        c::cmsCloseProfile(h1);
        c::cmsCloseProfile(h2);
        c::cmsDoTransform(t, inp8.as_ptr() as _, c_out8.as_mut_ptr() as _, n as u32);
        c::cmsDeleteTransform(t);
    }
    let rp1 = profile::open_profile_from_mem(None, &srgb_v4).unwrap();
    let rp2 = profile::open_profile_from_mem(None, &cmyk).unwrap();
    let mut profs = vec![rp1, rp2];
    let mut bpc = [true; 2];
    let mut rt = xform::create_extended_transform(
        None,
        &mut profs,
        &mut bpc,
        &[intent; 2],
        &[1.0; 2],
        None,
        0,
        TYPE_RGB_8,
        TYPE_CMYK_8,
        flags,
    )
    .unwrap();
    let mut r_out8 = vec![0u8; n * 4];
    rt.do_transform(&inp8, &mut r_out8, n as u32);
    assert_eq!(r_out8, c_out8, "sRGB-v4 -> XRite_GRACol7 u8");

    // f32
    let inpf = test_pixels_f32();
    let mut c_outf = vec![0f32; n * 4];
    unsafe {
        let h1 = c::cmsOpenProfileFromMem(srgb_v4.as_ptr() as _, srgb_v4.len() as u32);
        let h2 = c::cmsOpenProfileFromMem(cmyk.as_ptr() as _, cmyk.len() as u32);
        let t = c::cmsCreateTransform(h1, TYPE_RGB_FLT, h2, TYPE_CMYK_FLT, intent, flags);
        c::cmsCloseProfile(h1);
        c::cmsCloseProfile(h2);
        c::cmsDoTransform(t, inpf.as_ptr() as _, c_outf.as_mut_ptr() as _, n as u32);
        c::cmsDeleteTransform(t);
    }
    let rp1 = profile::open_profile_from_mem(None, &srgb_v4).unwrap();
    let rp2 = profile::open_profile_from_mem(None, &cmyk).unwrap();
    let mut profs = vec![rp1, rp2];
    let mut bpc = [true; 2];
    let mut rt = xform::create_extended_transform(
        None,
        &mut profs,
        &mut bpc,
        &[intent; 2],
        &[1.0; 2],
        None,
        0,
        TYPE_RGB_FLT,
        TYPE_CMYK_FLT,
        flags,
    )
    .unwrap();
    let mut r_outf = vec![0f32; n * 4];
    rt.do_transform(
        bytemuck::cast_slice(&inpf),
        bytemuck::cast_slice_mut(&mut r_outf),
        n as u32,
    );
    let c_bits: Vec<u32> = c_outf.iter().map(|f| f.to_bits()).collect();
    let r_bits: Vec<u32> = r_outf.iter().map(|f| f.to_bits()).collect();
    assert_eq!(r_bits, c_bits, "sRGB-v4 -> XRite_GRACol7 f32");
}

#[test]
fn synthetic_linear_trc_nonlinear_a2b0_u16() {
    use lcms::gamma::build_gamma;
    use lcms::lut::{
        StageLoc, pipeline_alloc, stage_alloc_clut16bit, stage_alloc_tone_curves,
        stage_sample_clut16bit,
    };
    use lcms::signatures::profileclass::SigInputClass;
    use lcms::signatures::tag as tg;
    use lcms::tagtypes::TagObject;

    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let srgb_v4 = std::fs::read(dir.join("sRGB-v4.icc")).unwrap();

    // Build a synthetic scnr RGB->XYZ profile with linear TRC tags (gamma 1.0)
    // and a non-linear A2B0 CLUT (gamma 2.2).
    let mut prof = lcms::virt::create_srgb_profile(None).unwrap();
    prof.device_class = SigInputClass;
    let lin = build_gamma(None, 1.0).unwrap();
    for sig in [tg::SigRedTRCTag, tg::SigGreenTRCTag, tg::SigBlueTRCTag] {
        profile::cms_write_tag(&mut prof, sig, Some(TagObject::Curve(lin.clone())));
    }
    let g22 = build_gamma(None, 2.2).unwrap();
    let mut lut = pipeline_alloc(None, 3, 3).unwrap();
    let curves = stage_alloc_tone_curves(None, 3, Some(&[&g22, &g22, &g22])).unwrap();
    lut.insert_stage(StageLoc::AtBegin, curves);
    let mut clut = stage_alloc_clut16bit(None, 17, 3, 3, None).unwrap();
    let mut sampler = |inp: &[u16], out: &mut [u16]| -> i32 {
        // Scale RGB->XYZ-ish into PCS XYZ range
        for i in 0..3 {
            out[i] = (inp[i] as u32 / 2) as u16;
        }
        1
    };
    assert!(stage_sample_clut16bit(&mut clut, &mut sampler, 0));
    lut.insert_stage(StageLoc::AtEnd, clut);
    let curves_b = stage_alloc_tone_curves(None, 3, Some(&[&lin, &lin, &lin])).unwrap();
    lut.insert_stage(StageLoc::AtEnd, curves_b);
    profile::cms_write_tag(&mut prof, tg::SigAToB0Tag, Some(TagObject::LutA2B(lut)));
    let bytes = profile::save_profile_to_mem(&mut prof).unwrap();

    let inp = test_pixels_u16();
    assert_c_parity_u16(
        "synthetic scnr linear-TRC + gamma2.2-A2B0 -> sRGB-v4",
        &bytes,
        &srgb_v4,
        TYPE_RGB_16,
        TYPE_RGB_16,
        3,
        0,
        0,
        &inp,
    );
}

#[test]
fn synthetic_cmyk_v2_saturation_bpc_nonmonotonic_black() {
    use lcms::lut::{StageLoc, pipeline_alloc, stage_alloc_clut16bit, stage_sample_clut16bit};
    use lcms::signatures::{colorspace as cs, profileclass as pc, tag as tg};
    use lcms::tagtypes::TagObject;

    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let srgb_v4 = std::fs::read(dir.join("sRGB-v4.icc")).unwrap();

    // Build a synthetic v2 CMYK output profile whose Saturation round-trip
    // (Lab -> B2A2 -> CMYK -> A2B2 -> Lab) dips below out_ramp[0] near black
    // (out_ramp[1] < out_ramp[0]). This guards detect_destination_black_point's
    // `(1..255).rev()` loop bound so out_ramp[0] is not overwritten.
    let mut prof = profile::create_profile_placeholder(None);
    profile::set_profile_version(&mut prof, 2.4);
    prof.device_class = pc::SigOutputClass;
    prof.color_space = cs::SigCmykData;
    prof.pcs = cs::SigLabData;
    profile::cms_write_tag(
        &mut prof,
        tg::SigMediaWhitePointTag,
        Some(TagObject::Xyz(lcms::api::D50_XYZ)),
    );

    // B2A2: Lab (3ch, v2 encoding: L* 0..100 -> 0..0xFF00) -> CMYK (4ch)
    let mut b2a2 = pipeline_alloc(None, 3, 4).unwrap();
    let mut b2a2_clut = stage_alloc_clut16bit(None, 5, 3, 4, None).unwrap();
    let mut b2a2_sampler = |inp: &[u16], out: &mut [u16]| -> i32 {
        let l = (inp[0] as f64 / 65280.0).clamp(0.0, 1.0);
        let a = (inp[1] as f64 - 32768.0) / 32768.0;
        let b = (inp[2] as f64 - 32768.0) / 32768.0;
        let dark = 1.0 - l;
        out[0] = ((dark * 0.8 - a * 0.2).clamp(0.0, 1.0) * 65535.0).round() as u16;
        out[1] = ((dark * 0.7 + a * 0.2).clamp(0.0, 1.0) * 65535.0).round() as u16;
        out[2] = ((dark * 0.6 + b * 0.2).clamp(0.0, 1.0) * 65535.0).round() as u16;
        out[3] = (dark.clamp(0.0, 1.0) * 65535.0).round() as u16;
        1
    };
    assert!(stage_sample_clut16bit(&mut b2a2_clut, &mut b2a2_sampler, 0));
    b2a2.insert_stage(StageLoc::AtEnd, b2a2_clut);
    profile::cms_write_tag(&mut prof, tg::SigBToA2Tag, Some(TagObject::Lut16(b2a2)));

    // A2B2: CMYK (4ch) -> Lab (3ch) with a deliberate dip at K=0.75 (L*=10)
    // below K=1.0 (L*=18), then monotonic rise to K=0.0 (L*=98).
    let mut a2b2 = pipeline_alloc(None, 4, 3).unwrap();
    let mut a2b2_clut = stage_alloc_clut16bit(None, 5, 4, 3, None).unwrap();
    let mut a2b2_sampler = |inp: &[u16], out: &mut [u16]| -> i32 {
        let c_ink = inp[0] as f64 / 65535.0;
        let m_ink = inp[1] as f64 / 65535.0;
        let y_ink = inp[2] as f64 / 65535.0;
        let k_ink = inp[3] as f64 / 65535.0;
        let l_star: f64 = if k_ink >= 0.99 {
            18.0
        } else if k_ink >= 0.74 {
            10.0
        } else if k_ink >= 0.49 {
            35.0
        } else if k_ink >= 0.24 {
            65.0
        } else {
            98.0
        };
        let a_off = ((m_ink - c_ink) * 4000.0).round() as i32;
        let b_off = ((y_ink - c_ink) * 4000.0).round() as i32;
        out[0] = ((l_star / 100.0) * 65280.0).round() as u16;
        out[1] = (32768 + a_off).clamp(0, 65535) as u16;
        out[2] = (32768 + b_off).clamp(0, 65535) as u16;
        1
    };
    assert!(stage_sample_clut16bit(&mut a2b2_clut, &mut a2b2_sampler, 0));
    a2b2.insert_stage(StageLoc::AtEnd, a2b2_clut);
    // create_roundtrip_xform uses `intent` (B2A2) for Lab->CMYK and
    // RelativeColorimetric (A2B1/A2B0) for the CMYK->Lab return leg.
    profile::cms_write_tag(&mut prof, tg::SigAToB0Tag, Some(TagObject::Lut16(a2b2)));

    let cmyk = profile::save_profile_to_mem(&mut prof).unwrap();
    let flags = FLAGS_BLACKPOINTCOMPENSATION;
    let intent = 2; // Saturation

    // Verify destination black point itself matches C bit-for-bit.
    let mut rp_bp = profile::open_profile_from_mem(None, &cmyk).unwrap();
    let r_bp = lcms::sm::detect_destination_black_point(&mut rp_bp, intent, flags)
        .expect("Rust destination BP should succeed");
    let mut c_bp = c::CieXyz {
        X: 0.0,
        Y: 0.0,
        Z: 0.0,
    };
    unsafe {
        let h = c::cmsOpenProfileFromMem(cmyk.as_ptr() as _, cmyk.len() as u32);
        assert!(!h.is_null());
        assert_ne!(
            c::cmsDetectDestinationBlackPoint(&mut c_bp as *mut _ as _, h, intent, flags),
            0
        );
        c::cmsCloseProfile(h);
    }
    assert_eq!(r_bp.X.to_bits(), c_bp.X.to_bits(), "destination BP X");
    assert_eq!(r_bp.Y.to_bits(), c_bp.Y.to_bits(), "destination BP Y");
    assert_eq!(r_bp.Z.to_bits(), c_bp.Z.to_bits(), "destination BP Z");

    // u16
    let inp16 = test_pixels_u16();
    assert_c_parity_u16(
        "sRGB-v4 -> synthetic CMYK v2 saturation+BPC u16",
        &srgb_v4,
        &cmyk,
        TYPE_RGB_16,
        TYPE_CMYK_16,
        4,
        intent,
        flags,
        &inp16,
    );

    // u8
    let inp8 = test_pixels_u8();
    let n = inp8.len() / 3;
    let mut c_out8 = vec![0u8; n * 4];
    unsafe {
        let h1 = c::cmsOpenProfileFromMem(srgb_v4.as_ptr() as _, srgb_v4.len() as u32);
        let h2 = c::cmsOpenProfileFromMem(cmyk.as_ptr() as _, cmyk.len() as u32);
        let t = c::cmsCreateTransform(h1, TYPE_RGB_8, h2, TYPE_CMYK_8, intent, flags);
        c::cmsCloseProfile(h1);
        c::cmsCloseProfile(h2);
        c::cmsDoTransform(t, inp8.as_ptr() as _, c_out8.as_mut_ptr() as _, n as u32);
        c::cmsDeleteTransform(t);
    }
    let rp1 = profile::open_profile_from_mem(None, &srgb_v4).unwrap();
    let rp2 = profile::open_profile_from_mem(None, &cmyk).unwrap();
    let mut profs = vec![rp1, rp2];
    let mut bpc = [true; 2];
    let mut rt = xform::create_extended_transform(
        None,
        &mut profs,
        &mut bpc,
        &[intent; 2],
        &[1.0; 2],
        None,
        0,
        TYPE_RGB_8,
        TYPE_CMYK_8,
        flags,
    )
    .unwrap();
    let mut r_out8 = vec![0u8; n * 4];
    rt.do_transform(&inp8, &mut r_out8, n as u32);
    assert_eq!(
        r_out8, c_out8,
        "sRGB-v4 -> synthetic CMYK v2 saturation+BPC u8"
    );

    // f32
    let inpf = test_pixels_f32();
    let mut c_outf = vec![0f32; n * 4];
    unsafe {
        let h1 = c::cmsOpenProfileFromMem(srgb_v4.as_ptr() as _, srgb_v4.len() as u32);
        let h2 = c::cmsOpenProfileFromMem(cmyk.as_ptr() as _, cmyk.len() as u32);
        let t = c::cmsCreateTransform(h1, TYPE_RGB_FLT, h2, TYPE_CMYK_FLT, intent, flags);
        c::cmsCloseProfile(h1);
        c::cmsCloseProfile(h2);
        c::cmsDoTransform(t, inpf.as_ptr() as _, c_outf.as_mut_ptr() as _, n as u32);
        c::cmsDeleteTransform(t);
    }
    let rp1 = profile::open_profile_from_mem(None, &srgb_v4).unwrap();
    let rp2 = profile::open_profile_from_mem(None, &cmyk).unwrap();
    let mut profs = vec![rp1, rp2];
    let mut bpc = [true; 2];
    let mut rt = xform::create_extended_transform(
        None,
        &mut profs,
        &mut bpc,
        &[intent; 2],
        &[1.0; 2],
        None,
        0,
        TYPE_RGB_FLT,
        TYPE_CMYK_FLT,
        flags,
    )
    .unwrap();
    let mut r_outf = vec![0f32; n * 4];
    rt.do_transform(
        bytemuck::cast_slice(&inpf),
        bytemuck::cast_slice_mut(&mut r_outf),
        n as u32,
    );
    let c_bits: Vec<u32> = c_outf.iter().map(|f| f.to_bits()).collect();
    let r_bits: Vec<u32> = r_outf.iter().map(|f| f.to_bits()).collect();
    assert_eq!(
        r_bits, c_bits,
        "sRGB-v4 -> synthetic CMYK v2 saturation+BPC f32"
    );
}
