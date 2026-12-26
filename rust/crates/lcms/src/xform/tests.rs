use super::{Fmt, Layout, PackInfo, Stride, TransformScratch, Worker, xform16_eval_loop};
use crate::api::{Format as F, Intent, Plan, Profile, flags};

#[test]
fn packed_layout_rejects_other_storage_and_encodings() {
    for code in [
        F::RGB_8.planar().code(),
        F::RGBA_8.code() | 1 << 23, // premultiplied
        F::RGB_16.code() | 1 << 11, // swapped words
        F::CMYK_8.code() | 1 << 13, // inverted
        F::RGB_8.code() | 2 << 7,   // multiple extras
        F::RGBA_8.code() | 1 << 24, // dither
        F::LAB_16.code(),
        F::RGB_FLT.code(),
    ] {
        assert!(Layout::new(code).is_none() && Layout::output(code).is_none());
    }
    let srgb = Profile::srgb();
    let null = Plan::build(
        &srgb,
        &srgb,
        F::RGB_8,
        F::RGB_8,
        Intent::Perceptual,
        flags::NULL_TRANSFORM,
    )
    .unwrap();
    assert!(null.inner.packed.is_none());
    for (input, output) in [
        (F::RGB_8.planar(), F::BGR_16),
        (F::ABGR_8, F::RGB_16.planar()),
        (F::from_u32(F::RGB_16.code() | 1 << 11), F::RGB_8),
    ] {
        let plan = Plan::build(
            &srgb,
            &srgb,
            input,
            output,
            Intent::Perceptual,
            flags::FORCE_CLUT | flags::gridpoints(5),
        )
        .unwrap();
        assert!(plan.inner.packed.is_none());
    }
}

// Bypass all the fused workers (including lower-level shortcuts) and retain
// the exact same pipeline and formatters as the candidate.
fn reference(
    plan: &Plan,
    cache: &mut TransformScratch,
    input: &[u8],
    output: &mut [u8],
    stride: &Stride,
) {
    let p = &plan.inner;
    let Fmt::F16 { unroll, pack } = p.fmt else {
        unreachable!()
    };
    let info = PackInfo {
        input_format: p.input_format,
        output_format: p.output_format,
        stride: 0,
    };
    let lut = p.lut.as_ref().unwrap();
    xform16_eval_loop(
        unroll,
        pack,
        &info,
        input,
        output,
        7,
        3,
        stride,
        p.worker == Worker::Cached,
        &mut cache.cache_in,
        &mut cache.cache_out,
        |i, o| lut.eval16(i, o),
    );
}

fn check_prepared(plan: &Plan) {
    let fi = plan.input_format();
    let fo = plan.output_format();
    assert!(plan.inner.packed.is_some(), "{fi:?} -> {fo:?}");
    let step = fi.pixel_size();
    let row = 7 * step + 1;
    let pitch = 7 * fo.pixel_size() + 3;
    let stride = Stride {
        bytes_per_line_in: row as u32,
        bytes_per_line_out: pitch as u32,
        ..Default::default()
    };
    let mut input = vec![0; 3 * row];
    for bytes in input.chunks_exact_mut(row) {
        for (n, pixel) in bytes.chunks_exact_mut(step).enumerate() {
            for (ch, byte) in pixel.iter_mut().enumerate() {
                *byte = (n / 2 * (53 + ch * 31)) as u8;
            }
            // All extra-bearing inputs in these fixtures have leading alpha.
            if fi.extra_channels() != 0 {
                pixel[0] = n as u8;
            }
        }
    }
    let mut fast = plan.inner.scratch();
    let mut slow = fast.clone();
    for round in 0..3 {
        if round == 1 {
            // A hit on the previous row's last color, in external order.
            input.copy_within(6 * step..7 * step, 0);
        } else if round == 2 {
            // Nonzero padding or a seed between byte codes must not hit.
            if fi.bytes_per_channel() == 1 {
                fast.cache_in[0] ^= 1;
            } else {
                fast.cache_in[fi.channels()] = 1;
            }
            fast.cache_out[0] ^= u16::MAX;
            slow = fast.clone();
        }
        let mut actual = vec![0xa7; 3 * pitch];
        let mut expected = actual.clone();
        plan.inner
            .apply_strided(&mut fast, &input, &mut actual, 7, 3, &stride);
        reference(plan, &mut slow, &input, &mut expected, &stride);
        assert_eq!(actual, expected, "{fi:?} -> {fo:?}");
        assert_eq!(fast.cache_in, slow.cache_in, "{fi:?} -> {fo:?}");
        assert_eq!(fast.cache_out, slow.cache_out, "{fi:?} -> {fo:?}");
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn packed_layouts_share_a_prepared_clut_and_canonical_cache() {
    if crate::packed_rgb_clut::token().is_none() {
        return;
    }
    let rgb = Profile::srgb();
    let gray = Profile::gray();
    let cmyk = Profile::open(include_bytes!("../../../../lcms2cmyk.icc")).unwrap();
    // One representative of each storage shape. Cover every channel
    // permutation separately in the differential tests against C.
    let formats = [
        (&gray, F::GRAY_8),
        (&gray, F::GRAY_16),
        (&rgb, F::BGR_8),
        (&rgb, F::BGR_16),
        (&rgb, F::ABGR_8),
        (&rgb, F::ARGB_16),
        (&cmyk, F::CMYK_8),
        (&cmyk, F::CMYK_16),
    ];
    for (src, fi) in formats {
        for (dst, fo) in formats {
            let plan = Plan::build(
                src,
                dst,
                fi,
                fo,
                Intent::RelativeColorimetric,
                flags::FORCE_CLUT | flags::gridpoints(5),
            )
            .unwrap();
            check_prepared(&plan);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn packed_strides_touch_only_active_pixels() {
    if crate::packed_rgb_clut::token().is_none() {
        return;
    }
    let rgb = Profile::srgb();
    for cache in [0, flags::NO_CACHE] {
        let plan = Plan::build(
            &rgb,
            &rgb,
            F::RGB_16,
            F::RGB_8,
            Intent::RelativeColorimetric,
            flags::FORCE_CLUT | flags::gridpoints(5) | cache,
        )
        .unwrap();
        assert!(plan.inner.packed.is_some());
        let mut scratch = plan.inner.scratch();
        let before = scratch.clone();
        let mut out = [0xa7];
        plan.inner
            .apply_line_stride(&mut scratch, &[], &mut out, 0, 3, 17, 11, 0, 0);
        assert_eq!(out, [0xa7]);
        assert_eq!(scratch.cache_in, before.cache_in);
        assert_eq!(scratch.cache_out, before.cache_out);

        // Reuse one black/white input row. Only the first output row has padding.
        let input = [0u16, 0, 0, 65535, 65535, 65535];
        let mut out = [0xa7; 15];
        plan.inner.apply_line_stride(
            &mut scratch,
            bytemuck::cast_slice(&input),
            &mut out,
            2,
            2,
            0,
            9,
            0,
            0,
        );
        assert_eq!(&out[..6], &[0, 0, 0, 255, 255, 255]);
        assert_eq!(&out[6..9], &[0xa7; 3]);
        assert_eq!(&out[9..], &out[..6]);
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn packed_single_colors_match_rows_and_preserve_extra_bytes() {
    if crate::packed_rgb_clut::token().is_none() {
        return;
    }
    let cmyk = Profile::open(include_bytes!("../../../../lcms2cmyk.icc")).unwrap();
    let rgb = Profile::srgb();
    let gray = Profile::gray();
    let words = [
        0u16, 0, 0, 0, 12345, 65535, 1, 32768, 54321, 65534, 65535, 65535,
    ];
    let input = bytemuck::cast_slice(&words);
    for (src, fi) in [
        (&cmyk, F::CMYK_16),
        (&rgb, F::RGB_16),
        (&rgb, F::ARGB_16),
        (&rgb, F::BGRA_16),
    ] {
        for (dst, format) in [
            (&cmyk, F::CMYK_16),
            (&rgb, F::ARGB_16),
            (&rgb, F::RGB_8),
            (&gray, F::GRAY_16),
        ] {
            let plan = Plan::build(
                src,
                dst,
                fi,
                format,
                Intent::RelativeColorimetric,
                flags::NO_CACHE | flags::FORCE_CLUT | flags::gridpoints(5),
            )
            .unwrap();
            assert!(plan.inner.packed.is_some());
            let step = format.pixel_size();
            let colors = input.chunks_exact(fi.pixel_size());
            let mut row = vec![0xa7; colors.len() * step];
            plan.transform(input, &mut row);
            let mut scratch = plan.scratch();
            for (color, expected) in colors.zip(row.chunks_exact(step)) {
                let mut out = [0xa7; 10];
                let mut storage = [0u16; 5];
                let unaligned =
                    &mut bytemuck::cast_slice_mut::<_, u8>(&mut storage)[1..1 + color.len()];
                unaligned.copy_from_slice(color);
                plan.apply_n(&mut scratch, unaligned, &mut out[1..], 1);
                assert_eq!(&out[1..1 + step], expected, "{fi:?} -> {format:?}");
                if format.extra_channels() != 0 {
                    assert_eq!(&out[1..3], &[0xa7; 2]);
                }
                assert_eq!(out[0], 0xa7);
                assert!(out[1 + step..].iter().all(|&b| b == 0xa7));
            }
        }
    }
}

#[test]
fn packed_component_curves_obey_channel_and_word_order() {
    use crate::api::{ColorSpace, ToneCurve};
    let curves = [1.1, 1.8, 2.2, 2.6].map(|g| ToneCurve::gamma(g).unwrap());
    let layouts: &[(ColorSpace, &[F])] = &[
        (ColorSpace::Gray, &[F::GRAY_8, F::GRAY_16]),
        (
            ColorSpace::Rgb,
            &[F::RGB_8, F::ABGR_8, F::BGR_16, F::ARGB_16],
        ),
        (ColorSpace::Cmyk, &[F::CMYK_8, F::CMYK_16]),
    ];
    for &(space, formats) in layouts {
        let link =
            Profile::linearization_device_link(space, &curves[..formats[0].channels()]).unwrap();
        for &fi in formats {
            for &fo in formats {
                let plan = Plan::new_multiprofile(&[&link], fi, fo, Intent::Perceptual, 0).unwrap();
                assert!(matches!(
                    &plan.inner.lut.as_ref().unwrap().opt_data,
                    Some(crate::opt::OptData::Curves16(_))
                ));
                check_prepared(&plan);
            }
        }
    }
}

fn p3_gamma(gamma: f64) -> Profile {
    use crate::api::{CiexyY, CiexyYTriple, D65, ToneCurve};
    let xy = |x, y| CiexyY { x, y, Y: 1.0 };
    let primaries = CiexyYTriple {
        Red: xy(0.68, 0.32),
        Green: xy(0.265, 0.69),
        Blue: xy(0.15, 0.06),
    };
    let curve = ToneCurve::gamma(gamma).unwrap();
    Profile::rgb(&D65, &primaries, [&curve; 3]).unwrap()
}

#[test]
fn packed_matrix_accepts_byte_inputs_and_word_outputs() {
    let p3 = p3_gamma(2.2);
    let rgb = Profile::srgb();
    for (fi, fo) in [(F::BGR_8, F::RGBA_16), (F::ARGB_8, F::ABGR_16)] {
        let plan = Plan::build(&p3, &rgb, fi, fo, Intent::RelativeColorimetric, 0).unwrap();
        assert!(matches!(
            &plan.inner.lut.as_ref().unwrap().opt_data,
            Some(crate::opt::OptData::MatShaper(_))
        ));
        check_prepared(&plan);
    }
}

#[test]
fn direct_rgb16_is_opt_in_and_respects_linking_constraints() {
    use crate::api::{BehaviorMode, PlanOptions};
    let rgb = Profile::srgb();
    let p3 = p3_gamma(2.2);
    let opts = PlanOptions::new().intent(Intent::RelativeColorimetric);
    let direct = opts.direct_rgb16(true);
    assert_eq!(opts, direct.direct_rgb16(false));
    assert_eq!(PlanOptions::default(), PlanOptions::new());
    let selected = |p: &Plan| matches!(p.inner.packed, Some(super::Prepared::Matrix16(_)));
    for (fi, fo, options) in [
        (F::RGB_16, F::RGB_16, opts),
        (F::RGB_8, F::RGB_16, direct),
        (F::RGB_16, F::RGB_8, direct),
        (F::RGB_16.planar(), F::RGB_16, direct),
        (F::RGB_16, F::RGB_16, direct.flags(flags::NO_OPTIMIZE)),
        (F::RGB_16, F::RGB_16, direct.flags(flags::gridpoints(7))),
        (F::RGB_16, F::RGB_16, direct.flags(flags::FORCE_CLUT)),
        (F::RGB_16, F::RGB_16, direct.flags(flags::NULL_TRANSFORM)),
    ] {
        let plan = Plan::with_options(&p3, &rgb, fi, fo, &options).unwrap();
        assert!(!selected(&plan), "{fi:?} {fo:?} {options:?}");
    }
    for (src, dst) in [
        (p3_gamma(1.0), Profile::srgb()),
        (Profile::srgb(), p3_gamma(4.0)),
        (p3_gamma(2.2), Profile::gray()),
    ] {
        let fo = if dst.color_space() == crate::api::ColorSpace::Gray {
            F::GRAY_16
        } else {
            F::RGB_16
        };
        assert!(!selected(
            &Plan::with_options(&src, &dst, F::RGB_16, fo, &direct).unwrap()
        ));
    }
    for mode in [BehaviorMode::SpecExact, BehaviorMode::SpecDefault] {
        let factory = Profile::with_mode(mode);
        let src = factory.open(&p3.save().unwrap()).unwrap();
        let plan =
            Plan::with_options(&src, &factory.srgb(), F::RGB_16, F::RGB_16, &direct).unwrap();
        assert!(!selected(&plan));
    }
    let proof = Plan::proofing_with_options(
        &p3,
        &rgb,
        &p3,
        F::RGB_16,
        F::RGB_16,
        Intent::RelativeColorimetric,
        &direct.flags(flags::SOFT_PROOFING),
    )
    .unwrap();
    assert!(!selected(&proof));
}

#[test]
fn direct_rgb16_preserves_channel_order_cache_and_extra_words() {
    use crate::api::PlanOptions;
    let p3 = p3_gamma(2.2);
    let rgb = Profile::srgb();
    let options = PlanOptions::new()
        .direct_rgb16(true)
        .flags(flags::HIGH_RES_PRECALC | flags::BLACK_POINT_COMPENSATION);
    let plan = Plan::with_options(&p3, &rgb, F::BGR_16, F::ARGB_16, &options).unwrap();
    assert!(matches!(
        plan.inner.packed,
        Some(super::Prepared::Matrix16(_))
    ));
    let standard = Plan::with_options(&p3, &rgb, F::RGB_16, F::RGB_16, &options).unwrap();
    let mut scratch = plan.inner.scratch();
    let mut input = [0u16; 3 * 13];
    let mut expected = [0u16; 3 * 13];
    for round in 0..2 {
        for (i, word) in input.iter_mut().enumerate() {
            *word = (i * 3571 + round * 1753) as u16;
        }
        standard.apply(
            &mut standard.scratch(),
            bytemuck::cast_slice(&input),
            bytemuck::cast_slice_mut(&mut expected),
        );
        for pixel in input.as_chunks_mut::<3>().0 {
            pixel.reverse();
        }
        let mut actual = [0xabcd_u16; 4 * 13];
        plan.inner.apply(
            &mut scratch,
            bytemuck::cast_slice(&input),
            bytemuck::cast_slice_mut(&mut actual),
            13,
        );
        for (px, color) in actual
            .as_chunks::<4>()
            .0
            .iter()
            .zip(expected.as_chunks::<3>().0)
        {
            assert_eq!(px[0], 0xabcd);
            assert_eq!(&px[1..], color);
        }
        assert_eq!(&scratch.cache_in[..3], &[input[38], input[37], input[36]]);
        assert_eq!(&scratch.cache_out[..3], &expected[36..]);
        assert!(
            scratch.cache_in[3..]
                .iter()
                .chain(&scratch.cache_out[3..])
                .all(|&v| v == 0)
        );
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn gray16_reuse_preserves_full_precision_cache_and_row_padding() {
    let gray = Profile::gray();
    let rgb = Profile::srgb();
    let input: Vec<u16> = (0..=u16::MAX).collect();
    for dst in [F::ARGB_8, F::BGR_8, F::ABGR_16, F::RGB_16] {
        let plan = Plan::build(
            &gray,
            &rgb,
            F::GRAY_16,
            dst,
            Intent::RelativeColorimetric,
            flags::FORCE_CLUT | flags::gridpoints(33),
        )
        .unwrap();
        let mut scratch = plan.scratch();
        let mut actual = vec![0x5a; input.len() * dst.pixel_size()];
        let mut convert = || {
            plan.apply(&mut scratch, bytemuck::cast_slice(&input), &mut actual);
            actual.clone()
        };
        let first = convert();
        // Cross the expansion threshold with independent callers and scratch.
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let mut scratch = plan.scratch();
                    let mut dst = vec![0x5a; first.len()];
                    for _ in 0..5 {
                        plan.apply(&mut scratch, bytemuck::cast_slice(&input), &mut dst);
                        assert_eq!(dst, first);
                    }
                });
            }
        });
        assert_eq!(convert(), first);
        check_prepared(&plan);
    }
}
