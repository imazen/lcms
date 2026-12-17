//! lcms2-crate test suite, extracted with MIT credit — see `lcms2_crate/mod.rs`.
//! Gate for the `lcms2-api` shim: every test must compile+pass verbatim.
#![cfg(feature = "lcms2-api")]
pub use lcms::lcms2::*; // `crate::Profile` etc. in their tests resolve here
mod lcms2_crate;

// -- Send/Sync audit ---------------------------------------------------------
// The lcms2 crate `unsafe impl`s Send on its foreign-types handles (C's
// thread-safety contract). Our shim is `forbid(unsafe_code)` — the
// auto-traits must prove it themselves. This test is the audit:
// whatever compiles here IS Send+Sync; what's missing is documented.
mod sync_audit {
    use super::*;
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}
    #[test]
    fn shim_types_send_sync() {
        assert_send::<Profile>();
        assert_sync::<Profile>();
        assert_send::<Transform<[u8; 3], [u8; 3]>>();
        assert_sync::<Transform<[u8; 3], [u8; 3]>>();
        assert_send::<ToneCurve>();
        assert_sync::<ToneCurve>();
        assert_send::<MLU>();
        assert_sync::<MLU>();
        assert_send::<NamedColorList>();
        assert_sync::<NamedColorList>();
        assert_send::<Pipeline>();
        assert_sync::<Pipeline>();
        assert_send::<Dict>();
        assert_sync::<Dict>();
        assert_send::<CIECAM02>();
        assert_send::<ThreadContext>();
        assert_sync::<ThreadContext>();
    }
}

// -- shim-specific regressions (not part of the extracted suite) ---------------

/// `PixelFormat::*_DBL` are C's `TYPE_*_DBL` (8-byte doubles), `*_FLT` are
/// `f32` — the shim once encoded `_DBL` as 4-byte floats.
#[test]
fn dbl_and_flt_formats_carry_f64_and_f32() {
    let srgb = Profile::new_srgb();
    let lab = Profile::new_lab4();
    let t: Transform<[u8; 3], [f64; 3]> = Transform::new(
        &srgb,
        PixelFormat::RGB_8,
        &lab,
        PixelFormat::Lab_DBL,
        Intent::Perceptual,
    )
    .unwrap();
    let mut out = [[0f64; 3]; 1];
    t.transform_pixels(&[[255, 255, 255]], &mut out);
    assert!((out[0][0] - 100.0).abs() < 0.01, "white L* = 100: {out:?}");

    let t: Transform<[f32; 3], [f64; 3]> = Transform::new(
        &srgb,
        PixelFormat::RGB_FLT,
        &srgb,
        PixelFormat::RGB_DBL,
        Intent::Perceptual,
    )
    .unwrap();
    let mut out = [[0f64; 3]; 1];
    t.transform_pixels(&[[0.25f32, 0.5, 0.75]], &mut out);
    for (o, i) in out[0].iter().zip([0.25, 0.5, 0.75]) {
        assert!((o - i).abs() < 1e-3, "{out:?}");
    }
}

#[test]
fn v2_profile_description_reads_through_read_tag_and_info() {
    let path = format!(
        "{}/../../../reference/lcms2/testbed/test1.icc",
        env!("CARGO_MANIFEST_DIR")
    );
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("testbed {path}: {e}"));
    let prof = Profile::new_icc(&bytes).unwrap();
    let info = prof
        .info(InfoType::Description, Locale::none())
        .expect("v2 'desc' tag must be readable through Profile::info");
    assert!(!info.is_empty());
    match prof.read_tag(TagSignature::ProfileDescriptionTag) {
        Tag::MLU(mlu) => {
            assert_eq!(mlu.text(Locale::none()).as_deref(), Ok(info.as_str()));
        }
        other => panic!("expected Tag::MLU for v2 desc tag, got {other:?}"),
    }
}

#[test]
fn new_device_link_respects_8bit_flag() {
    let path = format!(
        "{}/../../../reference/lcms2/testbed/test1.icc",
        env!("CARGO_MANIFEST_DIR")
    );
    let cmyk = Profile::new_icc(&std::fs::read(&path).unwrap()).unwrap();
    let srgb = Profile::new_srgb();
    let xf: Transform<[u8; 3], [u8; 4]> = Transform::new(
        &srgb,
        PixelFormat::RGB_8,
        &cmyk,
        PixelFormat::CMYK_8,
        Intent::Perceptual,
    )
    .unwrap();
    let dl16 = Profile::new_device_link(&xf, 4.3, Flags::NONE)
        .unwrap()
        .icc()
        .unwrap();
    let dl8 = Profile::new_device_link(&xf, 4.3, Flags::DEVICELINK_8BITS)
        .unwrap()
        .icc()
        .unwrap();
    assert!(
        dl8.len() < dl16.len(),
        "8-bit devicelink ({} B) should be smaller than 16-bit ({} B)",
        dl8.len(),
        dl16.len()
    );
    let reopened = Profile::new_icc(&dl8).unwrap();
    assert_eq!(reopened.device_class(), ProfileClassSignature::LinkClass);
}

fn srgb_to_bgr<I: Pod, O: Pod>() -> Transform<I, O> {
    let srgb = Profile::new_srgb();
    Transform::new(
        &srgb,
        PixelFormat::RGB_8,
        &srgb,
        PixelFormat::BGR_8,
        Intent::RelativeColorimetric,
    )
    .unwrap()
}

#[test]
fn flat_rgb_bytes_count_pixels_for_separate_and_in_place_buffers() {
    let xf = srgb_to_bgr::<u8, u8>();
    let mut rgb = [13, 20, 30, 43, 55, 67];
    let mut out = [0; 6];
    xf.transform_pixels(&rgb, &mut out);
    assert_eq!(out, [30, 20, 13, 67, 55, 43]);
    xf.transform_in_place(&mut rgb);
    assert_eq!(rgb, out);
    xf.transform_pixels(&[], &mut []);
    xf.transform_in_place(&mut []);
}

#[test]
fn flat_and_typed_slices_use_the_shorter_pixel_count() {
    let mut out = [[0xff; 3]; 2];
    srgb_to_bgr::<u8, [u8; 3]>().transform_pixels(&[2, 4, 6], &mut out);
    assert_eq!(out, [[6, 4, 2], [0xff; 3]]);
    let mut bytes = [0; 3];
    srgb_to_bgr::<[u8; 3], u8>().transform_pixels(&out, &mut bytes);
    assert_eq!(bytes, [2, 4, 6]);
}

#[test]
fn flat_cmyk_to_rgb_counts_input_and_output_independently() {
    let cmyk = Profile::new_icc(include_bytes!("../../../lcms2cmyk.icc")).unwrap();
    let srgb = Profile::new_srgb();
    let convert = Transform::<u8, u8>::new_flags(
        &cmyk,
        PixelFormat::CMYK_8,
        &srgb,
        PixelFormat::RGB_8,
        Intent::RelativeColorimetric,
        Flags::NO_CACHE,
    )
    .unwrap();
    let input = [[0u8, 0, 0, 0], [58, 123, 205, 39]];
    let reference = Transform::<[u8; 4], [u8; 3]>::new_flags(
        &cmyk,
        PixelFormat::CMYK_8,
        &srgb,
        PixelFormat::RGB_8,
        Intent::RelativeColorimetric,
        Flags::NO_CACHE,
    )
    .unwrap();
    let mut expected = [[0; 3]; 2];
    reference.transform_pixels(&input, &mut expected);
    let mut bytes = [0; 6];
    convert.transform_pixels(input.as_flattened(), &mut bytes);
    assert_eq!(bytes, expected.as_flattened());
}

#[test]
#[should_panic(expected = "input")]
fn flat_input_must_have_whole_pixels_even_with_empty_destination() {
    srgb_to_bgr::<u8, u8>().transform_pixels(&[0, 1], &mut []);
}

#[test]
#[should_panic(expected = "output")]
fn flat_output_must_have_whole_pixels_even_with_empty_source() {
    srgb_to_bgr::<u8, u8>().transform_pixels(&[], &mut [0, 1]);
}

#[test]
fn flat_bytes_include_extra_channels_and_sample_width() {
    let srgb = Profile::new_srgb();
    let xf = Transform::<u8, u8>::new_flags(
        &srgb,
        PixelFormat::RGBA_8,
        &srgb,
        PixelFormat::RGB_16,
        Intent::RelativeColorimetric,
        Flags::NO_CACHE,
    )
    .unwrap();
    let mut out = [0; 12];
    xf.transform_pixels(&[12, 34, 56, 77, 78, 90, 123, 42], &mut out);
    assert_eq!(out, [12, 12, 34, 34, 56, 56, 78, 78, 90, 90, 123, 123]);
}

#[test]
fn flat_planar_bytes_use_the_total_sample_width_per_pixel() {
    let srgb = Profile::new_srgb();
    let xf = Transform::<u8, u8>::new(
        &srgb,
        PixelFormat::RGB_8_PLANAR,
        &srgb,
        PixelFormat::RGB_8,
        Intent::RelativeColorimetric,
    )
    .unwrap();
    let mut rgb = [0; 6];
    xf.transform_pixels(&[11, 12, 21, 22, 31, 32], &mut rgb);
    assert_eq!(rgb, [11, 21, 31, 12, 22, 32]);
}
