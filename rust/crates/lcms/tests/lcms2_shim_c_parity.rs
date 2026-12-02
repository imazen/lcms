//! `lcms::lcms2` (the lcms2-crate shim) vs the C oracle: the shim's own
//! linking choices and profile queries, which neither the extracted lcms2
//! test suite nor the `c_parity_*` gates check.
//!
//! - Transforms: black-point compensation from the flags, the global
//!   adaptation state (absolute colorimetric), multiprofile chains and the
//!   proofing layout, byte-identical with `cmsCreate*Transform`.
//! - Profile queries and built-in constructors added for lcms2 6.3.0.
#![cfg(feature = "lcms2-api")]

use lcms::lcms2::*;
use lcms_cref as c;
use std::ffi::c_void;

fn testbed(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/../../../reference/lcms2/testbed/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("testbed profile {p}: {e}"))
}

/// One profile opened on both sides.
struct Both {
    name: &'static str,
    rust: Profile,
    c: *mut c_void,
}
impl Both {
    fn file(name: &'static str) -> Self {
        let d = testbed(name);
        let c = unsafe { c::cmsOpenProfileFromMem(d.as_ptr() as *const c_void, d.len() as u32) };
        assert!(!c.is_null(), "C failed to open {name}");
        Both {
            name,
            rust: Profile::new_icc(&d).unwrap(),
            c,
        }
    }
    fn srgb() -> Self {
        Both {
            name: "sRGB",
            rust: Profile::new_srgb(),
            c: unsafe { c::cmsCreate_sRGBProfile() },
        }
    }
}
impl Drop for Both {
    fn drop(&mut self) {
        unsafe { c::cmsCloseProfile(self.c) };
    }
}

/// Deterministic 8-bit pixels, black and white first.
fn pixels<const CH: usize>(n: usize) -> Vec<[u8; CH]> {
    let mut s = 0x2468_ace1u32;
    let mut v: Vec<[u8; CH]> = (0..n)
        .map(|_| {
            core::array::from_fn(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (s >> 24) as u8
            })
        })
        .collect();
    v[0] = [0; CH];
    v[1] = [255; CH];
    v
}

fn c_run<const IN: usize>(t: *mut c_void, input: &[[u8; IN]]) -> Vec<[u8; 3]> {
    assert!(!t.is_null(), "C transform failed");
    let mut out = vec![[0u8; 3]; input.len()];
    unsafe {
        c::cmsDoTransform(
            t,
            input.as_ptr() as *const c_void,
            out.as_mut_ptr() as *mut c_void,
            input.len() as u32,
        );
        c::cmsDeleteTransform(t);
    }
    out
}

fn assert_same(what: &str, rust: &[[u8; 3]], c: &[[u8; 3]]) {
    assert_eq!(rust.len(), c.len(), "{what}: lengths");
    if let Some(i) = rust.iter().zip(c).position(|(a, b)| a != b) {
        panic!(
            "{what}: first difference at pixel {i}: rust {:?} vs C {:?}",
            rust[i], c[i]
        );
    }
}

const N: usize = 1000;
const INTENTS: [Intent; 4] = [
    Intent::Perceptual,
    Intent::RelativeColorimetric,
    Intent::Saturation,
    Intent::AbsoluteColorimetric,
];

fn check_pair<const IN: usize>(src: &Both, in_fmt: PixelFormat, dst: &Both)
where
    [u8; IN]: Pod,
{
    let input = pixels::<IN>(N);
    for intent in INTENTS {
        for flags in [Flags::NONE, Flags::BLACKPOINT_COMPENSATION] {
            let t: Transform<[u8; IN], [u8; 3]> = Transform::with_flags(
                &src.rust,
                in_fmt,
                &dst.rust,
                PixelFormat::RGB_8,
                intent,
                flags,
            )
            .unwrap();
            let mut got = vec![[0u8; 3]; N];
            t.transform_pixels(&input, &mut got);
            let want = c_run(
                unsafe {
                    c::cmsCreateTransform(
                        src.c,
                        in_fmt.0,
                        dst.c,
                        PixelFormat::RGB_8.0,
                        intent as u32,
                        flags.0,
                    )
                },
                &input,
            );
            let what = format!(
                "{} -> {} {intent:?} flags {:#x}",
                src.name, dst.name, flags.0
            );
            assert_same(&what, &got, &want);
            assert_eq!(t.input_format(), in_fmt, "{what}: input_format");
            assert_eq!(
                t.output_pixel_format(),
                PixelFormat::RGB_8,
                "{what}: output format"
            );
        }
    }
}

/// Every intent with and without BPC; absolute colorimetric depends on the
/// global adaptation state (1.0 unless a caller changes it; no test here does).
#[test]
fn transforms_match_c_for_every_intent_and_bpc() {
    let srgb = Both::srgb();
    check_pair::<3>(&Both::file("test5.icc"), PixelFormat::RGB_8, &srgb);
    check_pair::<4>(&Both::file("test1.icc"), PixelFormat::CMYK_8, &srgb);
}

/// RGB -> abstract Lab identity -> RGB, and a chain both sides refuse
/// (test3.icc has no output direction, so it can't sit mid-chain).
#[test]
fn multiprofile_matches_c() {
    let (a, d) = (Both::file("test5.icc"), Both::srgb());
    let lab = Both {
        name: "Lab4",
        rust: Profile::new_lab4(),
        c: unsafe { c::cmsCreateLab4Profile(std::ptr::null()) },
    };
    let input = pixels::<3>(N);
    for flags in [Flags::NONE, Flags::BLACKPOINT_COMPENSATION] {
        let t: Transform<[u8; 3], [u8; 3]> = Transform::new_multiprofile(
            &[&a.rust, &lab.rust, &d.rust],
            PixelFormat::RGB_8,
            PixelFormat::RGB_8,
            Intent::Perceptual,
            flags,
        )
        .unwrap();
        let mut got = vec![[0u8; 3]; N];
        t.transform_pixels(&input, &mut got);
        let mut hs = [a.c, lab.c, d.c];
        let want = c_run(
            unsafe {
                c::cmsCreateMultiprofileTransform(
                    hs.as_mut_ptr(),
                    3,
                    PixelFormat::RGB_8.0,
                    PixelFormat::RGB_8.0,
                    0,
                    flags.0,
                )
            },
            &input,
        );
        assert_same(&format!("multiprofile flags {:#x}", flags.0), &got, &want);
    }

    let b = Both::file("test3.icc");
    let r: LCMSResult<Transform<[u8; 3], [u8; 3]>> = Transform::new_multiprofile(
        &[&a.rust, &b.rust, &d.rust],
        PixelFormat::RGB_8,
        PixelFormat::RGB_8,
        Intent::Perceptual,
        Flags::NONE,
    );
    let mut hs = [a.c, b.c, d.c];
    let ct = unsafe {
        c::cmsCreateMultiprofileTransform(
            hs.as_mut_ptr(),
            3,
            PixelFormat::RGB_8.0,
            PixelFormat::RGB_8.0,
            0,
            0,
        )
    };
    assert!(r.is_err(), "Rust built test5 -> test3 -> sRGB");
    assert!(ct.is_null(), "C built test5 -> test3 -> sRGB");
}

/// C's proofing layout ({input, proof, proof, output}, the proof as the
/// gamut-check profile) with soft proofing, gamut check, both and neither.
#[test]
fn proofing_matches_c() {
    let (input, output, proof) = (
        Both::file("test5.icc"),
        Both::srgb(),
        Both::file("test1.icc"),
    );
    let px = pixels::<3>(N);
    for flags in [
        Flags::NONE,
        Flags::SOFT_PROOFING,
        Flags::GAMUT_CHECK,
        Flags::SOFT_PROOFING | Flags::GAMUT_CHECK,
        Flags::SOFT_PROOFING | Flags::BLACKPOINT_COMPENSATION,
    ] {
        for (intent, proof_intent) in [
            (Intent::Perceptual, Intent::RelativeColorimetric),
            (Intent::RelativeColorimetric, Intent::AbsoluteColorimetric),
        ] {
            let t: Transform<[u8; 3], [u8; 3]> = Transform::new_proofing(
                &input.rust,
                PixelFormat::RGB_8,
                &output.rust,
                PixelFormat::RGB_8,
                &proof.rust,
                intent,
                proof_intent,
                flags,
            )
            .unwrap();
            let mut got = vec![[0u8; 3]; N];
            t.transform_pixels(&px, &mut got);
            let want = c_run(
                unsafe {
                    c::cmsCreateProofingTransform(
                        input.c,
                        PixelFormat::RGB_8.0,
                        output.c,
                        PixelFormat::RGB_8.0,
                        proof.c,
                        intent as u32,
                        proof_intent as u32,
                        flags.0,
                    )
                },
                &px,
            );
            assert_same(
                &format!("proofing {intent:?}/{proof_intent:?} flags {:#x}", flags.0),
                &got,
                &want,
            );
        }
    }
}

/// The header and capability queries added for lcms2 6.3.0.
#[test]
fn profile_queries_match_c() {
    for name in ["test1.icc", "test2.icc", "test3.icc", "test5.icc"] {
        let p = Both::file(name);
        let r = &p.rust;
        assert_eq!(
            r.version(),
            unsafe { c::cmsGetProfileVersion(p.c) },
            "{name}: version"
        );
        assert_eq!(
            r.is_matrix_shaper(),
            unsafe { c::cmsIsMatrixShaper(p.c) } != 0,
            "{name}: is_matrix_shaper"
        );
        let n = unsafe { c::cmsGetTagCount(p.c) } as u32;
        let c_tags: Vec<u32> = (0..n)
            .map(|i| unsafe { c::cmsGetTagSignature(p.c, i) })
            .collect();
        let r_tags: Vec<u32> = r.tag_signatures().iter().map(|t| t.to_u32()).collect();
        assert_eq!(r_tags, c_tags, "{name}: tag_signatures");
        for intent in INTENTS {
            for dir in 0..3u32 {
                assert_eq!(
                    r.is_clut(intent, dir),
                    unsafe { c::cmsIsCLUT(p.c, intent as u32, dir) } != 0,
                    "{name}: is_clut({intent:?}, {dir})"
                );
                assert_eq!(
                    r.is_intent_supported(intent, dir),
                    unsafe { c::cmsIsIntentSupported(p.c, intent as u32, dir) } != 0,
                    "{name}: is_intent_supported({intent:?}, {dir})"
                );
            }
            let mut bp = CIEXYZ::default();
            let ok = unsafe {
                c::cmsDetectBlackPoint(&mut bp as *mut CIEXYZ as *mut c_void, p.c, intent as u32, 0)
            } != 0;
            assert_eq!(
                r.detect_black_point(intent),
                ok.then_some(bp),
                "{name}: black point {intent:?}"
            );
            let mut dbp = CIEXYZ::default();
            let ok = unsafe {
                c::cmsDetectDestinationBlackPoint(
                    &mut dbp as *mut CIEXYZ as *mut c_void,
                    p.c,
                    intent as u32,
                    0,
                )
            } != 0;
            assert_eq!(
                r.detect_destination_black_point(intent),
                ok.then_some(dbp),
                "{name}: destination black point {intent:?}"
            );
        }
        assert_eq!(
            r.detect_tac(),
            unsafe { c::cmsDetectTAC(p.c) },
            "{name}: TAC"
        );

        let mut rp = Profile::new_icc(&testbed(name)).unwrap();
        rp.set_default_profile_id();
        // A fresh C handle: the queries above read tags, and C re-encodes
        // read tags when it saves for the hash.
        let fresh = Both::file(name);
        let mut id = [0u8; 16];
        unsafe {
            c::cmsMD5computeID(fresh.c);
            c::cmsGetHeaderProfileID(fresh.c, id.as_mut_ptr());
        }
        assert_eq!(rp.profile_id().id8, id, "{name}: MD5 profile ID");
    }
}

/// Saved bytes of the built-in constructors, with the creation date masked.
fn c_bytes(h: *mut c_void) -> Vec<u8> {
    assert!(!h.is_null(), "C constructor failed");
    let mut len = 0u32;
    unsafe { c::cmsSaveProfileToMem(h, std::ptr::null_mut(), &mut len) };
    let mut v = vec![0u8; len as usize];
    unsafe {
        c::cmsSaveProfileToMem(h, v.as_mut_ptr() as *mut c_void, &mut len);
        c::cmsCloseProfile(h);
    }
    v
}
fn masked(mut v: Vec<u8>) -> Vec<u8> {
    v[24..36].fill(0); // creation date
    v
}

#[test]
fn builtin_constructors_match_c() {
    let ctx = GlobalContext;
    let cases: Vec<(&str, Profile, *mut c_void)> = vec![
        (
            "BCHSW",
            Profile::new_bchsw_abstract_context(ctx, 17, 10.0, 1.2, 15.0, 5.0, Some((5000, 6500)))
                .unwrap(),
            unsafe { c::cmsCreateBCHSWabstractProfile(17, 10.0, 1.2, 15.0, 5.0, 5000, 6500) },
        ),
        (
            "ink limiting",
            Profile::ink_limiting_context(ctx, ColorSpaceSignature::CmykData, 250.0).unwrap(),
            unsafe {
                c::cmsCreateInkLimitingDeviceLink(ColorSpaceSignature::CmykData.to_u32(), 250.0)
            },
        ),
        (
            "linearization",
            {
                let g = ToneCurve::new(1.8);
                let curves = [(*g).clone(), (*g).clone(), (*g).clone()];
                Profile::new_linearization_device_link_context(
                    ctx,
                    ColorSpaceSignature::RgbData,
                    &curves,
                )
                .unwrap()
            },
            unsafe {
                let g = c::cmsBuildGamma(std::ptr::null_mut(), 1.8);
                let curves = [g as *mut c_void; 3];
                let h = c::cmsCreateLinearizationDeviceLink(
                    ColorSpaceSignature::RgbData.to_u32(),
                    curves.as_ptr(),
                );
                c::cmsFreeToneCurve(g);
                h
            },
        ),
    ];
    for (name, r, ch) in cases {
        let want = masked(c_bytes(ch));
        let got = masked(r.icc().unwrap());
        assert_eq!(got.len(), want.len(), "{name}: saved size");
        if let Some(i) = got.iter().zip(&want).position(|(a, b)| a != b) {
            panic!(
                "{name}: first difference at byte {i}: rust {} vs C {}",
                got[i], want[i]
            );
        }
    }
}

/// Neither side can save the OkLab profile (its float stages have no ICC
/// encoding), so its transforms are compared instead: XYZ -> OkLab -> XYZ.
#[test]
fn oklab_matches_c() {
    // TYPE_OKLAB_DBL: FLOAT_SH(1) | COLORSPACE_SH(PT_MCH3) | CHANNELS_SH(3)
    let oklab_dbl = PixelFormat(1 << 22 | 17 << 16 | 3 << 3);
    let ok = Profile::new_oklab_context(GlobalContext).unwrap();
    let xyz = Profile::new_xyz();
    assert!(ok.icc().is_err(), "Rust saved the OkLab profile");
    let (c_ok, c_xyz) = unsafe {
        (
            c::cmsCreate_OkLabProfile(std::ptr::null_mut()),
            c::cmsCreateXYZProfile(),
        )
    };
    let mut len = 0u32;
    assert_eq!(
        unsafe { c::cmsSaveProfileToMem(c_ok, std::ptr::null_mut(), &mut len) },
        0,
        "C saved the OkLab profile"
    );
    let input: Vec<[f64; 3]> = (0..64)
        .map(|i| {
            let t = i as f64 / 63.0;
            [0.9642 * t, t, 0.8249 * (1.0 - t / 2.0)]
        })
        .collect();
    for (src, sf, dst, df, csrc, cdst) in [
        (&xyz, PixelFormat::XYZ_DBL, &ok, oklab_dbl, c_xyz, c_ok),
        (&ok, oklab_dbl, &xyz, PixelFormat::XYZ_DBL, c_ok, c_xyz),
    ] {
        let t: Transform<[f64; 3], [f64; 3]> =
            Transform::new(src, sf, dst, df, Intent::RelativeColorimetric).unwrap();
        let mut got = vec![[0f64; 3]; input.len()];
        t.transform_pixels(&input, &mut got);
        let mut want = vec![[0f64; 3]; input.len()];
        unsafe {
            let h = c::cmsCreateTransform(csrc, sf.0, cdst, df.0, 1, 0);
            assert!(!h.is_null());
            c::cmsDoTransform(
                h,
                input.as_ptr() as *const c_void,
                want.as_mut_ptr() as *mut c_void,
                input.len() as u32,
            );
            c::cmsDeleteTransform(h);
        }
        let bits = |v: &[[f64; 3]]| v.iter().flatten().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&got), bits(&want), "OkLab transform {sf:?} -> {df:?}");
    }
    unsafe {
        c::cmsCloseProfile(c_ok);
        c::cmsCloseProfile(c_xyz);
    }
}

/// Opened profiles save as the lcms2 crate saves them (no re-encoding from
/// the shim's up-front tag reads), so their MD5 IDs match too.
#[test]
fn opened_profiles_save_like_c() {
    for name in ["test1.icc", "test2.icc", "test3.icc", "test5.icc"] {
        let p = Both::file(name);
        let got = p.rust.icc().unwrap();
        let mut len = 0u32;
        unsafe { c::cmsSaveProfileToMem(p.c, std::ptr::null_mut(), &mut len) };
        let mut want = vec![0u8; len as usize];
        unsafe { c::cmsSaveProfileToMem(p.c, want.as_mut_ptr() as *mut c_void, &mut len) };
        assert_eq!(got.len(), want.len(), "{name}: saved size");
        assert!(got == want, "{name}: saved bytes differ");
    }
}

/// Thread contexts pass their adaptation state into the transforms made
/// with them.
#[test]
fn thread_context_adaptation_state_reaches_the_transform() {
    let data = testbed("test5.icc");
    let input = pixels::<3>(N);
    let mut ctx = ThreadContext::new();
    ctx.set_adaptation_state(0.0);
    let src: Profile<ThreadContext> = Profile::new_icc_context(&ctx, &data).unwrap();
    let dst: Profile<ThreadContext> = Profile::new_srgb_context(&ctx);
    let t: Transform<[u8; 3], [u8; 3], ThreadContext> = Transform::new_context(
        &ctx,
        &src,
        PixelFormat::RGB_8,
        &dst,
        PixelFormat::RGB_8,
        Intent::AbsoluteColorimetric,
    )
    .unwrap();
    let mut got = vec![[0u8; 3]; N];
    t.transform_pixels(&input, &mut got);

    let p = Both::file("test5.icc");
    let s = Both::srgb();
    let cctx = unsafe { c::cmsCreateContext(std::ptr::null_mut(), std::ptr::null_mut()) };
    let want = unsafe {
        c::cmsSetAdaptationStateTHR(cctx, 0.0);
        let t = c::cmsCreateTransformTHR(
            cctx,
            p.c,
            PixelFormat::RGB_8.0,
            s.c,
            PixelFormat::RGB_8.0,
            Intent::AbsoluteColorimetric as u32,
            0,
        );
        let out = c_run(t, &input);
        c::cmsDeleteContext(cctx);
        out
    };
    assert_same("thread context, adaptation 0", &got, &want);
}

/// Signature-type and 'cicp' tags written through the shim read back in C.
#[test]
fn signature_and_cicp_tags_reach_c() {
    let mut p = Profile::new_srgb();
    assert!(p.write_tag(
        TagSignature::TechnologyTag,
        Tag::Technology(TechnologySignature::DigitalCamera)
    ));
    assert!(p.write_tag(
        TagSignature::ColorimetricIntentImageStateTag,
        Tag::ColorimetricIntentImageState(ColorimetricIntentImageState::SceneColorimetryEstimates)
    ));
    let vs = VideoSignalType {
        colour_primaries: 9,
        transfer_characteristics: 16,
        matrix_coefficients: 0,
        video_full_range_flag: 1,
    };
    assert!(p.write_tag(TagSignature::CicpTag, Tag::VideoSignal(&vs)));
    let bytes = p.icc().unwrap();

    let back = Profile::new_icc(&bytes).unwrap();
    assert!(matches!(
        back.read_tag(TagSignature::TechnologyTag),
        Tag::Technology(TechnologySignature::DigitalCamera)
    ));
    assert!(matches!(
        back.read_tag(TagSignature::ColorimetricIntentImageStateTag),
        Tag::ColorimetricIntentImageState(ColorimetricIntentImageState::SceneColorimetryEstimates)
    ));
    match back.read_tag(TagSignature::CicpTag) {
        Tag::VideoSignal(v) => assert_eq!(*v, vs),
        other => panic!("cicp read back as {other:?}"),
    }

    let h =
        unsafe { c::cmsOpenProfileFromMem(bytes.as_ptr() as *const c_void, bytes.len() as u32) };
    assert!(!h.is_null());
    unsafe {
        let tech = c::cmsReadTag(h, TagSignature::TechnologyTag.to_u32()) as *const u32;
        assert_eq!(
            *tech,
            TechnologySignature::DigitalCamera.to_u32(),
            "C technology"
        );
        let ciis =
            c::cmsReadTag(h, TagSignature::ColorimetricIntentImageStateTag.to_u32()) as *const u32;
        assert_eq!(
            *ciis,
            ColorimetricIntentImageState::SceneColorimetryEstimates.to_u32(),
            "C image state"
        );
        let cicp = c::cmsReadTag(h, TagSignature::CicpTag.to_u32()) as *const [u8; 4];
        assert_eq!(*cicp, [9, 16, 0, 1], "C cicp");
        c::cmsCloseProfile(h);
    }
}
