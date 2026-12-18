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

#[test]
fn packed_matrix_accepts_byte_inputs_and_word_outputs() {
    use crate::api::{CiexyY, CiexyYTriple, D65, ToneCurve};
    let xy = |x, y| CiexyY { x, y, Y: 1.0 };
    let primaries = CiexyYTriple {
        Red: xy(0.68, 0.32),
        Green: xy(0.265, 0.69),
        Blue: xy(0.15, 0.06),
    };
    let curve = ToneCurve::gamma(2.2).unwrap();
    let p3 = Profile::rgb(&D65, &primaries, [&curve; 3]).unwrap();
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
