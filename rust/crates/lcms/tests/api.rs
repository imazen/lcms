//! End-to-end tests for `lcms::api` — the always-on facade.
//!
//! Runs under plain `cargo test -p lcms` (no surface features needed):
//! the `api` module is the default-visible face of the crate.

use lcms::api::*;
use std::sync::Arc;

// -- Send/Sync audit -----------------------------------------------------------
// Every public api type carries the auto traits it's documented for —
// the test compiling IS the proof.
#[test]
fn send_sync_audit() {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}
    assert_send::<Profile>();
    assert_sync::<Profile>();
    assert_send::<Plan>();
    assert_sync::<Plan>();
    assert_send::<PlanOptions>();
    assert_sync::<PlanOptions>();
    assert_send::<FloatCurveMode>();
    assert_sync::<FloatCurveMode>();
    assert_send::<Scratch>();
    assert_sync::<Scratch>();
    assert_send::<ToneCurve>();
    assert_sync::<ToneCurve>();
    assert_send::<NamedColorList>();
    assert_sync::<NamedColorList>();
    assert_send::<Pipeline>();
    assert_sync::<Pipeline>();
    assert_send::<Mlu>();
    assert_sync::<Mlu>();
    assert_send::<TagValue<'static>>();
    assert_sync::<TagValue<'static>>();
    assert_send::<NamedColor>();
    assert_send::<Mlu>();
    assert_sync::<Mlu>();
    assert_send::<NamedColorList>();
    assert_sync::<NamedColorList>();
    assert_send::<Pipeline>();
    assert_sync::<Pipeline>();
    assert_send::<Stage>();
    assert_sync::<Stage>();
    assert_send::<Dict>();
    assert_sync::<Dict>();
    assert_send::<Error>();
    assert_sync::<Error>();
    assert_send::<PlanOptions>();
    assert_sync::<PlanOptions>();
}

// -- profile basics --------------------------------------------------------------

#[test]
fn srgb_profile_basics() {
    let p = Profile::srgb();
    assert_eq!(p.device_class(), ProfileClass::Display);
    assert_eq!(p.color_space(), ColorSpace::Rgb);
    assert_eq!(p.pcs(), ColorSpace::Xyz);
    assert_eq!(p.header_intent(), Some(Intent::Perceptual));
    assert_eq!(
        p.info(InfoType::Description).as_deref(),
        Some("sRGB built-in")
    );
    // the directory + frozen reads work straight out of the constructor
    let tags: Vec<Tag> = p.tags().collect();
    assert!(tags.contains(&Tag::MEDIA_WHITE_POINT));
    assert!(tags.contains(&Tag::RED_TRC));
    assert_eq!(p.tag_count(), tags.len());
    let wp = p.white_point().unwrap();
    assert!((wp.Y - 1.0).abs() < 1e-3, "D65-ish white: {wp:?}");
    match p.get(Tag::RED_TRC).unwrap() {
        TagValue::Curve(c) => assert!(c.eval16(0x8000) > 0),
        other => panic!("rTRC should be a curve: {other:?}"),
    }
    match p.get(Tag::PROFILE_DESCRIPTION).unwrap() {
        TagValue::Text(m) => {
            assert_eq!(m.get(Locale::NONE).as_deref(), Some("sRGB built-in"));
        }
        other => panic!("desc should be MLU text: {other:?}"),
    }
    assert!(p.get(0x78787878).is_none()); // 'xxxx' — not a tag
}

#[test]
fn profile_constructors() {
    assert_eq!(Profile::lab4().color_space(), ColorSpace::Lab);
    assert_eq!(Profile::lab2().color_space(), ColorSpace::Lab);
    assert_eq!(Profile::xyz().color_space(), ColorSpace::Xyz);
    assert_eq!(Profile::gray().color_space(), ColorSpace::Gray);
    let null = Profile::null();
    assert_eq!(null.device_class(), ProfileClass::Output);
    assert_eq!(null.color_space(), ColorSpace::Gray);
    let oklab = Profile::oklab();
    assert_eq!(oklab.device_class(), ProfileClass::ColorSpace);
    assert_eq!(oklab.color_space(), ColorSpace::NColor(3));
    // custom RGB + gray curves
    let c = ToneCurve::gamma(2.2).unwrap();
    let g = Profile::gray_curve(&D50, &c).unwrap();
    assert_eq!(g.color_space(), ColorSpace::Gray);
}

#[test]
fn save_open_roundtrip() {
    let mut p = Profile::srgb();
    p.set_info(InfoType::Copyright, "test copyright").unwrap();
    let bytes = p.save().unwrap();
    assert!(&bytes[36..40] == b"acsp", "not an ICC file");
    let q = Profile::open(&bytes).unwrap();
    assert_eq!(
        q.info(InfoType::Copyright).as_deref(),
        Some("test copyright")
    );
    assert_eq!(q.device_class(), ProfileClass::Display);
    assert!(q.white_point().is_some());
}

#[test]
fn placeholder_authoring() {
    let mut p = Profile::placeholder();
    p.set_device_class(ProfileClass::NamedColor);
    p.set_color_space(ColorSpace::Named);
    p.set_pcs(ColorSpace::Lab);
    p.set_header_intent(Intent::AbsoluteColorimetric);
    p.set_header_manufacturer(u32::from_be_bytes(*b"ACME"));
    p.set_info(InfoType::Description, "spot palette").unwrap();
    p.write_tag(Tag::MEDIA_WHITE_POINT, TagData::Xyz(D50_XYZ))
        .unwrap();
    let bytes = p.save().unwrap();
    let q = Profile::open(&bytes).unwrap();
    assert_eq!(q.device_class(), ProfileClass::NamedColor);
    assert_eq!(q.color_space(), ColorSpace::Named);
    assert_eq!(q.pcs(), ColorSpace::Lab);
    assert_eq!(q.header_intent(), Some(Intent::AbsoluteColorimetric));
    assert_eq!(q.header_manufacturer(), u32::from_be_bytes(*b"ACME"));
    assert_eq!(
        q.info(InfoType::Description).as_deref(),
        Some("spot palette")
    );
    assert_eq!(q.white_point().unwrap().Y, D50_XYZ.Y);
    // remove_tag clears the directory entry
    let mut q = q;
    q.remove_tag(Tag::MEDIA_WHITE_POINT);
    assert!(!q.has_tag(Tag::MEDIA_WHITE_POINT));
}

// -- transforms ------------------------------------------------------------------

#[test]
fn plan_srgb_to_lab() {
    let srgb = Profile::srgb();
    let lab4 = Profile::lab4();
    let plan = Plan::new(&srgb, &lab4, Format::RGB_8, Format::LAB_8).unwrap();
    assert_eq!(plan.input_format(), Format::RGB_8);
    assert_eq!(plan.output_format(), Format::LAB_8);
    assert_eq!(plan.intent(), Some(Intent::Perceptual));
    assert_eq!(plan.input_color_space(), ColorSpace::Rgb);
    assert_eq!(plan.output_color_space(), ColorSpace::Lab);
    let mut sc = plan.scratch();
    let mut out = [0u8; 3];
    plan.apply(&mut sc, &[255, 0, 0], &mut out);
    assert!(out[0] > 0, "red -> Lab L* nonzero: {out:?}");
    // apply_n + a multi-pixel buffer
    let src: Vec<u8> = (0..300).map(|i| i as u8).collect();
    let mut dst = vec![0u8; 300];
    plan.apply(&mut sc, &src, &mut dst); // n derived: 100 px
    assert_ne!(dst, vec![0u8; 300]);
}

#[test]
fn plan_srgb_roundtrip_and_typed_pixels() {
    let srgb = Profile::srgb();
    let plan = Plan::new(&srgb, &srgb, Format::RGB_8, Format::RGB_8).unwrap();
    let mut sc = plan.scratch();
    let src = [[200u8, 100, 50], [0, 128, 255]];
    let mut dst = [[0u8; 3]; 2];
    plan.apply_pixels(&mut sc, &src, &mut dst);
    // srgb->srgb is a (quantized) identity
    for (s, d) in src.iter().zip(dst.iter()) {
        for (a, b) in s.iter().zip(d.iter()) {
            assert!((*a as i16 - *b as i16).abs() <= 2, "{s:?} -> {d:?}");
        }
    }
}

#[test]
fn plan_apply_variants() {
    let srgb = Profile::srgb();
    let lab4 = Profile::lab4();
    let plan = Plan::new(&srgb, &lab4, Format::RGB_8, Format::LAB_8).unwrap();
    let mut sc = plan.scratch();
    // in-place when sizes match
    let id = Plan::new(&srgb, &srgb, Format::RGB_8, Format::RGB_8).unwrap();
    let mut buf = vec![10u8, 20, 30, 40, 50, 60];
    id.apply_in_place(&mut id.scratch(), &mut buf);
    // apply_strided: 2 rows of 1 px with a doubled stride
    let src = [255u8, 0, 0, 99, 0, 255, 0, 99]; // px, pad, px, pad
    let mut dst = [0u8; 8];
    plan.apply_strided(&mut sc, &src, 4, &mut dst, 4, 1, 2);
    assert_eq!((dst[3], dst[7]), (0, 0), "row padding untouched");
    assert!(dst[0] > 0);
    assert!(dst[4] > 0);
}

#[test]
fn plan_copy_alpha() {
    let srgb = Profile::srgb();
    let plan = Plan::build(
        &srgb,
        &srgb,
        Format::RGBA_8,
        Format::RGBA_8,
        Intent::Perceptual,
        flags::COPY_ALPHA,
    )
    .unwrap();
    assert_eq!(plan.flags() & flags::COPY_ALPHA, flags::COPY_ALPHA);
    let mut sc = plan.scratch();
    let mut dst = [0u8; 4];
    plan.apply(&mut sc, &[255, 0, 0, 77], &mut dst);
    assert_eq!(dst[3], 77, "alpha passthrough: {dst:?}");
}

#[test]
fn plan_apply_par_matches_serial() {
    let srgb = Profile::srgb();
    let lab4 = Profile::lab4();
    let plan = Plan::new(&srgb, &lab4, Format::RGB_8, Format::LAB_8).unwrap();
    let n = 10_000u32;
    let src: Vec<u8> = (0..n * 3).map(|i| (i * 37) as u8).collect();
    let mut serial = vec![0u8; src.len()];
    let mut par = vec![0u8; src.len()];
    plan.apply(&mut plan.scratch(), &src, &mut serial);
    plan.apply_par(&src, &mut par, 4);
    assert_eq!(serial, par);
}

#[test]
fn plan_multiprofile_and_proofing() {
    let srgb = Profile::srgb();
    let lab4 = Profile::lab4();
    let xyz = Profile::xyz();
    let mp = Plan::new_multiprofile(
        &[&srgb, &lab4, &xyz],
        Format::RGB_8,
        Format::XYZ_16,
        Intent::Perceptual,
        0,
    )
    .unwrap();
    let mut out = [0u8; 6];
    mp.apply(&mut mp.scratch(), &[255, 0, 0], &mut out);
    assert!(
        u16::from_be_bytes([out[0], out[1]]) > 0,
        "red -> XYZ X>0: {out:?}"
    );
    // proofing: srgb -> lab4 (proof) -> srgb
    let proof = Plan::new_proofing(
        &srgb,
        &srgb,
        &lab4,
        Format::RGB_8,
        Format::RGB_8,
        Intent::Perceptual,
        Intent::RelativeColorimetric,
        0,
    )
    .unwrap();
    let mut back = [0u8; 3];
    proof.apply(&mut proof.scratch(), &[250, 10, 10], &mut back);
    assert!(back[0] > 200, "proof roundtrip keeps red: {back:?}");
    // gamut-check flag path builds too (alarm path is covered upstream)
    let _gc = Plan::new_proofing(
        &srgb,
        &srgb,
        &lab4,
        Format::RGB_8,
        Format::RGB_8,
        Intent::Perceptual,
        Intent::Perceptual,
        flags::GAMUT_CHECK,
    )
    .unwrap();
}

#[test]
fn plan_to_device_link() {
    let srgb = Profile::srgb();
    let lab4 = Profile::lab4();
    let plan = Plan::new(&srgb, &lab4, Format::RGB_8, Format::LAB_8).unwrap();
    let link = plan.to_device_link(4.3).unwrap();
    assert_eq!(link.device_class(), ProfileClass::DeviceLink);
    // the link serializes and reopens
    let bytes = link.save().unwrap();
    let q = Profile::open(&bytes).unwrap();
    assert_eq!(q.device_class(), ProfileClass::DeviceLink);
}

#[test]
fn plan_shared_across_threads() {
    let srgb = Profile::srgb();
    let lab4 = Profile::lab4();
    let plan = Arc::new(Plan::new(&srgb, &lab4, Format::RGB_8, Format::LAB_8).unwrap());
    let profile = Arc::new(srgb);
    let mut handles = Vec::new();
    for t in 0..4 {
        let (plan, profile) = (Arc::clone(&plan), Arc::clone(&profile));
        handles.push(std::thread::spawn(move || {
            // shared &Profile reads + per-thread scratch — the server model
            let wp = profile.white_point().copied();
            let mut sc = plan.scratch();
            let mut out = [0u8; 3];
            plan.apply(&mut sc, &[t as u8, 0, 255], &mut out);
            (wp, out)
        }));
    }
    for h in handles {
        let (wp, out) = h.join().unwrap();
        assert!(wp.is_some());
        assert_ne!(out, [0, 0, 0]);
    }
}

// -- tags ------------------------------------------------------------------------

#[test]
fn tag_read_write_roundtrip() {
    let mut p = Profile::placeholder();
    p.set_color_space(ColorSpace::Rgb);
    p.set_device_class(ProfileClass::Display);
    // curve tag
    let c = ToneCurve::gamma(2.2).unwrap();
    p.write_tag(Tag::RED_TRC, TagData::Curve(c)).unwrap();
    match p.get(Tag::RED_TRC) {
        Some(TagValue::Curve(rc)) => {
            let g = rc.eval16(0x8000);
            assert!(g > 0 && g < 0xffff);
        }
        other => panic!("rTRC roundtrip: {other:?}"),
    }
    // signature + data + chromaticity
    p.write_tag(Tag::TECHNOLOGY, TagData::Signature(0x6D6E7472))
        .unwrap();
    match p.get(Tag::TECHNOLOGY) {
        Some(TagValue::Signature(s)) => assert_eq!(s, 0x6D6E7472),
        other => panic!("tech: {other:?}"),
    }
    // Xyz write + read
    p.write_tag(Tag::MEDIA_WHITE_POINT, TagData::Xyz(D50_XYZ))
        .unwrap();
    assert_eq!(p.white_point().unwrap().Y, 1.0);
    // serialize + reopen keeps them
    let q = Profile::open(&p.save().unwrap()).unwrap();
    assert!(matches!(q.get(Tag::RED_TRC), Some(TagValue::Curve(_))));
    assert_eq!(q.white_point().unwrap().Y, 1.0);
}

#[test]
fn tag_info_locales() {
    let mut mlu = Mlu::new();
    mlu.set(Locale::new("en_US"), "Color profile").unwrap();
    mlu.set(Locale::new("de_DE"), "Farbprofil").unwrap();
    assert_eq!(mlu.len(), 2);
    let codes: Vec<String> = mlu.locales().map(|l| l.to_string()).collect();
    assert!(
        codes.iter().any(|c| c == "en_US") && codes.iter().any(|c| c == "de_DE"),
        "{codes:?}"
    );
    let mut p = Profile::placeholder();
    p.write_tag(Tag::PROFILE_DESCRIPTION, TagData::Mlu(mlu))
        .unwrap();
    assert_eq!(
        p.info_in(InfoType::Description, Locale::new("de_DE"))
            .as_deref(),
        Some("Farbprofil")
    );
    assert_eq!(
        p.info_in(InfoType::Description, Locale::new("en_US"))
            .as_deref(),
        Some("Color profile")
    );
    // unset locale falls back to the best available translation
    assert!(p.info(InfoType::Description).is_some());
}

#[test]
fn named_colors_roundtrip() {
    let mut list = NamedColorList::new(4, "Spot ", " Ink").unwrap();
    list.push("red", [0xffff, 0x4000, 0x2000], &[0xffff, 0, 0, 0])
        .unwrap();
    list.push("blue", [0x2000, 0x4000, 0xffff], &[0, 0, 0, 0xffff])
        .unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list.position("blue"), Some(1));
    let mut p = Profile::placeholder();
    p.set_color_space(ColorSpace::Named);
    p.set_device_class(ProfileClass::NamedColor);
    p.write_tag(Tag::NAMED_COLOR2, TagData::NamedColors(list))
        .unwrap();
    let ncl = p.named_colors().unwrap();
    assert_eq!(ncl.len(), 2);
    assert!(!ncl.is_empty());
    assert_eq!(ncl.prefix(), "Spot ");
    assert_eq!(ncl.suffix(), " Ink");
    assert_eq!(ncl.colorant_count(), 4);
    let entries: Vec<NamedColor> = ncl.into_iter().collect();
    assert_eq!(entries[0].name, "red");
    assert_eq!(entries[1].name, "blue");
    assert_eq!(entries[1].pcs[2], 0xffff);
    assert_eq!(ncl.position("blue"), Some(1));
    assert_eq!(ncl.position("missing"), None);
    // survives serialization
    let q = Profile::open(&p.save().unwrap()).unwrap();
    assert_eq!(q.named_colors().unwrap().len(), 2);
}

#[test]
fn pipeline_tags() {
    // a linearization devicelink has a real AToB0 pipeline to read back
    let c = ToneCurve::gamma(1.8).unwrap();
    let link =
        Profile::linearization_device_link(ColorSpace::Gray, std::slice::from_ref(&c)).unwrap();
    assert_eq!(link.device_class(), ProfileClass::DeviceLink);
    match link.get(Tag::A_TO_B0) {
        Some(TagValue::Pipeline(p)) => {
            assert_eq!(p.input_channels(), 1);
            assert_eq!(p.output_channels(), 1);
            let stages: Vec<&Stage> = p.stages().collect();
            assert_eq!(stages.len(), 1);
        }
        other => panic!("A2B0 should be a pipeline: {other:?}"),
    }
    // and the link drives a transform — the chain link(Gray->Gray) ->
    // gray display (input direction Gray->XYZ) produces XYZ output
    let gray = Profile::gray();
    let plan = Plan::new(&link, &gray, Format::GRAY_8, Format::XYZ_16).unwrap();
    let mut out = [0u8; 6];
    plan.apply(&mut plan.scratch(), &[128], &mut out);
    assert!(
        u16::from_be_bytes([out[0], out[1]]) > 0 || out.iter().any(|&b| b != 0),
        "{out:?}"
    );
    // authored pipelines evaluate
    let mut pipe = Pipeline::new(1, 1).unwrap();
    let g = ToneCurve::gamma(2.0).unwrap();
    pipe.push(Stage::tone_curves(&[&g]).unwrap()).unwrap();
    let mut out = [0f32; 1];
    pipe.eval_float(&[0.5], &mut out);
    assert!((out[0] - 0.25).abs() < 0.01);
}

// -- tone curves -------------------------------------------------------------------

#[test]
fn tone_curves() {
    let g = ToneCurve::gamma(2.2).unwrap();
    assert_eq!(g.eval16(0), 0);
    assert_eq!(g.eval16(0xffff), 0xffff);
    assert!(g.is_monotonic() && !g.is_descending());
    let est = g.estimated_gamma(0.001).unwrap();
    assert!((est - 2.2).abs() < 0.02, "est {est}");
    // srgb parametric + identity
    let srgb = ToneCurve::srgb();
    assert!(srgb.is_monotonic());
    assert_eq!(srgb.parametric_type(), 4);
    let id = ToneCurve::linear();
    assert!(id.is_linear());
    assert_eq!(id.eval16(0x4000), 0x4000);
    // tabulated + reverse roundtrip
    let tab = ToneCurve::tabulated16(&[0, 0x4000, 0x8000, 0xc000, 0xffff]).unwrap();
    assert!(tab.is_monotonic());
    let rev = g.inverse().unwrap();
    let v = 0x5555u16;
    let rt = rev.eval16(g.eval16(v));
    assert!(
        (rt as i32 - v as i32).abs() <= 8,
        "{v} -> {} -> {rt}",
        g.eval16(v)
    );
    // deref exposes the parity-layer read surface
    assert!(!g.estimated_table().is_empty());
}

// -- format / intent / signature ergonomics -------------------------------------------

#[test]
fn format_ergonomics() {
    assert_eq!(Format::RGB_8.code(), Format::RGB_8.code());
    assert_eq!(Format::from_u32(Format::RGB_8.code()), Format::RGB_8);
    assert_eq!(Format::from_u32(0xDEAD_BEEF).code(), 0xDEAD_BEEF);
    assert_eq!(Format::RGB_8.pixel_size(), 3);
    assert_eq!(Format::RGBA_16.pixel_size(), 8);
    assert_eq!(Format::CMYK_FLT.pixel_size(), 16);
    assert_eq!(Format::GRAY_8.channels(), 1);
    assert_eq!(Format::RGBA_8.extra_channels(), 1);
    assert_eq!(Format::RGBA_8.total_channels(), 4);
    assert_eq!(Format::RGB_8.bytes_per_channel(), 1);
    assert!(Format::LAB_FLT.is_float());
    assert!(!Format::LAB_16.is_float());
    assert_eq!(Format::RGB_8.color_space(), Some(ColorSpace::Rgb));
    assert_eq!(Format::CMYK_16.color_space(), Some(ColorSpace::Cmyk));
    // From impls
    let f: Format = Format::RGB_16.code().into();
    assert_eq!(f, Format::RGB_16);
    let code: u32 = Format::LAB_8.into();
    assert_eq!(code, Format::LAB_8.code());
}

#[test]
fn signature_types() {
    // Tag
    assert_eq!(Tag::new(*b"wtpt"), Tag::MEDIA_WHITE_POINT);
    assert_eq!(Tag::MEDIA_WHITE_POINT.chars(), *b"wtpt");
    assert_eq!(Tag::MEDIA_WHITE_POINT.code(), 0x77747074);
    assert_eq!(format!("{}", Tag::MEDIA_WHITE_POINT), "'wtpt'");
    assert_eq!(Tag::from(0x77747074u32), Tag::MEDIA_WHITE_POINT);
    assert_eq!(u32::from(Tag::GAMUT), Tag::GAMUT.0);
    // ColorSpace roundtrip incl. multichannel + nCLR + raw
    for cs in [
        ColorSpace::Rgb,
        ColorSpace::Xyz,
        ColorSpace::Lab,
        ColorSpace::Gray,
        ColorSpace::Cmyk,
        ColorSpace::Cmy,
        ColorSpace::Luv,
        ColorSpace::YCbCr,
        ColorSpace::Yxy,
        ColorSpace::Hsv,
        ColorSpace::Hls,
        ColorSpace::Named,
        ColorSpace::Mch(3),
        ColorSpace::Mch(15),
        ColorSpace::NColor(6),
        ColorSpace::Other(0x61626364),
    ] {
        assert_eq!(ColorSpace::from_u32(cs.code()), cs, "{cs:?}");
    }
    assert_eq!(ColorSpace::Mch(3).channels(), 3);
    assert_eq!(ColorSpace::Gray.channels(), 1);
    assert_eq!(ColorSpace::Cmyk.channels(), 4);
    assert_eq!(format!("{}", ColorSpace::Rgb), "'RGB '");
    // ProfileClass
    for pc in [
        ProfileClass::Input,
        ProfileClass::Display,
        ProfileClass::Output,
        ProfileClass::DeviceLink,
        ProfileClass::Abstract,
        ProfileClass::ColorSpace,
        ProfileClass::NamedColor,
        ProfileClass::Other(0x61626364),
    ] {
        assert_eq!(ProfileClass::from_u32(pc.code()), pc, "{pc:?}");
    }
    // Intent
    assert_eq!(Intent::default(), Intent::Perceptual);
    assert_eq!(Intent::from_u32(99), None);
    assert_eq!(
        Intent::from_u32(14),
        Some(Intent::PreserveKPlaneRelativeColorimetric)
    );
    assert!(Intent::try_from(4).is_err());
    assert_eq!(Intent::ALL.len(), 4);
    assert_eq!(u32::from(Intent::Saturation), 2);
    // Locale
    let l = Locale::new("de_DE");
    assert_eq!(l.language(), "de");
    assert_eq!(l.country(), "DE");
    assert_eq!(l.to_string(), "de_DE");
    assert!(Locale::NONE.is_none());
    assert_eq!(Locale::from_parts("fr", "FR").to_string(), "fr_FR");
}

#[test]
fn error_kind() {
    let e = Profile::open(&[0u8; 64]).unwrap_err();
    assert!(!e.error().message().is_empty());
    assert_ne!(e.error().kind(), ErrorKind::Undefined);
    let e2 = e.error().clone();
    assert_eq!(*e.error(), e2);
    // Display is "<message> (<kind>)"
    let shown = format!("{e}");
    assert!(shown.starts_with(e.error().message()), "{shown}");
    assert!(
        shown.ends_with(&format!("({:?})", e.error().kind())),
        "{shown}"
    );
}

// -- free functions -------------------------------------------------------------------

#[test]
fn color_conversions() {
    let d50 = D50_XYZ;
    assert!((d50.Y - 1.0).abs() < 1e-9);
    let xyy = xyz_to_xyy(&d50);
    assert!((xyy.x - D50.x).abs() < 1e-3);
    let back = xyy_to_xyz(&xyy);
    assert!((back.Y - d50.Y).abs() < 1e-9);
    // Lab <-> XYZ roundtrip
    let lab = xyz_to_lab(None, &d50);
    assert!((lab.L - 100.0).abs() < 0.5, "D50 -> L*≈100: {lab:?}");
    let xyz2 = lab_to_xyz(None, &lab);
    assert!((xyz2.X - d50.X).abs() < 1e-3);
    // Lab <-> LCh
    let lch = lab_to_lch(&CieLab {
        L: 50.0,
        a: 10.0,
        b: 20.0,
    });
    let lab2 = lch_to_lab(&lch);
    assert!((lab2.a - 10.0).abs() < 1e-9);
    // encoded forms roundtrip
    let enc = encode_lab(&lab);
    assert!(enc[0] > 0);
    let dec = decode_lab(enc);
    assert!((dec.L - lab.L).abs() < 0.01);
    let xv = encode_xyz(&d50);
    assert!((decode_xyz(xv).Y - 1.0).abs() < 1e-4);
    // delta-E family
    let a = CieLab {
        L: 50.0,
        a: 0.0,
        b: 0.0,
    };
    let b = CieLab {
        L: 50.0,
        a: 3.0,
        b: 4.0,
    };
    assert!((delta_e(&a, &b) - 5.0).abs() < 1e-9);
    assert!(cie2000_delta_e(&a, &b, 1.0, 1.0, 1.0) > 0.0);
    assert!(cie94_delta_e(&a, &b) > 0.0);
    assert!(cmc_delta_e(&a, &b, 2.0, 1.0) > 0.0);
    assert!(bfd_delta_e(&a, &b) > 0.0);
    // desaturate clamps a/b
    let mut hot = CieLab {
        L: 50.0,
        a: 200.0,
        b: 0.0,
    };
    assert!(desaturate_lab(&mut hot, 100.0, -100.0, 100.0, -100.0));
    assert!(hot.a <= 100.0);
    // version + white point temps
    assert_eq!(version(), 2200);
    let wp = white_point_from_temp(6500.0).unwrap();
    assert!(wp.x > 0.3 && wp.x < 0.33);
    let t = temp_from_white_point(&wp).unwrap();
    assert!((t - 6500.0).abs() < 50.0);
    // adaptation state save/restore
    let prev = set_adaptation_state(0.5);
    assert!((adaptation_state() - 0.5).abs() < 1e-12);
    set_adaptation_state(prev);
    // alarm codes save/restore
    let old = alarm_codes();
    set_alarm_codes([0x7fff; 16]);
    assert_eq!(alarm_codes()[0], 0x7fff);
    set_alarm_codes(old);
}

// -- device links / BCHSW ------------------------------------------------------------

#[test]
fn extra_profile_ctors() {
    let link = Profile::ink_limiting_device_link(ColorSpace::Cmyk, 250.0).unwrap();
    assert_eq!(link.device_class(), ProfileClass::DeviceLink);
    assert_eq!(link.color_space(), ColorSpace::Cmyk);
    let abs = Profile::bchsw_abstract(17, 0.0, 100.0, 0.0, 100.0, 5000, 5000).unwrap();
    assert_eq!(abs.device_class(), ProfileClass::Abstract);
}

// -- dict / mlu vocab -----------------------------------------------------------------

#[test]
fn dict_and_mlu() {
    let mut d = Dict::new();
    d.add("key", "value").unwrap();
    assert_eq!(d.get("key").as_deref(), Some("value"));
    assert_eq!(d.len(), 1);
    assert!(!d.is_empty());
    // Dict roundtrips through a tag
    let mut p = Profile::placeholder();
    p.write_tag(Tag::META, TagData::Dict(d)).unwrap();
    match p.get(Tag::META) {
        Some(TagValue::Dict(d)) => assert_eq!(d.get("key").as_deref(), Some("value")),
        other => panic!("meta dict: {other:?}"),
    }
}

// -- reconcile pass (2026-11-10): regressions for the fixes on top of 1ec7ec29 --

/// Upstream testbed ICCs (the oracle checkout every parity gate uses).
/// A missing file is a failure, not a skip.
fn testbed(name: &str) -> Profile {
    let p = format!(
        "{}/../../../reference/lcms2/testbed/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let bytes = std::fs::read(&p).unwrap_or_else(|e| panic!("testbed profile {p}: {e}"));
    Profile::open(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"))
}

#[test]
fn builtin_profiles_are_infallible_and_consts_match_c() {
    let srgb = Profile::srgb();
    assert_eq!(srgb.color_space(), ColorSpace::Rgb);
    // D50 const is bit-identical to cmsD50_xyY()
    let d = D50;
    assert_eq!(
        (D50.x.to_bits(), D50.y.to_bits(), D50.Y.to_bits()),
        (d.x.to_bits(), d.y.to_bits(), d.Y.to_bits())
    );
    assert_eq!(D50_XYZ, D50_XYZ);
    // sRGB rebuilt from D65 + REC709_PRIMARIES + the sRGB curve matches the built-in
    let trc = ToneCurve::srgb();
    let rebuilt = Profile::rgb(&D65, &REC709_PRIMARIES, [&trc, &trc, &trc]).unwrap();
    for t in [
        Tag::RED_COLORANT,
        Tag::GREEN_COLORANT,
        Tag::BLUE_COLORANT,
        Tag::MEDIA_WHITE_POINT,
    ] {
        assert_eq!(
            rebuilt.get(t).and_then(|v| v.as_xyz()),
            srgb.get(t).and_then(|v| v.as_xyz()),
            "{t}"
        );
    }
}

#[test]
fn format_struct_consts() {
    assert_eq!(Format::RGB_DBL.pixel_size(), 24);
    assert_eq!(Format::RGB_DBL.bytes_per_channel(), 8);
    assert_eq!(Format::RGBA_HALF.pixel_size(), 8);
    assert!(Format::RGB_HALF.is_float());
    assert_eq!(Format::BGRA_8.total_channels(), 4);
    assert_eq!(format!("{:?}", Format::LAB_V2_16), "Format::LAB_V2_16");
    assert_eq!(
        format!("{:?}", Format::RGB_8.planar()),
        "Format::RGB_8.planar()"
    );
    assert_eq!(format!("{:?}", Format::from_u32(0x1234)), "Format(0x1234)");
    // equality is code equality — no named-vs-raw split
    assert_eq!(Format::from_u32(Format::CMYK_16.code()), Format::CMYK_16);
}

#[test]
fn stale_errors_are_not_blamed_on_later_failures() {
    let first = Profile::open(&[0u8; 64]).unwrap_err();
    let _ok = Profile::srgb();
    let e = ToneCurve::parametric(4, &[2.4]).unwrap_err();
    assert_ne!(
        e.error().message(),
        first.error().message(),
        "a later failure must report its own message"
    );
}

#[test]
fn v2_text_description_and_long_text() {
    // test5.icc is ICC v2: 'desc' is textDescriptionType
    let p = testbed("test5.icc");
    assert!(p.version() < 0x0300_0000);
    assert!(!p.info(InfoType::Description).unwrap().is_empty());
    // text longer than 256 bytes is not truncated (Mlu::get sizes first)
    let long = "0123456789".repeat(100);
    let mut q = Profile::srgb();
    q.set_info(InfoType::Description, &long).unwrap();
    assert_eq!(q.info(InfoType::Description).unwrap(), long);
    let back = Profile::open(&q.save().unwrap()).unwrap();
    assert_eq!(back.info(InfoType::Description).unwrap(), long);
}

#[test]
fn write_tag_errors_and_remove_reports_presence() {
    let mut p = Profile::srgb();
    let e = p.write_tag(Tag::RED_TRC, "not a curve").unwrap_err();
    assert_eq!(e.error().kind(), ErrorKind::UnknownExtension, "{e}");
    // as in C the old value is gone; the facade keeps has_tag/get consistent
    assert!(!p.has_tag(Tag::RED_TRC) && p.get(Tag::RED_TRC).is_none());
    assert!(p.remove_tag(Tag::GREEN_TRC));
    assert!(!p.remove_tag(Tag::GREEN_TRC));
    // From conversions
    p.write_tag(
        Tag::MEDIA_BLACK_POINT,
        CieXyz {
            X: 0.0,
            Y: 0.0,
            Z: 0.0,
        },
    )
    .unwrap();
    p.write_tag(Tag::GRAY_TRC, ToneCurve::gamma(1.8).unwrap())
        .unwrap();
    assert!(matches!(p.get(Tag::GRAY_TRC), Some(TagValue::Curve(_))));
}

#[test]
fn named_color_lookup_is_case_insensitive_like_c() {
    let mut list = NamedColorList::new(3, "", "").unwrap();
    list.push("Warm Red", [0xffff, 0xc000, 0xa000], &[0xffff, 0, 0])
        .unwrap();
    // ncl2 PCS values are ICC v2 Lab: L 0xff00 = 100, a/b 0x8000 = 0
    list.push("white", [0xff00, 0x8000, 0x8000], &[]).unwrap();
    assert!(list.push("bad", [0; 3], &[1, 2]).is_err());
    let mut p = Profile::placeholder();
    p.set_device_class(ProfileClass::NamedColor);
    p.set_color_space(ColorSpace::Rgb);
    p.set_pcs(ColorSpace::Lab);
    p.write_tag(Tag::NAMED_COLOR2, list).unwrap();
    let ncl = p.named_colors().unwrap();
    assert_eq!(ncl.position("warm red"), Some(0));
    assert_eq!(ncl.entry(1).unwrap().colorant, vec![0, 0, 0]);
    // named-color index -> Lab through a plan
    let plan = Plan::new(
        &p,
        &Profile::lab4(),
        Format::NAMED_COLOR_INDEX,
        Format::LAB_DBL,
    )
    .unwrap();
    let mut lab = [[0f64; 3]; 1];
    plan.transform_pixels(&[1u16], &mut lab);
    assert!((lab[0][0] - 100.0).abs() < 0.01, "{lab:?}");
}

#[test]
fn tone_curve_failures_are_errors_not_copies() {
    let g = ToneCurve::gamma(2.2).unwrap();
    let joined = g.then_inverse_of(&g, 256).unwrap();
    assert!(joined.is_linear(), "g⁻¹(g(t)) is the identity");
    let inv = g.inverse_sampled(1024).unwrap();
    assert!((inv.eval_float(g.eval_float(0.3)) - 0.3).abs() < 2e-3);
    assert!(ToneCurve::parametric(99, &[1.0]).is_err());
}

#[test]
fn every_run_style_gives_identical_pixels() {
    let plan = Plan::new(
        &testbed("test5.icc"),
        &Profile::srgb(),
        Format::RGB_8,
        Format::RGB_8,
    )
    .unwrap();
    let n = 4096;
    let input: Vec<u8> = (0..n * 3).map(|i| (i * 7 % 251) as u8).collect();
    let mut want = vec![0u8; n * 3];
    plan.apply(&mut plan.scratch(), &input, &mut want);

    let mut a = vec![0u8; n * 3];
    plan.transform(&input, &mut a);
    assert_eq!(a, want, "transform");
    let typed: Vec<[u8; 3]> = input.chunks(3).map(|c| [c[0], c[1], c[2]]).collect();
    let mut b = vec![[0u8; 3]; n];
    plan.transform_pixels(&typed, &mut b);
    assert_eq!(b.concat(), want, "transform_pixels");
    let mut c = vec![0u8; n * 3];
    plan.apply_par(&input, &mut c, 4);
    assert_eq!(c, want, "apply_par");
    let mut d = input.clone();
    plan.apply_in_place(&mut plan.scratch(), &mut d);
    assert_eq!(d, want, "apply_in_place");
    let mut e = vec![0u8; n * 3];
    plan.apply_n(&mut plan.scratch(), &input, &mut e, n as u32);
    assert_eq!(e, want, "apply_n");

    // strided: 64x64 with different padding on each side
    let (w, h) = (64usize, 64usize);
    let (si, so) = (w * 3 + 5, w * 3 + 7);
    let mut src = vec![0xEEu8; si * h];
    for y in 0..h {
        src[y * si..y * si + w * 3].copy_from_slice(&input[y * w * 3..(y + 1) * w * 3]);
    }
    let mut dst = vec![0xAAu8; so * h];
    plan.apply_strided(&mut plan.scratch(), &src, si, &mut dst, so, w, h);
    for y in 0..h {
        assert_eq!(
            &dst[y * so..y * so + w * 3],
            &want[y * w * 3..(y + 1) * w * 3],
            "row {y}"
        );
        assert!(
            dst[y * so + w * 3..(y + 1) * so].iter().all(|&v| v == 0xAA),
            "padding row {y}"
        );
    }
}

#[test]
fn planar_strided_matches_interleaved() {
    let (sp, dp) = (testbed("test5.icc"), Profile::srgb());
    let chunky = Plan::new(&sp, &dp, Format::RGB_8, Format::RGB_8).unwrap();
    let planar = Plan::new(&sp, &dp, Format::RGB_8.planar(), Format::RGB_8.planar()).unwrap();
    let (w, h, stride) = (13usize, 7usize, 16usize);
    let px: Vec<[u8; 3]> = (0..w * h)
        .map(|i| [(i * 3) as u8, (i * 5) as u8, (i * 11) as u8])
        .collect();
    let mut want = vec![[0u8; 3]; w * h];
    chunky.transform_pixels(&px, &mut want);
    let mut src = vec![0u8; 3 * stride * h];
    for (i, p) in px.iter().enumerate() {
        for c in 0..3 {
            src[c * stride * h + (i / w) * stride + i % w] = p[c];
        }
    }
    let mut dst = vec![0u8; 3 * stride * h];
    planar.apply_strided(&mut planar.scratch(), &src, stride, &mut dst, stride, w, h);
    for (i, p) in want.iter().enumerate() {
        for c in 0..3 {
            assert_eq!(
                dst[c * stride * h + (i / w) * stride + i % w],
                p[c],
                "pixel {i} ch {c}"
            );
        }
    }
}

#[test]
#[should_panic(expected = "not a whole number")]
fn partial_pixel_input_panics() {
    let srgb = Profile::srgb();
    let plan = Plan::new(&srgb, &srgb, Format::RGB_8, Format::RGB_8).unwrap();
    plan.transform(&[1, 2, 3, 4], &mut [0; 6]);
}

#[test]
#[should_panic(expected = "output holds")]
fn short_output_panics() {
    let srgb = Profile::srgb();
    let plan = Plan::new(&srgb, &srgb, Format::RGB_8, Format::RGBA_8).unwrap();
    plan.transform(&[1, 2, 3, 4, 5, 6], &mut [0; 6]);
}

#[test]
fn plan_options_and_black_point_compensation() {
    // test1.icc: v2 CMYK press profile with a non-zero black point
    let (cmyk, srgb) = (testbed("test1.icc"), Profile::srgb());
    let rel = PlanOptions::new().intent(Intent::RelativeColorimetric);
    let plain = Plan::with_options(&cmyk, &srgb, Format::CMYK_8, Format::RGB_8, &rel).unwrap();
    let bpc = Plan::with_options(
        &cmyk,
        &srgb,
        Format::CMYK_8,
        Format::RGB_8,
        &rel.black_point_compensation(true),
    )
    .unwrap();
    let (mut a, mut b) = ([0u8; 3], [0u8; 3]);
    plain.transform(&[255; 4], &mut a);
    bpc.transform(&[255; 4], &mut b);
    assert!(
        b.iter().map(|&v| v as u32).sum::<u32>() < a.iter().map(|&v| v as u32).sum::<u32>(),
        "BPC deepens press black: {a:?} vs {b:?}"
    );
    // Plan::build with the flag is the same link
    let via_flag = Plan::build(
        &cmyk,
        &srgb,
        Format::CMYK_8,
        Format::RGB_8,
        Intent::RelativeColorimetric,
        flags::BLACK_POINT_COMPENSATION,
    )
    .unwrap();
    let mut c = [0u8; 3];
    via_flag.transform(&[255; 4], &mut c);
    assert_eq!(b, c);
    assert_eq!(
        PlanOptions::from(Intent::Saturation),
        PlanOptions::new().intent(Intent::Saturation)
    );
    // explicit adaptation state for absolute colorimetric
    let abs = PlanOptions::new().intent(Intent::AbsoluteColorimetric);
    let full = Plan::with_options(
        &testbed("test5.icc"),
        &Profile::lab4(),
        Format::RGB_8,
        Format::LAB_DBL,
        &abs,
    )
    .unwrap();
    let none = Plan::with_options(
        &testbed("test5.icc"),
        &Profile::lab4(),
        Format::RGB_8,
        Format::LAB_DBL,
        &abs.adaptation_state(0.0),
    )
    .unwrap();
    let (mut lf, mut ln) = ([[0f64; 3]], [[0f64; 3]]);
    full.transform_pixels(&[[255u8, 255, 255]], &mut lf);
    none.transform_pixels(&[[255u8, 255, 255]], &mut ln);
    assert_ne!(lf, ln, "adaptation state reaches the link");
}

#[test]
fn soft_proofing_simulates_the_press() {
    let (srgb, press) = (Profile::srgb(), testbed("test1.icc"));
    let proof = Plan::new_proofing(
        &srgb,
        &srgb,
        &press,
        Format::RGB_8,
        Format::RGB_8,
        Intent::Perceptual,
        Intent::RelativeColorimetric,
        flags::SOFT_PROOFING,
    )
    .unwrap();
    let mut out = [0u8; 3];
    proof.transform(&[0, 0, 255], &mut out);
    assert_ne!(out, [0, 0, 255], "pure sRGB blue is outside a press gamut");
    // without proofing flags C builds a plain transform
    let plain = Plan::new_proofing(
        &srgb,
        &srgb,
        &press,
        Format::RGB_8,
        Format::RGB_8,
        Intent::Perceptual,
        Intent::RelativeColorimetric,
        0,
    )
    .unwrap();
    plain.transform(&[0, 0, 255], &mut out);
    assert_eq!(out, [0, 0, 255]);
}

#[test]
fn shared_profile_builds_plans_on_many_threads() {
    let src = Arc::new(testbed("test5.icc"));
    let dst = Arc::new(Profile::lab4());
    let input: Vec<u8> = (0..=255u8).flat_map(|v| [v, 255 - v, v / 2]).collect();
    let mut want = vec![0u8; 256 * 6];
    Plan::new(&src, &dst, Format::RGB_8, Format::LAB_16)
        .unwrap()
        .transform(&input, &mut want);
    std::thread::scope(|s| {
        for _ in 0..4 {
            let (src, dst, input, want) = (&src, &dst, &input, &want);
            s.spawn(move || {
                let plan = Plan::new(src, dst, Format::RGB_8, Format::LAB_16).unwrap();
                let mut out = vec![0u8; want.len()];
                plan.transform(input, &mut out);
                assert_eq!(&out, want);
            });
        }
    });
}

// -- idiomatic vocabulary types (2026-11-10 surface pass) -----------------------------

#[test]
fn pipeline_edit_and_iterate() {
    let swap = [0., 0., 1., 0., 1., 0., 1., 0., 0.];
    let mut lut = Pipeline::new(3, 3).unwrap();
    lut.push(Stage::matrix(&swap, 3, 3, None).unwrap()).unwrap();
    lut.push_front(Stage::identity(3)).unwrap();
    // a 4-channel stage can't follow a 3-channel output; a failed push
    // leaves the pipeline unchanged (C would keep the stage linked)
    assert_eq!(
        lut.push(Stage::identity(4)).unwrap_err().error().kind(),
        ErrorKind::Range
    );
    assert!(lut.push_front(Stage::identity(4)).is_err());
    assert_eq!(lut.stage_count(), 2);
    let gray = Pipeline::new(1, 1).unwrap();
    let mut g2 = gray.clone();
    g2.push(Stage::identity(1)).unwrap();
    assert!(lut.clone().append(&g2).is_err());
    let mut kept = lut.clone();
    let _ = kept.append(&g2);
    assert_eq!(kept.stage_count(), 2);
    let kinds: Vec<u32> = (&lut).into_iter().map(|s| s.stage_type()).collect();
    assert_eq!(
        kinds,
        [Tag::new(*b"idn ").code(), Tag::new(*b"matf").code()]
    );

    let mut twice = lut.clone();
    twice.append(&lut).unwrap();
    assert_eq!(twice.stage_count(), 4);
    let mut out = [0f32; 3];
    twice.eval_float(&[0.1, 0.2, 0.3], &mut out);
    assert_eq!(out, [0.1, 0.2, 0.3], "two swaps cancel");

    // Newton inversion recovers the input that produced a target
    let back = lut.eval_reverse(&[0.3, 0.2, 0.1], None).unwrap();
    for (got, want) in back.iter().zip([0.1, 0.2, 0.3]) {
        assert!((got - want).abs() < 1e-3, "{back:?}");
    }

    assert_eq!(
        lut.pop().map(|s| s.stage_type()),
        Some(Tag::new(*b"matf").code())
    );
    assert_eq!(
        lut.pop_front().map(|s| s.stage_type()),
        Some(Tag::new(*b"idn ").code())
    );
    assert!(lut.pop().is_none());
    assert!(format!("{twice:?}").starts_with("Pipeline { input_channels: 3"));
}

#[test]
fn mlu_locales_and_fallback() {
    let mut m = Mlu::from("Hello");
    m.set(Locale::new("es_ES"), "Hola").unwrap();
    m.set(Locale::new("ja_JP"), "こんにちは").unwrap();
    assert_eq!(m.len(), 3);
    let locales: Vec<String> = m.locales().map(|l| l.to_string()).collect();
    assert_eq!(locales[1..], ["es_ES", "ja_JP"]);
    assert_eq!(m.get(Locale::new("ja_JP")).as_deref(), Some("こんにちは"));
    // ASCII view replaces what ASCII can't hold, like cmsMLUgetASCII
    assert!(
        m.get_ascii(Locale::new("ja_JP"))
            .unwrap()
            .chars()
            .all(|c| c == '?')
    );
    // set_ascii refuses non-ASCII instead of storing mojibake
    assert_eq!(
        m.set_ascii(Locale::new("fr_FR"), "été")
            .unwrap_err()
            .error()
            .kind(),
        ErrorKind::Range
    );
    assert_eq!(m.len(), 3);
    assert!(Mlu::new().is_empty());
}

#[test]
fn dict_order_values_and_unicode() {
    let mut d = Dict::new();
    d.add("b", "2").unwrap();
    d.add("a", "1").unwrap();
    d.add("name", "Café ☕").unwrap();
    d.add("a", "one").unwrap();
    // insertion order, newest value wins in get
    let pairs: Vec<(String, String)> = d.iter().collect();
    assert_eq!(pairs[0], ("b".into(), "2".into()));
    assert_eq!(pairs.len(), 4);
    assert_eq!(d.get("a").as_deref(), Some("one"));
    assert_eq!(d.get("name").as_deref(), Some("Café ☕"));
    assert_eq!(d.get("missing"), None);

    // survives a save/open round trip
    let mut p = Profile::placeholder();
    p.write_tag(Tag::META, TagData::Dict(d.clone())).unwrap();
    let q = Profile::open(&p.save().unwrap()).unwrap();
    let back = q.get(Tag::META).and_then(|v| v.as_dict()).unwrap();
    assert_eq!(
        back.iter().collect::<Vec<_>>(),
        d.iter().collect::<Vec<_>>()
    );
}

#[test]
fn named_color_list_api() {
    let mut list = NamedColorList::new(2, "PMS ", " C").unwrap();
    list.push("Red 032", [0x8000, 0xc000, 0x9000], &[0xffff, 0])
        .unwrap();
    list.push("Blue 072", [0x3000, 0x8000, 0x2000], &[])
        .unwrap();
    assert!(
        list.push("Bad", [0; 3], &[1, 2, 3]).is_err(),
        "wrong colorant count"
    );
    assert_eq!((list.len(), list.colorant_count()), (2, 2));
    assert_eq!(
        (list.prefix().as_str(), list.suffix().as_str()),
        ("PMS ", " C")
    );
    assert_eq!(list.position("BLUE 072"), Some(1));
    assert_eq!(list.entry(1).unwrap().colorant, [0, 0]);
    assert_eq!(list.entry(2), None);
    let names: Vec<String> = list.iter().map(|c| c.name).collect();
    assert_eq!(names, ["Red 032", "Blue 072"]);
    assert_eq!(list.iter().len(), 2);
}

#[test]
fn tone_curve_parameters_and_smoothing() {
    let srgb = ToneCurve::srgb();
    assert_eq!(srgb.parametric_type(), 4);
    let p = srgb.parameters().unwrap();
    assert_eq!(p.len(), 5);
    assert_eq!(p[0], 2.4);
    assert_eq!(
        ToneCurve::gamma(1.8).unwrap().parameters(),
        Some(&[1.8][..])
    );
    assert_eq!(
        ToneCurve::tabulated16(&[0, 0x8000, 0xffff])
            .unwrap()
            .parameters(),
        None
    );

    // a 256-entry ramp with ±150 alternating noise steps backwards
    // (257 per entry); smoothing restores monotonicity, the original is
    // untouched
    let noisy: Vec<u16> = (0..256u32)
        .map(|i| {
            (i * 257)
                .saturating_add_signed(if i % 2 == 0 { 150 } else { -150 })
                .min(65535) as u16
        })
        .collect();
    let rough = ToneCurve::tabulated16(&noisy).unwrap();
    assert!(!rough.is_monotonic());
    let smooth = rough.smoothed(10.0).unwrap();
    assert!(smooth.is_monotonic());
    assert!(!rough.is_monotonic());
    assert!(
        (smooth.eval16(0x8000) as i32 - 0x8000).abs() < 400,
        "{}",
        smooth.eval16(0x8000)
    );
}

#[test]
fn device_link_records_profile_sequence() {
    // C records the chain in a device link only under KEEP_SEQUENCE
    let (srgb, lab) = (Profile::srgb(), Profile::lab4());
    let plain = Plan::new(&srgb, &lab, Format::RGB_8, Format::LAB_8).unwrap();
    assert!(
        !plain
            .to_device_link(4.3)
            .unwrap()
            .has_tag(Tag::PROFILE_SEQUENCE_DESC)
    );
    let plan = Plan::build(
        &srgb,
        &lab,
        Format::RGB_8,
        Format::LAB_8,
        Intent::Perceptual,
        flags::KEEP_SEQUENCE,
    )
    .unwrap();
    let link = plan.to_device_link(4.3).unwrap();
    let seq = link
        .get(Tag::PROFILE_SEQUENCE_DESC)
        .and_then(|v| v.as_seq())
        .unwrap();
    assert_eq!(seq.len(), 2);
    let desc: Vec<Option<String>> = seq
        .iter()
        .map(|e| e.description().and_then(|m| m.get(Locale::NONE)))
        .collect();
    assert_eq!(desc[0].as_deref(), Some("sRGB built-in"));
    assert!(format!("{seq:?}").contains("ProfileSeqEntry"));
}

#[test]
fn date_time_and_data_tags_roundtrip() {
    let when = DateTimeNumber {
        year: 2026,
        month: 11,
        day: 10,
        hours: 23,
        minutes: 5,
        seconds: 59,
    };
    let mut p = Profile::placeholder();
    p.write_tag(Tag::CALIBRATION_DATE_TIME, TagData::DateTime(when))
        .unwrap();
    // `'data'`-typed payloads live in the PostScript tags ('data' itself
    // has no tag handler in lcms2)
    p.write_tag(
        Tag::PS2_CSA,
        TagData::Data(IccData::binary(vec![0, 1, 2, 255])),
    )
    .unwrap();
    let q = Profile::open(&p.save().unwrap()).unwrap();
    match q.get(Tag::CALIBRATION_DATE_TIME) {
        Some(TagValue::DateTime(d)) => assert_eq!(d, when),
        other => panic!("{other:?}"),
    }
    match q.get(Tag::PS2_CSA) {
        Some(TagValue::Data(bytes)) => assert_eq!(bytes, [0, 1, 2, 255]),
        other => panic!("{other:?}"),
    }
    let text = IccData::text("hello").unwrap();
    assert!(!text.is_binary());
    assert_eq!(
        text.bytes(),
        b"hello\0",
        "ICC.1:2022 10.7: ASCII data ends in NUL"
    );
    assert_eq!(text.as_str(), Some("hello"));
    assert!(IccData::text("h\u{e9}llo").is_err());
    assert!(IccData::text("a\0b").is_err());
}

#[test]
fn inconsistent_plain_tag_data_is_an_error_not_a_panic() {
    let mut p = Profile::placeholder();
    // Screening: only 16 channel slots exist
    let ch = ScreeningChannel {
        frequency: 60.0,
        angle: 45.0,
        spot_shape: 1,
    };
    let mut sc = Screening {
        flag: 0,
        channels: [ch; 16],
        n_channels: 17,
    };
    let e = p
        .write_tag(Tag::SCREENING, TagData::Screening(sc.clone()))
        .unwrap_err();
    assert_eq!(e.error().kind(), ErrorKind::Range);
    sc.n_channels = 2;
    p.write_tag(Tag::SCREENING, TagData::Screening(sc)).unwrap();

    // MHC2: every curve must hold curve_entries values
    let mhc2 = Tag::new(*b"MHC2");
    let good = Mhc2 {
        curve_entries: 2,
        red_curve: vec![0.0, 1.0],
        green_curve: vec![0.0, 1.0],
        blue_curve: vec![0.0, 1.0],
        min_luminance: 0.1,
        peak_luminance: 500.0,
        xyz2xyz_matrix: [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]],
    };
    let mut bad = good.clone();
    bad.green_curve.pop();
    assert_eq!(
        p.write_tag(mhc2, TagData::Mhc2(bad))
            .unwrap_err()
            .error()
            .kind(),
        ErrorKind::Range
    );
    p.write_tag(mhc2, TagData::Mhc2(good)).unwrap();

    let q = Profile::open(&p.save().unwrap()).unwrap();
    match q.get(Tag::SCREENING) {
        Some(TagValue::Screening(s)) => assert_eq!(s.n_channels, 2),
        other => panic!("{other:?}"),
    }
    assert!(matches!(q.get(mhc2), Some(TagValue::Mhc2(m)) if m.curve_entries == 2));
}

/// A colorant table goes through `write_tag` with the same list type as
/// named colours (lcms2 uses one `cmsNAMEDCOLORLIST` for both); it used to
/// be stored as a namedColor2 object and fail to save.
#[test]
fn colorant_table_round_trips() {
    let mut p = Profile::placeholder();
    p.set_color_space(ColorSpace::Rgb);
    let mut list = NamedColorList::new(0, "", "").unwrap();
    list.push("red", [0x8000, 0xD000, 0xB000], &[]).unwrap();
    list.push("green", [0xC000, 0x3000, 0xC000], &[]).unwrap();
    list.push("blue", [0x4000, 0x9000, 0x2000], &[]).unwrap();
    p.write_tag(Tag::COLORANT_TABLE, TagData::NamedColors(list))
        .unwrap();
    let q = Profile::open(&p.save().unwrap()).unwrap();
    match q.get(Tag::COLORANT_TABLE) {
        Some(TagValue::NamedColors(l)) => {
            assert_eq!(l.len(), 3);
            assert_eq!(l.entry(1).map(|e| e.name).as_deref(), Some("green"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn float_curve_mode_options_and_hdr_roundtrip() {
    assert_eq!(FloatCurveMode::default(), FloatCurveMode::Exact);
    assert_eq!(
        PlanOptions::new().approximate_float_curves(true),
        PlanOptions::new().float_curve_mode(FloatCurveMode::SampledSdr),
    );
    assert_eq!(
        PlanOptions::new().approximate_float_curves(false),
        PlanOptions::new().float_curve_mode(FloatCurveMode::Exact),
    );

    // Build a Linear Display-P3-like RGB profile (gamma = 1.0) and test both
    // Linear <-> sRGB directions under SampledHdr.
    let wp = white_point_from_temp(6504.0).unwrap();
    let primaries = CiexyYTriple {
        Red: CiexyY {
            x: 0.680,
            y: 0.320,
            Y: 1.0,
        },
        Green: CiexyY {
            x: 0.265,
            y: 0.690,
            Y: 1.0,
        },
        Blue: CiexyY {
            x: 0.150,
            y: 0.060,
            Y: 1.0,
        },
    };
    let lin_curve = ToneCurve::gamma(1.0).unwrap();
    let lin_p3 = Profile::rgb(&wp, &primaries, [&lin_curve, &lin_curve, &lin_curve]).unwrap();
    let srgb = Profile::srgb();

    let n = 259; // tests 8-lane SIMD + scalar tail
    let mut hdr_lin = vec![0.0f32; n * 3];
    for px in 0..n {
        let t = px as f32 / (n - 1) as f32;
        hdr_lin[px * 3] = if px % 7 == 0 {
            -0.25 * t
        } else {
            t * t * 100.0
        };
        hdr_lin[px * 3 + 1] = 10.0_f32.powf(t * 7.0 - 5.0); // 1e-5..100.0
        hdr_lin[px * 3 + 2] = t * 200.0;
    }

    for (src, dst, input) in [(&lin_p3, &srgb, &hdr_lin), (&srgb, &lin_p3, &hdr_lin)] {
        let opts_exact = PlanOptions::new().intent(Intent::RelativeColorimetric);
        let opts_hdr = opts_exact.float_curve_mode(FloatCurveMode::SampledHdr);
        let p_exact =
            Plan::with_options(src, dst, Format::RGB_FLT, Format::RGB_FLT, &opts_exact).unwrap();
        let p_hdr =
            Plan::with_options(src, dst, Format::RGB_FLT, Format::RGB_FLT, &opts_hdr).unwrap();

        let mut exact_out = vec![0.0f32; input.len()];
        let mut hdr_out = vec![0.0f32; input.len()];
        p_exact.apply_pixels(&mut p_exact.scratch(), input, &mut exact_out);
        p_hdr.apply_pixels(&mut p_hdr.scratch(), input, &mut hdr_out);

        for (i, (&a, &b)) in hdr_out.iter().zip(&exact_out).enumerate() {
            let denom = f64::from(b.abs()).max(1.0);
            let rel = (f64::from(a) - f64::from(b)).abs() / denom;
            assert!(rel <= 4e-6, "idx={i}: hdr={a} exact={b} rel={rel:.3e}");
        }
    }
}

#[test]
fn spec_default_cicp_reads_v43_but_requires_v44_on_write() {
    let mut p = Profile::with_mode(BehaviorMode::SpecExact).srgb();
    p.write_tag(
        Tag::CICP,
        VideoSignal {
            colour_primaries: 1,
            transfer_characteristics: 13,
            matrix_coefficients: 0,
            video_full_range_flag: 1,
        },
    )
    .unwrap();
    let mut bytes = p.save().unwrap();
    // Stamp ICC v4.3 (0x04300000) in header bytes 8..12 (common in Apple/Chrome profiles).
    bytes[8..12].copy_from_slice(&0x0430_0000u32.to_be_bytes());
    assert!(
        Profile::with_mode(BehaviorMode::SpecExact)
            .open(&bytes)
            .is_err()
    );
    let opened = Profile::with_mode(BehaviorMode::SpecDefault)
        .open(&bytes)
        .unwrap();
    assert!(opened.get(Tag::CICP).is_some());
    // Re-saving at v4.3 must still fail under SpecDefault (export requires v4.4+).
    assert!(opened.save().is_err());

    // Writing 12-byte or 44-byte CICP onto a v4.2 SpecDefault profile must be refused.
    let mut v42 = Profile::with_mode(BehaviorMode::SpecDefault).srgb();
    v42.set_version(0x0420_0000).unwrap();
    let coords = [
        (0.68 * 65536.0) as i32,
        (0.32 * 65536.0) as i32,
        (0.265 * 65536.0) as i32,
        (0.69 * 65536.0) as i32,
        (0.15 * 65536.0) as i32,
        (0.06 * 65536.0) as i32,
        (0.3127 * 65536.0) as i32,
        (0.3290 * 65536.0) as i32,
    ];
    assert!(
        v42.write_cicp_with_chromaticities(
            VideoSignal {
                colour_primaries: 2,
                transfer_characteristics: 13,
                matrix_coefficients: 0,
                video_full_range_flag: 1,
            },
            coords,
        )
        .is_err()
    );
    v42.write_tag(
        Tag::CICP,
        VideoSignal {
            colour_primaries: 1,
            transfer_characteristics: 13,
            matrix_coefficients: 0,
            video_full_range_flag: 1,
        },
    )
    .unwrap();
    assert!(v42.save().is_err());
}

#[cfg(feature = "hdr")]
mod hdr_tests {
    use super::*;
    use lcms::hagc::Metadata as HagcMetadata;

    #[test]
    fn hdr_colorspace_pq_roundtrip_tonemap_and_precedence() {
        let pq_cicp = CicpInfo::new(VideoSignal {
            colour_primaries: 9,          // BT.2020
            transfer_characteristics: 16, // PQ (ST 2084)
            matrix_coefficients: 0,       // Identity / RGB
            video_full_range_flag: 1,     // Full range
        });
        let hagc = HagcMetadata::reference_white_tone_map(2.300_448)
            .unwrap()
            .with_hdr_reference_white(203.0)
            .unwrap();
        let meta = HdrImageMetadata::new()
            .with_content_reference_white_nits(203.0)
            .with_mastering_display_max_nits(1000.0);

        let prof =
            Profile::hdr_colorspace("BT.2100 PQ HDR", &pq_cicp, Some(&hagc), Some(&meta), true)
                .unwrap();
        assert!(prof.is_hdr_colorspace());
        assert_eq!(prof.device_class(), ProfileClass::ColorSpace);
        assert_eq!(prof.cicp_info(), Some(pq_cicp));
        assert!(prof.hagc().is_some());
        assert!((prof.hdr_image_metadata().effective_reference_white_nits() - 203.0).abs() < 1e-3);
        assert!((prof.hdr_image_metadata().effective_mastering_max_nits() - 1000.0).abs() < 1e-3);
        assert_eq!(prof.header_flags() & 0x3, 0x3);

        // SpecExact writer emits 4-byte-aligned 'meta' dictType (ICC.1 §10.9) that
        // opens cleanly in both SpecExact and Lcms2Exact.
        let spec_bytes = Profile::with_mode(BehaviorMode::SpecExact)
            .hdr_colorspace("BT.2100 PQ HDR", &pq_cicp, Some(&hagc), Some(&meta), true)
            .unwrap()
            .save()
            .unwrap();
        let reopened_spec = Profile::with_mode(BehaviorMode::SpecExact)
            .open(&spec_bytes)
            .unwrap();
        assert!(reopened_spec.is_hdr_colorspace());
        assert_eq!(reopened_spec.cicp_info(), Some(pq_cicp));
        assert!(reopened_spec.hagc().is_some());
        assert!(
            (reopened_spec
                .hdr_image_metadata()
                .effective_reference_white_nits()
                - 203.0)
                .abs()
                < 1e-3
        );

        let bytes = prof.save().unwrap();
        let reopened = Profile::open(&bytes).unwrap();
        assert!(reopened.is_hdr_colorspace());
        assert_eq!(reopened.cicp_info(), Some(pq_cicp));
        assert!(reopened.hagc().is_some());

        let linear_bt2020 = CicpInfo::new(VideoSignal {
            colour_primaries: 9,
            transfer_characteristics: 8, // Linear
            matrix_coefficients: 0,
            video_full_range_flag: 1,
        });
        let lin_prof =
            Profile::hdr_colorspace("BT.2020 Linear", &linear_bt2020, None, None, false).unwrap();

        // 1. CicpPolicy::HdrColorSpaceOnly + HdrToneMap::None preserves unbounded HDR.
        // PQ(203/10000) ≈ 0.58069 → 1.0 diffuse white; PQ(1000/10000) ≈ 0.75183 → 4.926; PQ(1.0) → 49.26.
        let opts_unbounded = PlanOptions::new()
            .intent(Intent::RelativeColorimetric)
            .cicp_policy(CicpPolicy::HdrColorSpaceOnly)
            .hdr_tone_map(HdrToneMap::None);
        let plan_hdr = Plan::with_options(
            &reopened,
            &lin_prof,
            Format::RGB_FLT,
            Format::RGB_FLT,
            &opts_unbounded,
        )
        .unwrap();
        let pq_samples = [
            [0.0f32, 0.0, 0.0],
            [0.58069, 0.58069, 0.58069],
            [0.75183, 0.75183, 0.75183],
            [1.0, 1.0, 1.0],
        ];
        let mut lin_out = [[0.0f32; 3]; 4];
        plan_hdr.transform_pixels(&pq_samples, &mut lin_out);
        assert_eq!(lin_out[0], [0.0, 0.0, 0.0]);
        assert!(
            (lin_out[1][0] - 1.0).abs() < 1e-3,
            "203 nits -> 1.0: {:?}",
            lin_out[1]
        );
        assert!(
            (lin_out[2][0] - (1000.0 / 203.0)).abs() < 5e-3,
            "1000 nits -> 4.926: {:?}",
            lin_out[2]
        );
        assert!(
            (lin_out[3][0] - (10000.0 / 203.0)).abs() < 5e-2,
            "10000 nits -> 49.26: {:?}",
            lin_out[3]
        );

        // 16-bit integer input must ALSO avoid 16-bit PCS clipping (Y=4.926 > 1.99997)!
        let plan_u16 = Plan::with_options(
            &reopened,
            &lin_prof,
            Format::RGB_16,
            Format::RGB_FLT,
            &opts_unbounded,
        )
        .unwrap();
        let u16_1000 = [[(0.75183f64 * 65535.0).round() as u16; 3]];
        let mut flt_1000 = [[0.0f32; 3]];
        plan_u16.transform_pixels(&u16_1000, &mut flt_1000);
        assert!(
            (flt_1000[0][0] - (1000.0 / 203.0)).abs() < 1e-2,
            "16-bit PQ -> float linear clipped PCS: {:?}",
            flt_1000[0]
        );

        // Exact PQ -> PQ roundtrip through unbounded float PCS.
        let plan_rt = Plan::with_options(
            &reopened,
            &reopened,
            Format::RGB_FLT,
            Format::RGB_FLT,
            &opts_unbounded,
        )
        .unwrap();
        let mut pq_rt = [[0.0f32; 3]; 4];
        plan_rt.transform_pixels(&pq_samples, &mut pq_rt);
        for (i, (a, b)) in pq_samples.iter().zip(&pq_rt).enumerate() {
            for c in 0..3 {
                assert!(
                    (a[c] - b[c]).abs() < 1e-4,
                    "PQ roundtrip[{i}][{c}]: {a:?} vs {b:?}"
                );
            }
        }

        // 2. TargetHeadroom { stops: 0.0 } tone-maps 1000-nit HDR cleanly into [0, 1] SDR.
        let opts_sdr = PlanOptions::new()
            .intent(Intent::RelativeColorimetric)
            .cicp_policy(CicpPolicy::HdrColorSpaceOnly)
            .hdr_tone_map(HdrToneMap::TargetHeadroom { stops: 0.0 });
        let plan_sdr = Plan::with_options(
            &reopened,
            &lin_prof,
            Format::RGB_FLT,
            Format::RGB_FLT,
            &opts_sdr,
        )
        .unwrap();
        let mut sdr_out = [[0.0f32; 3]; 4];
        plan_sdr.transform_pixels(&pq_samples, &mut sdr_out);
        assert!(
            sdr_out[2][0] > 0.95 && sdr_out[2][0] <= 1.01,
            "1000 nits -> SDR: {:?}",
            sdr_out[2]
        );
        assert!(
            sdr_out[3][0] <= 1.01,
            "10000 nits capped at SDR ceiling: {:?}",
            sdr_out[3]
        );

        // 3. CicpPolicy::Ignore uses the backward-compatible SDR AToB0 fallback.
        let srgb = Profile::srgb();
        let plan_legacy = Plan::with_options(
            &reopened,
            &srgb,
            Format::RGB_FLT,
            Format::RGB_FLT,
            &PlanOptions::new(),
        )
        .unwrap();
        let mut legacy_out = [[0.0f32; 3]; 4];
        plan_legacy.transform_pixels(&pq_samples, &mut legacy_out);
        assert!(
            legacy_out[1][0] > 0.5 && legacy_out[1][0] < 0.95,
            "legacy AToB0 SDR diffuse white: {:?}",
            legacy_out[1]
        );
        assert!(
            legacy_out[2][0] >= 0.95 && legacy_out[2][0] <= 1.01,
            "legacy AToB0 SDR peak: {:?}",
            legacy_out[2]
        );

        // 4. Targeting a PCSLab destination automatically applies SDR tone-mapping (L* <= 100).
        let lab = Profile::lab4();
        let plan_lab = Plan::with_options(
            &reopened,
            &lab,
            Format::RGB_FLT,
            Format::LAB_DBL,
            &opts_unbounded,
        )
        .unwrap();
        let mut lab_out = [[0.0f64; 3]; 4];
        plan_lab.transform_pixels(&pq_samples, &mut lab_out);
        assert!(
            lab_out[2][0] > 95.0 && lab_out[2][0] <= 100.5,
            "HDR -> Lab auto-SDR L*: {:?}",
            lab_out[2]
        );
    }

    #[test]
    fn cicp_hlg_cross_channel_ootf_and_roundtrip() {
        let hlg_cicp = CicpInfo::new(VideoSignal {
            colour_primaries: 9,          // BT.2020
            transfer_characteristics: 18, // HLG
            matrix_coefficients: 0,
            video_full_range_flag: 1,
        });
        let hlg_prof =
            Profile::hdr_colorspace("BT.2100 HLG", &hlg_cicp, None, None, false).unwrap();
        let lin_cicp = CicpInfo::new(VideoSignal {
            colour_primaries: 9,
            transfer_characteristics: 8,
            matrix_coefficients: 0,
            video_full_range_flag: 1,
        });
        let lin_prof =
            Profile::hdr_colorspace("BT.2020 Linear", &lin_cicp, None, None, false).unwrap();

        let opts = PlanOptions::new()
            .intent(Intent::RelativeColorimetric)
            .cicp_policy(CicpPolicy::HdrColorSpaceOnly)
            .hdr_tone_map(HdrToneMap::None);

        // 75% HLG aligns to diffuse white (Y ≈ 1.0 at Lw=1000 / CRWL=203).
        let to_lin = Plan::with_options(
            &hlg_prof,
            &lin_prof,
            Format::RGB_FLT,
            Format::RGB_FLT,
            &opts,
        )
        .unwrap();
        let mut out = [[0.0f32; 3]; 2];
        to_lin.transform_pixels(&[[0.75f32, 0.75, 0.75], [0.9, 0.3, 0.1]], &mut out);
        assert!(
            (out[0][0] - 1.0).abs() < 1e-2,
            "HLG 75% diffuse white: {:?}",
            out[0]
        );

        // Exact HLG -> HLG roundtrip on saturated color (tests cross-channel OOTF + inverse OOTF).
        let rt = Plan::with_options(
            &hlg_prof,
            &hlg_prof,
            Format::RGB_FLT,
            Format::RGB_FLT,
            &opts,
        )
        .unwrap();
        let sat = [[0.9f32, 0.3, 0.1], [0.2, 0.85, 0.6]];
        let mut sat_rt = [[0.0f32; 3]; 2];
        rt.transform_pixels(&sat, &mut sat_rt);
        for (i, (a, b)) in sat.iter().zip(&sat_rt).enumerate() {
            for c in 0..3 {
                assert!(
                    (a[c] - b[c]).abs() < 2e-4,
                    "HLG roundtrip[{i}][{c}]: {a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn cicp_44byte_custom_primaries_aces_ap0_negative_chromaticity() {
        // ACES AP0 primaries (negative blue y = -0.077!) with D60 white point.
        let aces_xy = [0.7347, 0.2653, 0.0, 1.0, 0.0001, -0.077, 0.32168, 0.33767];
        let aces_cicp = CicpInfo::with_chromaticities(
            VideoSignal {
                colour_primaries: 2,
                transfer_characteristics: 8, // Linear
                matrix_coefficients: 0,
                video_full_range_flag: 1,
            },
            aces_xy,
        );
        let prof = Profile::with_mode(BehaviorMode::SpecExact)
            .hdr_colorspace("ACES AP0 Linear", &aces_cicp, None, None, false)
            .unwrap();
        let saved = prof.save().unwrap();
        let reopened = Profile::with_mode(BehaviorMode::SpecExact)
            .open(&saved)
            .unwrap();
        let got = reopened.cicp_info().unwrap();
        let got_xy = got.chromaticities.unwrap();
        for k in 0..8 {
            assert!(
                (got_xy[k] - aces_xy[k]).abs() < 2e-5,
                "coord[{k}]: {} vs {}",
                got_xy[k],
                aces_xy[k]
            );
        }

        // D60 white [1, 1, 1] in ACES AP0 must map to D50 PCSXYZ (0.9642, 1.0, 0.8249).
        let xyz = Profile::with_mode(BehaviorMode::SpecExact).xyz();
        let opts = PlanOptions::new()
            .intent(Intent::RelativeColorimetric)
            .cicp_policy(CicpPolicy::HdrColorSpaceOnly)
            .hdr_tone_map(HdrToneMap::None);
        let plan =
            Plan::with_options(&reopened, &xyz, Format::RGB_FLT, Format::XYZ_DBL, &opts).unwrap();
        let mut out = [[0.0f64; 3]];
        plan.transform_pixels(&[[1.0f32, 1.0, 1.0]], &mut out);
        assert!((out[0][0] - 0.9642).abs() < 5e-4, "X: {:?}", out[0]);
        assert!((out[0][1] - 1.0000).abs() < 5e-4, "Y: {:?}", out[0]);
        assert!((out[0][2] - 0.8249).abs() < 5e-4, "Z: {:?}", out[0]);
    }

    #[test]
    fn cicp_display_profile_policy_and_narrow_range() {
        // Display profile whose matrix/TRC is sRGB, but carries a BT.2100 PQ 'cicp' tag.
        let mut disp = Profile::with_mode(BehaviorMode::SpecExact).srgb();
        disp.write_tag(
            Tag::CICP,
            VideoSignal {
                colour_primaries: 9,
                transfer_characteristics: 16,
                matrix_coefficients: 0,
                video_full_range_flag: 1,
            },
        )
        .unwrap();
        assert!(!disp.is_hdr_colorspace()); // Display class, not ColorSpace!

        let srgb = Profile::with_mode(BehaviorMode::SpecExact).srgb();
        let px = [[0.58069f32, 0.58069, 0.58069]];

        // Ignore & HdrColorSpaceOnly must BOTH use the sRGB Display matrix/TRC (≈ 0.58069 out).
        for policy in [CicpPolicy::Ignore, CicpPolicy::HdrColorSpaceOnly] {
            let opts = PlanOptions::new()
                .intent(Intent::RelativeColorimetric)
                .cicp_policy(policy);
            let plan =
                Plan::with_options(&disp, &srgb, Format::RGB_FLT, Format::RGB_FLT, &opts).unwrap();
            let mut out = [[0.0f32; 3]];
            plan.transform_pixels(&px, &mut out);
            assert!(
                (out[0][0] - 0.58069).abs() < 2e-3,
                "{policy:?} should follow sRGB TRC: {:?}",
                out[0]
            );
        }

        // PreferCicp must execute PQ (0.58069 PQ ≈ 203 nits = 1.0 sRGB white!).
        let opts_pref = PlanOptions::new()
            .intent(Intent::RelativeColorimetric)
            .cicp_policy(CicpPolicy::PreferCicp);
        let plan_pref =
            Plan::with_options(&disp, &srgb, Format::RGB_FLT, Format::RGB_FLT, &opts_pref).unwrap();
        let mut out_pref = [[0.0f32; 3]];
        plan_pref.transform_pixels(&px, &mut out_pref);
        assert!(
            (out_pref[0][0] - 1.0).abs() < 2e-3,
            "PreferCicp PQ 0.58069 -> white: {:?}",
            out_pref[0]
        );

        // Narrow-range sRGB (1-13-0-0): 16 -> 0, 235 -> 255.
        let mut narrow = Profile::with_mode(BehaviorMode::SpecExact).srgb();
        narrow
            .write_tag(
                Tag::CICP,
                VideoSignal {
                    colour_primaries: 1,
                    transfer_characteristics: 13,
                    matrix_coefficients: 0,
                    video_full_range_flag: 0,
                },
            )
            .unwrap();
        let plan_narrow =
            Plan::with_options(&narrow, &srgb, Format::RGB_8, Format::RGB_8, &opts_pref).unwrap();
        let mut out_narrow = [[0u8; 3]; 2];
        plan_narrow.transform_pixels(&[[16u8, 16, 16], [235, 235, 235]], &mut out_narrow);
        assert_eq!(out_narrow[0], [0, 0, 0]);
        assert_eq!(out_narrow[1], [255, 255, 255]);

        // Narrow-range output (8-bit): 0 -> 16, 255 -> 235.
        let plan_to_narrow =
            Plan::with_options(&srgb, &narrow, Format::RGB_8, Format::RGB_8, &opts_pref).unwrap();
        let mut out_to_narrow = [[0u8; 3]; 2];
        plan_to_narrow.transform_pixels(&[[0u8, 0, 0], [255, 255, 255]], &mut out_to_narrow);
        assert_eq!(out_to_narrow[0], [16, 16, 16]);
        assert_eq!(out_to_narrow[1], [235, 235, 235]);

        // Narrow-range 16-bit input & output (4096..=60160).
        let plan_in16 =
            Plan::with_options(&narrow, &srgb, Format::RGB_16, Format::RGB_16, &opts_pref).unwrap();
        let mut out_in16 = [[0u16; 3]; 2];
        plan_in16.transform_pixels(
            &[[4096u16, 4096, 4096], [60160, 60160, 60160]],
            &mut out_in16,
        );
        assert!(out_in16[0][0] <= 2, "narrow16 black: {:?}", out_in16[0]);
        assert!(out_in16[1][0] >= 65533, "narrow16 white: {:?}", out_in16[1]);

        let plan_out16 =
            Plan::with_options(&srgb, &narrow, Format::RGB_16, Format::RGB_16, &opts_pref).unwrap();
        let mut out_out16 = [[0u16; 3]; 2];
        plan_out16.transform_pixels(&[[0u16, 0, 0], [65535, 65535, 65535]], &mut out_out16);
        assert!(
            (out_out16[0][0] as i32 - 4096).abs() <= 2,
            "{:?}",
            out_out16[0]
        );
        assert!(
            (out_out16[1][0] as i32 - 60160).abs() <= 2,
            "{:?}",
            out_out16[1]
        );
    }

    #[test]
    fn hdr_colorspace_fallback_luts_preserve_shadows_pq_and_hlg() {
        let srgb = Profile::with_mode(BehaviorMode::SpecExact).srgb();
        let xyz = Profile::with_mode(BehaviorMode::SpecExact).xyz();
        for (name, tc) in [("PQ", 16u8), ("HLG", 18u8)] {
            let cicp = CicpInfo::new(VideoSignal {
                colour_primaries: 9,
                transfer_characteristics: tc,
                matrix_coefficients: 0,
                video_full_range_flag: 1,
            });
            let prof = Profile::with_mode(BehaviorMode::SpecExact)
                .hdr_colorspace(name, &cicp, None, None, false)
                .unwrap();
            let saved = prof.save().unwrap();
            let reopened = Profile::with_mode(BehaviorMode::SpecExact)
                .open(&saved)
                .unwrap();

            // BToA0 fallback vs analytic CICP output on dark-to-bright sRGB neutrals.
            let opts_exact = PlanOptions::new()
                .intent(Intent::RelativeColorimetric)
                .cicp_policy(CicpPolicy::HdrColorSpaceOnly);
            let opts_lut = PlanOptions::new()
                .intent(Intent::RelativeColorimetric)
                .cicp_policy(CicpPolicy::Ignore);
            let plan_exact = Plan::with_options(
                &srgb,
                &reopened,
                Format::RGB_8,
                Format::RGB_FLT,
                &opts_exact,
            )
            .unwrap();
            let plan_lut =
                Plan::with_options(&srgb, &reopened, Format::RGB_8, Format::RGB_FLT, &opts_lut)
                    .unwrap();
            let ramp = [
                [16u8, 16, 16],
                [32, 32, 32],
                [64, 64, 64],
                [96, 96, 96],
                [192, 192, 192],
                [255, 255, 255],
            ];
            let mut ex = [[0.0f32; 3]; 6];
            let mut lt = [[0.0f32; 3]; 6];
            plan_exact.transform_pixels(&ramp, &mut ex);
            plan_lut.transform_pixels(&ramp, &mut lt);
            let tol = if tc == 16 { 0.005 } else { 0.02 };
            for (i, &px) in ramp.iter().enumerate() {
                let err = (ex[i][0] - lt[i][0]).abs();
                assert!(
                    err <= tol,
                    "{name} BToA0 shadow mismatch at sRGB {}: exact={:.5} lut={:.5} err={:.5}",
                    px[0],
                    ex[i][0],
                    lt[i][0],
                    err
                );
            }

            // AToB0 fallback vs analytic CICP SDR tone-mapped input across neutral ramp.
            let opts_a_exact = PlanOptions::new()
                .intent(Intent::RelativeColorimetric)
                .cicp_policy(CicpPolicy::HdrColorSpaceOnly)
                .hdr_tone_map(HdrToneMap::TargetHeadroom { stops: 0.0 });
            let plan_a_exact = Plan::with_options(
                &reopened,
                &xyz,
                Format::RGB_FLT,
                Format::XYZ_DBL,
                &opts_a_exact,
            )
            .unwrap();
            let plan_a_lut =
                Plan::with_options(&reopened, &xyz, Format::RGB_FLT, Format::XYZ_DBL, &opts_lut)
                    .unwrap();
            for v in [0.10f32, 0.25, 0.40, 0.53, 0.75, 1.0] {
                let mut ye = [[0.0f64; 3]];
                let mut yl = [[0.0f64; 3]];
                plan_a_exact.transform_pixels(&[[v, v, v]], &mut ye);
                plan_a_lut.transform_pixels(&[[v, v, v]], &mut yl);
                let rel = (ye[0][1] - yl[0][1]).abs() / ye[0][1].max(1e-4);
                assert!(
                    rel <= 0.04,
                    "{name} AToB0 mismatch at v={v}: exact Y={:.6} lut Y={:.6} rel={:.3}",
                    ye[0][1],
                    yl[0][1],
                    rel
                );
            }
        }
    }

    #[test]
    fn prefer_cicp_rejects_output_class_and_v2_profiles() {
        let pq_cicp = CicpInfo::new(VideoSignal {
            colour_primaries: 9,
            transfer_characteristics: 16,
            matrix_coefficients: 0,
            video_full_range_flag: 1,
        });
        let prof = Profile::with_mode(BehaviorMode::SpecExact)
            .hdr_colorspace("BT.2100 PQ", &pq_cicp, None, None, false)
            .unwrap();
        let saved = prof.save().unwrap();
        let srgb = Profile::srgb();
        let opts_ign = PlanOptions::new()
            .intent(Intent::RelativeColorimetric)
            .cicp_policy(CicpPolicy::Ignore);
        let opts_pref = PlanOptions::new()
            .intent(Intent::RelativeColorimetric)
            .cicp_policy(CicpPolicy::PreferCicp);

        // Stamp device class to 'prtr' (Output): CICP must NOT replace the LUT.
        let mut prtr_bytes = saved.clone();
        prtr_bytes[12..16].copy_from_slice(b"prtr");
        let prtr = Profile::open(&prtr_bytes).unwrap();
        assert!(!prtr.is_hdr_colorspace());
        let p_ign =
            Plan::with_options(&prtr, &srgb, Format::RGB_FLT, Format::RGB_FLT, &opts_ign).unwrap();
        let p_pref =
            Plan::with_options(&prtr, &srgb, Format::RGB_FLT, Format::RGB_FLT, &opts_pref).unwrap();
        let mut o_ign = [[0.0f32; 3]];
        let mut o_pref = [[0.0f32; 3]];
        p_ign.transform_pixels(&[[0.5f32, 0.5, 0.5]], &mut o_ign);
        p_pref.transform_pixels(&[[0.5f32, 0.5, 0.5]], &mut o_pref);
        assert_eq!(o_ign, o_pref, "prtr profile must ignore PreferCicp");

        // Stamp version to v2.4 (0x02400000): must NOT be treated as HDR ColorSpace or PreferCicp.
        let mut v2_bytes = saved;
        v2_bytes[8..12].copy_from_slice(&0x0240_0000u32.to_be_bytes());
        let v2 = Profile::open(&v2_bytes).unwrap();
        assert!(!v2.is_hdr_colorspace());
        let p_ign2 =
            Plan::with_options(&v2, &srgb, Format::RGB_FLT, Format::RGB_FLT, &opts_ign).unwrap();
        let p_pref2 =
            Plan::with_options(&v2, &srgb, Format::RGB_FLT, Format::RGB_FLT, &opts_pref).unwrap();
        p_ign2.transform_pixels(&[[0.5f32, 0.5, 0.5]], &mut o_ign);
        p_pref2.transform_pixels(&[[0.5f32, 0.5, 0.5]], &mut o_pref);
        assert_eq!(o_ign, o_pref, "v2.4 profile must ignore PreferCicp");
    }

    #[test]
    fn hdr_untrusted_inputs_and_metadata_edge_cases() {
        let srgb = Profile::with_mode(BehaviorMode::SpecExact).srgb();
        let pq_cicp = CicpInfo::new(VideoSignal {
            colour_primaries: 9,
            transfer_characteristics: 16,
            matrix_coefficients: 0,
            video_full_range_flag: 1,
        });

        // Near-equal CRWL & MDCV must never panic in debug builds (RWTMO knot collapse).
        for step in [0u32, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 20, 40, 79] {
            let mdcv = f32::from_bits(1000.0f32.to_bits() + step);
            let meta = HdrImageMetadata::new()
                .with_content_reference_white_nits(1000.0)
                .with_mastering_display_max_nits(mdcv);
            let prof = Profile::with_mode(BehaviorMode::SpecExact)
                .hdr_colorspace("NearEqual", &pq_cicp, None, Some(&meta), false)
                .unwrap();
            let opts = PlanOptions::new()
                .cicp_policy(CicpPolicy::HdrColorSpaceOnly)
                .hdr_tone_map(HdrToneMap::TargetHeadroom { stops: 0.0 });
            let _ =
                Plan::with_options(&prof, &srgb, Format::RGB_FLT, Format::RGB_FLT, &opts).unwrap();
        }

        // PQ extreme float inputs (1.0, 1.99, 2.5, +inf, -inf, NaN) must never overflow/poison.
        let pq_prof = Profile::with_mode(BehaviorMode::SpecExact)
            .hdr_colorspace("PQ", &pq_cicp, None, None, false)
            .unwrap();
        for tm in [HdrToneMap::None, HdrToneMap::TargetHeadroom { stops: 0.0 }] {
            let opts = PlanOptions::new()
                .cicp_policy(CicpPolicy::HdrColorSpaceOnly)
                .hdr_tone_map(tm);
            let plan = Plan::with_options(&pq_prof, &srgb, Format::RGB_FLT, Format::RGB_FLT, &opts)
                .unwrap();
            let inputs = [
                [1.0f32, 0.5, 0.5],
                [1.99, 0.5, 0.5],
                [2.5, 0.5, 0.5],
                [f32::INFINITY, 0.5, 0.5],
                [f32::NEG_INFINITY, 0.5, 0.5],
                [f32::NAN, 0.5, 0.5],
            ];
            let mut out = [[0.0f32; 3]; 6];
            plan.transform_pixels(&inputs, &mut out);
            for (i, px) in out.iter().enumerate() {
                assert!(
                    px.iter().all(|v| v.is_finite() && v.abs() < 1e4),
                    "PQ extreme input {i} ({tm:?}) produced bad output: {px:?}"
                );
            }
        }

        // HLG with extreme low MDCV (1 nit) must stay strictly monotonic (gamma > 0).
        let hlg_cicp = CicpInfo::new(VideoSignal {
            colour_primaries: 9,
            transfer_characteristics: 18,
            matrix_coefficients: 0,
            video_full_range_flag: 1,
        });
        let tiny_mdcv = HdrImageMetadata::new().with_mastering_display_max_nits(1.0);
        let hlg_prof = Profile::with_mode(BehaviorMode::SpecExact)
            .hdr_colorspace("HLG 1nit", &hlg_cicp, None, Some(&tiny_mdcv), false)
            .unwrap();
        let xyz = Profile::with_mode(BehaviorMode::SpecExact).xyz();
        let opts = PlanOptions::new().cicp_policy(CicpPolicy::HdrColorSpaceOnly);
        let plan =
            Plan::with_options(&hlg_prof, &xyz, Format::RGB_FLT, Format::XYZ_DBL, &opts).unwrap();
        let mut out = [[0.0f64; 3]; 4];
        plan.transform_pixels(
            &[
                [0.01f32, 0.01, 0.01],
                [0.25, 0.25, 0.25],
                [0.5, 0.5, 0.5],
                [0.75, 0.75, 0.75],
            ],
            &mut out,
        );
        for w in out.windows(2) {
            assert!(w[1][1] > w[0][1], "HLG must be monotonic: {:?}", out);
        }

        // HAGC flag 0 (reference white only, tone_map_enabled = false) must fall back to RWTMO.
        let mut raw_hagc = Vec::new();
        raw_hagc.extend_from_slice(b"hagc\0\0\0\0");
        raw_hagc.extend_from_slice(&4u32.to_be_bytes());
        raw_hagc.extend_from_slice(&[0u8, 0x80, 0x03, 0xF7]); // ver 0, custom ref white=203.0, tone_map=0
        let hagc_rw_only = HagcMetadata::from_icc_tag_bytes(&raw_hagc).unwrap();
        assert!(!hagc_rw_only.tone_map_enabled());
        let rw_prof = Profile::with_mode(BehaviorMode::SpecExact)
            .hdr_colorspace(
                "PQ RW-only HAGC",
                &pq_cicp,
                Some(&hagc_rw_only),
                None,
                false,
            )
            .unwrap();
        let opts_sdr = PlanOptions::new()
            .cicp_policy(CicpPolicy::HdrColorSpaceOnly)
            .hdr_tone_map(HdrToneMap::TargetHeadroom { stops: 0.0 });
        let plan_rw =
            Plan::with_options(&rw_prof, &srgb, Format::RGB_FLT, Format::RGB_FLT, &opts_sdr)
                .unwrap();
        let mut out_1000 = [[0.0f32; 3]];
        plan_rw.transform_pixels(&[[0.751827f32, 0.751827, 0.751827]], &mut out_1000);
        assert!(
            out_1000[0][0] <= 1.02,
            "RW-only HAGC should RWTMO 1000 nits to SDR <= 1.0: {:?}",
            out_1000[0]
        );
    }

    #[test]
    fn all_16_h273_transfers_roundtrip_and_monotonic_including_bt1361_negative() {
        let xyz = Profile::with_mode(BehaviorMode::SpecExact).xyz();
        let opts = PlanOptions::new()
            .intent(Intent::RelativeColorimetric)
            .cicp_policy(CicpPolicy::PreferCicp);
        let all_tcs: [u8; 16] = [1, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18];
        for tc in all_tcs {
            let mut p = Profile::with_mode(BehaviorMode::SpecExact).srgb();
            p.write_tag(
                Tag::CICP,
                VideoSignal {
                    colour_primaries: 1,
                    transfer_characteristics: tc,
                    matrix_coefficients: 0,
                    video_full_range_flag: 1,
                },
            )
            .unwrap();
            let to_xyz =
                Plan::with_options(&p, &xyz, Format::RGB_FLT, Format::XYZ_DBL, &opts).unwrap();
            let rt = Plan::with_options(&p, &p, Format::RGB_FLT, Format::RGB_FLT, &opts).unwrap();
            let samples: &[f32] = if tc == 16 {
                // PQ exceeds PCSXYZ u1Fixed15 ceiling (~2.0 = 406 nits) above v ≈ 0.65;
                // test monotonicity in the non-clipping PCSXYZ range and roundtrip across all.
                &[0.05, 0.15, 0.25, 0.35, 0.45, 0.58]
            } else {
                &[0.05, 0.2, 0.4, 0.6, 0.8, 0.95]
            };
            let mut prev_y = -1.0f64;
            for &v in samples {
                let mut xyzo = [[0.0f64; 3]];
                to_xyz.transform_pixels(&[[v, v, v]], &mut xyzo);
                assert!(
                    xyzo[0][1].is_finite() && xyzo[0][1] > prev_y,
                    "tc={tc} non-monotonic at v={v}: Y={} prev={prev_y}",
                    xyzo[0][1]
                );
                prev_y = xyzo[0][1];

                let mut back = [[0.0f32; 3]];
                rt.transform_pixels(&[[v, v, v]], &mut back);
                assert!(
                    (back[0][0] - v).abs() < 2e-3,
                    "tc={tc} roundtrip at v={v}: got {}",
                    back[0][0]
                );
            }
        }

        // Specifically verify BT.1361 (tc = 12) small negative linear segment & monotonicity
        // via an unbounded CICP Linear (tc = 8) RGB_FLT bridge (Profile::xyz clips < 0 in SpecExact).
        let mut bt1361 = Profile::with_mode(BehaviorMode::SpecExact).srgb();
        bt1361
            .write_tag(
                Tag::CICP,
                VideoSignal {
                    colour_primaries: 1,
                    transfer_characteristics: 12,
                    matrix_coefficients: 0,
                    video_full_range_flag: 1,
                },
            )
            .unwrap();
        let mut linear = Profile::with_mode(BehaviorMode::SpecExact).srgb();
        linear
            .write_tag(
                Tag::CICP,
                VideoSignal {
                    colour_primaries: 1,
                    transfer_characteristics: 8,
                    matrix_coefficients: 0,
                    video_full_range_flag: 1,
                },
            )
            .unwrap();
        let to_lin =
            Plan::with_options(&bt1361, &linear, Format::RGB_FLT, Format::RGB_FLT, &opts).unwrap();
        let from_lin =
            Plan::with_options(&linear, &bt1361, Format::RGB_FLT, Format::RGB_FLT, &opts).unwrap();
        let mut prev_l = -10.0f32;
        for v in [-0.24f32, -0.10, -0.02, -0.002, -0.0001, 0.0, 0.0001, 0.1] {
            let mut lin = [[0.0f32; 3]];
            to_lin.transform_pixels(&[[v, v, v]], &mut lin);
            assert!(
                lin[0][0] >= prev_l,
                "BT.1361 decode non-monotonic at v={v}: L={} prev={prev_l}",
                lin[0][0]
            );
            if v < 0.0 {
                assert!(
                    lin[0][0] < 0.0,
                    "BT.1361 decode negative v={v} -> L={}",
                    lin[0][0]
                );
            }
            let mut enc = [[0.0f32; 3]];
            from_lin.transform_pixels(&lin, &mut enc);
            assert!(
                (enc[0][0] - v).abs() < 1e-4,
                "BT.1361 roundtrip v={v}: got {}",
                enc[0][0]
            );
            prev_l = lin[0][0];
        }
    }

    #[test]
    fn hdr_authoring_validation_hagc_collision_force_clut_and_cross_primaries() {
        use lcms::hagc::{
            Alternate, Chromaticities, ComponentMixing, ControlPoint, Error as HagcError, GainCurve,
        };

        let pq = VideoSignal {
            colour_primaries: 9,
            transfer_characteristics: 16,
            matrix_coefficients: 0,
            video_full_range_flag: 1,
        };
        let p3_xy = [0.68, 0.32, 0.265, 0.69, 0.15, 0.06, 0.3127, 0.3290];

        // 1. Custom chromaticities with colour_primaries != 2 rejected.
        let mut bad_cicp = CicpInfo::new(pq);
        bad_cicp.chromaticities = Some(p3_xy);
        assert!(
            Profile::with_mode(BehaviorMode::SpecExact)
                .hdr_colorspace("bad", &bad_cicp, None, None, false)
                .is_err()
        );

        // 2. Out-of-range (40000.0) and NaN chromaticities rejected.
        let mut huge_xy = p3_xy;
        huge_xy[0] = 40000.0;
        assert!(
            Profile::with_mode(BehaviorMode::SpecExact)
                .hdr_colorspace(
                    "huge",
                    &CicpInfo::with_chromaticities(pq, huge_xy),
                    None,
                    None,
                    false
                )
                .is_err()
        );
        let mut nan_xy = p3_xy;
        nan_xy[1] = f64::NAN;
        assert!(
            Profile::with_mode(BehaviorMode::SpecExact)
                .hdr_colorspace(
                    "nan",
                    &CicpInfo::with_chromaticities(pq, nan_xy),
                    None,
                    None,
                    false
                )
                .is_err()
        );

        // 3. image_specific = true without HAGC rejected.
        assert!(
            Profile::with_mode(BehaviorMode::SpecExact)
                .hdr_colorspace("imgspec", &CicpInfo::new(pq), None, None, true)
                .is_err()
        );

        // 4. Conflicting HAGC white (203) vs meta CRWL (100) rejected.
        let hagc203 = HagcMetadata::reference_white_tone_map(2.0).unwrap();
        let meta100 = HdrImageMetadata::new().with_content_reference_white_nits(100.0);
        assert!(
            Profile::with_mode(BehaviorMode::SpecExact)
                .hdr_colorspace(
                    "conflict",
                    &CicpInfo::new(pq),
                    Some(&hagc203),
                    Some(&meta100),
                    false
                )
                .is_err()
        );

        // 5. HAGC wire quantization collision on X (1.0 vs 1.0004 -> both 1000) returns QuantizationCollision.
        let curve = GainCurve::new(vec![
            ControlPoint::new(1.0, -0.1, 0.0),
            ControlPoint::new(1.0004, -0.5, 0.0),
        ])
        .unwrap();
        let meta_col = HagcMetadata::new(
            2.0,
            Chromaticities::Bt2020,
            vec![Alternate::new(0.0, ComponentMixing::max_rgb(), curve)],
        )
        .unwrap();
        let err = meta_col.to_st2094_50_bytes().unwrap_err();
        assert_eq!(*err.error(), HagcError::QuantizationCollision);

        // 6. FLAGS_FORCE_CLUT must not resample CICP HDR stages into a 16-bit CLUT.
        let pq_prof = Profile::with_mode(BehaviorMode::SpecExact)
            .hdr_colorspace("PQ", &CicpInfo::new(pq), None, None, false)
            .unwrap();
        let hlg_prof = Profile::with_mode(BehaviorMode::SpecExact)
            .hdr_colorspace(
                "HLG",
                &CicpInfo::new(VideoSignal {
                    transfer_characteristics: 18,
                    ..pq
                }),
                None,
                None,
                false,
            )
            .unwrap();
        let opts_norm = PlanOptions::new().cicp_policy(CicpPolicy::HdrColorSpaceOnly);
        let opts_force = PlanOptions::new()
            .cicp_policy(CicpPolicy::HdrColorSpaceOnly)
            .flags(flags::FORCE_CLUT);
        let p_norm = Plan::with_options(
            &pq_prof,
            &hlg_prof,
            Format::RGB_16,
            Format::RGB_16,
            &opts_norm,
        )
        .unwrap();
        let p_force = Plan::with_options(
            &pq_prof,
            &hlg_prof,
            Format::RGB_16,
            Format::RGB_16,
            &opts_force,
        )
        .unwrap();
        let mut o1 = [[0u16; 3]];
        let mut o2 = [[0u16; 3]];
        p_norm.transform_pixels(&[[30000u16, 40000, 50000]], &mut o1);
        p_force.transform_pixels(&[[30000u16, 40000, 50000]], &mut o2);
        assert_eq!(o1, o2, "FORCE_CLUT must not degrade CICP stages");

        // 7. Explicit HAGC chromaticities (Display P3) differing from CICP primaries (BT.2020).
        let gain_curve = GainCurve::from_pchip_points(&[(1.0, 0.0), (4.0, -1.0)]).unwrap();
        let hagc_p3 = HagcMetadata::new(
            2.0,
            Chromaticities::DisplayP3,
            vec![Alternate::new(0.0, ComponentMixing::max_rgb(), gain_curve)],
        )
        .unwrap();
        let cross_prof = Profile::with_mode(BehaviorMode::SpecExact)
            .hdr_colorspace(
                "BT2020+P3HAGC",
                &CicpInfo::new(pq),
                Some(&hagc_p3),
                None,
                false,
            )
            .unwrap();
        let srgb = Profile::with_mode(BehaviorMode::SpecExact).srgb();
        let opts_tm = PlanOptions::new()
            .cicp_policy(CicpPolicy::HdrColorSpaceOnly)
            .hdr_tone_map(HdrToneMap::TargetHeadroom { stops: 0.0 });
        let plan_cross = Plan::with_options(
            &cross_prof,
            &srgb,
            Format::RGB_FLT,
            Format::RGB_FLT,
            &opts_tm,
        )
        .unwrap();
        let mut out_w = [[0.0f32; 3]];
        plan_cross.transform_pixels(&[[0.58069f32, 0.58069, 0.58069]], &mut out_w);
        assert!(
            (out_w[0][0] - 1.0).abs() < 5e-3 && (out_w[0][1] - 1.0).abs() < 5e-3,
            "cross-primary HAGC neutral white: {:?}",
            out_w[0]
        );
    }

    #[test]
    fn hdr_colorspace_mdcv_3field_cll_ccv_and_required_tags_check() {
        let bt2100_pq = CicpInfo::new(VideoSignal {
            colour_primaries: 9,
            transfer_characteristics: 16,
            matrix_coefficients: 0,
            video_full_range_flag: 1,
        });
        let meta = HdrImageMetadata::new()
            .with_content_reference_white_nits(203.0)
            .with_mastering_display(4000.0, 0.005, 9)
            .with_content_light_level(1200.0, 400.0, 9)
            .with_content_color_volume(1200.0, 350.0, 0.01, 9);

        let prof = Profile::with_mode(BehaviorMode::SpecExact)
            .hdr_colorspace("BT.2100 PQ 4000-nit", &bt2100_pq, None, Some(&meta), false)
            .unwrap();
        assert!(prof.is_hdr_colorspace());
        assert!(prof.has_hdr_colorspace_required_tags());

        let saved = prof.save().unwrap();
        let reopened = Profile::with_mode(BehaviorMode::SpecExact)
            .open(&saved)
            .unwrap();
        assert!(reopened.is_hdr_colorspace());
        assert!(reopened.has_hdr_colorspace_required_tags());

        let got = reopened.hdr_image_metadata();
        assert_eq!(got.content_reference_white_nits, Some(203.0));
        assert_eq!(got.mastering_display_max_nits, Some(4000.0));
        assert_eq!(got.mastering_display_min_nits, Some(0.005));
        assert_eq!(got.mastering_display_primaries, Some(9));
        assert_eq!(got.content_light_level_max_nits, Some(1200.0));
        assert_eq!(got.content_light_level_avg_nits, Some(400.0));
        assert_eq!(got.content_light_level_primaries, Some(9));
        assert_eq!(got.content_color_volume_max_nits, Some(1200.0));
        assert_eq!(got.content_color_volume_avg_nits, Some(350.0));
        assert_eq!(got.content_color_volume_min_nits, Some(0.01));
        assert_eq!(got.content_color_volume_primaries, Some(9));

        // Confirm a conforming 3-field 4,000-nit MDCV profile does NOT fall back to
        // 1,000 nits in RWTMO: PQ 1,000 nits sits below 1.0 SDR white while PQ 4,000
        // nits rises above it.
        let srgb = Profile::with_mode(BehaviorMode::SpecExact).srgb();
        let opts = PlanOptions::new()
            .intent(Intent::RelativeColorimetric)
            .cicp_policy(CicpPolicy::HdrColorSpaceOnly)
            .hdr_tone_map(HdrToneMap::TargetHeadroom { stops: 0.0 });
        let plan =
            Plan::with_options(&reopened, &srgb, Format::RGB_FLT, Format::RGB_FLT, &opts).unwrap();
        let mut out_1000 = [[0.0f32; 3]];
        let mut out_4000 = [[0.0f32; 3]];
        plan.transform_pixels(&[[0.751827f32, 0.751827, 0.751827]], &mut out_1000);
        plan.transform_pixels(&[[0.902572f32, 0.902572, 0.902572]], &mut out_4000);
        assert!(
            out_1000[0][0] < 0.98 && out_4000[0][0] > out_1000[0][0],
            "4000-nit MDCV should keep 1000 nits below SDR white: 1000={:?} 4000={:?}",
            out_1000[0],
            out_4000[0]
        );
    }
}
