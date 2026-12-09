//! Throughput of packed, row-by-row ICC conversion with reusable output.

#[path = "../tests/support/throughput_profiles.rs"]
mod profiles;
use lcms::api::{Format, Intent, Plan, PlanOptions, Profile, flags};
use lcms_cref as c;
use moxcms::{
    BarycentricWeightScale, ColorProfile, InterpolationMethod, Layout, RenderingIntent,
    TransformOptions,
};
use profiles::{adobe_rgb, display_p3, synthetic_cmyk_icc, synthetic_rgb_icc};
use std::ffi::c_void;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use zenbench::prelude::*;

const WIDTH: usize = 3840;
const HEIGHT: usize = 2160;
const CMYK_WIDTH: usize = 4096;

fn matrix_profile(name: &str, build: impl FnOnce() -> Vec<u8>) -> Vec<u8> {
    match std::env::var_os("LCMS_BENCH_PROFILE_DIR") {
        Some(dir) => std::fs::read(Path::new(&dir).join(name)).expect("benchmark ICC fixture"),
        None => build(),
    }
}

struct CTransform(*mut c_void);
// Zenbench takes a Send closure. Each transform is owned by one benchmark arm.
unsafe impl Send for CTransform {}

struct CFastFloatTransform {
    ctx: *mut c_void,
    xform: *mut c_void,
}
unsafe impl Send for CFastFloatTransform {}

impl CFastFloatTransform {
    fn new(
        src: &[u8],
        dst: &[u8],
        src_format: Format,
        dst_format: Format,
        flags: u32,
    ) -> Option<Self> {
        let plugin = c::fast_float_extensions()?;
        unsafe {
            let ctx = c::cmsCreateContext(plugin, std::ptr::null_mut());
            assert!(!ctx.is_null());
            let from = c::cmsOpenProfileFromMemTHR(ctx, src.as_ptr().cast(), src.len() as u32);
            let to = c::cmsOpenProfileFromMemTHR(ctx, dst.as_ptr().cast(), dst.len() as u32);
            assert!(!from.is_null() && !to.is_null());
            let handle = c::cmsCreateTransformTHR(
                ctx,
                from,
                src_format.code(),
                to,
                dst_format.code(),
                1,
                flags,
            );
            c::cmsCloseProfile(from);
            c::cmsCloseProfile(to);
            assert!(!handle.is_null());
            Some(Self { ctx, xform: handle })
        }
    }

    fn apply<T>(&self, src: &[T], dst: &mut [T], width: usize) {
        unsafe {
            c::cmsDoTransform(
                self.xform,
                src.as_ptr().cast(),
                dst.as_mut_ptr().cast(),
                width as u32,
            )
        }
    }
}

impl Drop for CFastFloatTransform {
    fn drop(&mut self) {
        unsafe {
            c::cmsDeleteTransform(self.xform);
            c::cmsDeleteContext(self.ctx);
        }
    }
}

struct QcmsTransform(qcms::Transform);
// Each transform is owned by a single benchmark arm.
unsafe impl Send for QcmsTransform {}

impl QcmsTransform {
    fn new(src_icc: &[u8], dst_icc: &[u8], route: Route) -> Option<Self> {
        let (in_ty, out_ty) = match (route.src_format, route.dst_format) {
            (Format::RGB_8, Format::RGB_8) => (qcms::DataType::RGB8, qcms::DataType::RGB8),
            (Format::RGBA_8, Format::RGBA_8) => (qcms::DataType::RGBA8, qcms::DataType::RGBA8),
            (Format::CMYK_8, Format::RGB_8) => (qcms::DataType::CMYK, qcms::DataType::RGB8),
            _ => return None,
        };
        let src = qcms::Profile::new_from_slice(src_icc, false)?;
        let mut dst = qcms::Profile::new_from_slice(dst_icc, false)?;
        dst.precache_output_transform();
        let xfm = qcms::Transform::new_to(
            &src,
            &dst,
            in_ty,
            out_ty,
            qcms::Intent::RelativeColorimetric,
        )?;
        Some(Self(xfm))
    }

    fn apply(&self, src: &[u8], dst: &mut [u8]) {
        self.0.convert(src, dst);
    }
}

fn tintbox_transform(
    src_icc: &[u8],
    dst_icc: &[u8],
    route: Route,
    bpc: bool,
    copy_alpha: bool,
    strategy: tintbox::opt::OptimizationStrategy,
) -> tintbox::transform::Transform {
    let src = tintbox::profile::Profile::open(src_icc).expect("tintbox src profile");
    let dst = tintbox::profile::Profile::open(dst_icc).expect("tintbox dst profile");
    let flags = if copy_alpha {
        tintbox::transform::Flags::COPY_ALPHA
    } else {
        tintbox::transform::Flags::empty()
    };
    tintbox::transform::Transform::new_with_formats_strategy(
        &[&src, &dst],
        &[
            tintbox::profile::RenderingIntent::RelativeColorimetric,
            tintbox::profile::RenderingIntent::RelativeColorimetric,
        ],
        &[bpc, bpc],
        &[1.0, 1.0],
        flags,
        route.src_format.code(),
        route.dst_format.code(),
        strategy,
    )
    .expect("tintbox transform")
}

impl CTransform {
    fn new(src: &[u8], dst: &[u8], src_format: Format, dst_format: Format, flags: u32) -> Self {
        unsafe {
            let from = c::cmsOpenProfileFromMem(src.as_ptr().cast(), src.len() as u32);
            let to = c::cmsOpenProfileFromMem(dst.as_ptr().cast(), dst.len() as u32);
            assert!(!from.is_null() && !to.is_null());
            let handle =
                c::cmsCreateTransform(from, src_format.code(), to, dst_format.code(), 1, flags);
            c::cmsCloseProfile(from);
            c::cmsCloseProfile(to);
            assert!(!handle.is_null());
            Self(handle)
        }
    }

    fn apply<T>(&self, src: &[T], dst: &mut [T], width: usize) {
        unsafe {
            c::cmsDoTransform(
                self.0,
                src.as_ptr().cast(),
                dst.as_mut_ptr().cast(),
                width as u32,
            )
        }
    }
}

impl Drop for CTransform {
    fn drop(&mut self) {
        unsafe { c::cmsDeleteTransform(self.0) }
    }
}

#[derive(Clone, Copy)]
struct Route {
    label: &'static str,
    src_format: Format,
    dst_format: Format,
    src_ch: usize,
    dst_ch: usize,
    src_layout: Layout,
    dst_layout: Layout,
    float_matrix: bool,
}

impl Route {
    fn rgb(label: &'static str, format: Format) -> Self {
        let (channels, layout) = if [Format::RGBA_8, Format::RGBA_FLT].contains(&format) {
            (4, Layout::Rgba)
        } else {
            (3, Layout::Rgb)
        };
        Self {
            label,
            src_format: format,
            dst_format: format,
            src_ch: channels,
            dst_ch: channels,
            src_layout: layout,
            dst_layout: layout,
            float_matrix: false,
        }
    }

    fn cmyk(label: &'static str, src_format: Format, dst_format: Format) -> Self {
        Self {
            label,
            src_format,
            dst_format,
            src_ch: 4,
            dst_ch: 3,
            src_layout: Layout::Rgba,
            dst_layout: Layout::Rgb,
            float_matrix: false,
        }
    }

    fn float_matrix(mut self) -> Self {
        self.float_matrix = true;
        self
    }
}

trait Sample: bytemuck::Pod + Default + Into<f64> + Send + Sync + 'static {
    fn generate(i: usize) -> Self;
    fn norm_scale() -> f64;
    fn is_float() -> bool {
        false
    }

    fn cmyk_percent(self) -> Self {
        self
    }

    fn mox(
        src: &ColorProfile,
        dst: &ColorProfile,
        route: Route,
        options: TransformOptions,
    ) -> Arc<dyn moxcms::TransformExecutor<Self> + Send + Sync>;

    fn apply_iccdev(
        xfm: &c::iccdev::IccDevTransform,
        src: &[Self],
        dst: &mut [Self],
        width: usize,
        route: Route,
    );
}

impl Sample for u8 {
    fn generate(i: usize) -> Self {
        ((i * 37 + i / 7 * 13) % 251) as u8
    }
    fn norm_scale() -> f64 {
        255.0
    }
    fn mox(
        src: &ColorProfile,
        dst: &ColorProfile,
        r: Route,
        opts: TransformOptions,
    ) -> Arc<dyn moxcms::TransformExecutor<Self> + Send + Sync> {
        src.create_transform_8bit(r.src_layout, dst, r.dst_layout, opts)
            .unwrap()
    }
    fn apply_iccdev(
        xfm: &c::iccdev::IccDevTransform,
        src: &[Self],
        dst: &mut [Self],
        width: usize,
        r: Route,
    ) {
        xfm.apply_u8(src, dst, width, r.src_ch, r.dst_ch);
    }
}

impl Sample for u16 {
    fn generate(i: usize) -> Self {
        (i * 9973 + 12345) as u16
    }
    fn norm_scale() -> f64 {
        65535.0
    }
    fn mox(
        src: &ColorProfile,
        dst: &ColorProfile,
        r: Route,
        opts: TransformOptions,
    ) -> Arc<dyn moxcms::TransformExecutor<Self> + Send + Sync> {
        src.create_transform_16bit(r.src_layout, dst, r.dst_layout, opts)
            .unwrap()
    }
    fn apply_iccdev(
        xfm: &c::iccdev::IccDevTransform,
        src: &[Self],
        dst: &mut [Self],
        width: usize,
        r: Route,
    ) {
        xfm.apply_u16(src, dst, width, r.src_ch, r.dst_ch);
    }
}

impl Sample for f32 {
    fn generate(i: usize) -> Self {
        ((i * 37 + 17) % 1009) as f32 / 1008.0
    }
    fn norm_scale() -> f64 {
        1.0
    }
    fn is_float() -> bool {
        true
    }
    fn cmyk_percent(self) -> Self {
        self * 100.0
    }
    fn mox(
        src: &ColorProfile,
        dst: &ColorProfile,
        r: Route,
        opts: TransformOptions,
    ) -> Arc<dyn moxcms::TransformExecutor<Self> + Send + Sync> {
        src.create_transform_f32(r.src_layout, dst, r.dst_layout, opts)
            .unwrap()
    }
    fn apply_iccdev(
        xfm: &c::iccdev::IccDevTransform,
        src: &[Self],
        dst: &mut [Self],
        width: usize,
        r: Route,
    ) {
        xfm.apply_f32(src, dst, width, r.src_ch, r.dst_ch);
    }
}

fn bench<T: Sample>(suite: &mut Suite, route: Route, src_icc: &[u8], dst_icc: &[u8]) {
    bench_with_samples(suite, route, src_icc, dst_icc, T::generate);
}

fn f64_reference_row<T: Sample>(
    route: Route,
    src_icc: &[u8],
    dst_icc: &[u8],
    raw_row: &[T],
    width: usize,
) -> Vec<f64> {
    let cmyk = route.src_ch > route.dst_ch;
    let scale = T::norm_scale();
    let mut ref_in = Vec::with_capacity(width * if cmyk { 4 } else { 3 });
    for px in raw_row.chunks_exact(route.src_ch) {
        if cmyk {
            for &ch in &px[..4] {
                ref_in.push(ch.into() / scale * 100.0);
            }
        } else {
            for &ch in &px[..3] {
                ref_in.push(ch.into() / scale);
            }
        }
    }
    let in_fmt = if cmyk {
        Format::CMYK_DBL
    } else {
        Format::RGB_DBL
    };
    let c_ref = CTransform::new(
        src_icc,
        dst_icc,
        in_fmt,
        Format::RGB_DBL,
        flags::NO_OPTIMIZE,
    );
    let mut ref_out = vec![0.0_f64; width * 3];
    c_ref.apply(&ref_in, &mut ref_out, width);
    ref_out
}

fn compare_vs_f64_ref<T: Sample>(route: Route, engine: &str, ref_rgb: &[f64], actual: &[T]) {
    let width = ref_rgb.len() / 3;
    let n = (width * 3) as f64;
    if T::is_float() {
        let quantize = |x: f64, max: f64| (x.clamp(0.0, 1.0) * max).round() as u16;
        let mut max_abs = 0.0_f64;
        let mut sum_sq = 0.0_f64;
        let mut max_ig = 0.0_f64;
        let mut sum_sq_ig = 0.0_f64;
        let mut n_ig = 0_usize;
        let mut q8 = 0_usize;
        let mut q16 = 0_usize;
        for (r_px, a_px) in ref_rgb
            .as_chunks::<3>()
            .0
            .iter()
            .zip(actual.chunks_exact(route.dst_ch))
        {
            for c in 0..3 {
                let r = r_px[c];
                let a = a_px[c].into();
                let d = (a - r).abs();
                max_abs = max_abs.max(d);
                sum_sq += d * d;
                if (0.0..=1.0).contains(&r) {
                    max_ig = max_ig.max(d);
                    sum_sq_ig += d * d;
                    n_ig += 1;
                }
                q8 += usize::from(quantize(r, 255.0) != quantize(a, 255.0));
                q16 += usize::from(quantize(r, 65535.0) != quantize(a, 65535.0));
            }
        }
        let rmse = (sum_sq / n).sqrt();
        let rmse_ig = if n_ig > 0 {
            (sum_sq_ig / n_ig as f64).sqrt()
        } else {
            0.0
        };
        eprintln!(
            "{} [vs f64] {engine}: max {max_abs:.3e} (rmse {rmse:.3e}), in-gamut max {max_ig:.3e} (rmse {rmse_ig:.3e}), u8 {q8}, u16 {q16}",
            route.label
        );
    } else {
        let scale = T::norm_scale();
        let mut max_code = 0.0_f64;
        let mut max_cont = 0.0_f64;
        let mut sum_sq = 0.0_f64;
        let mut off1 = 0_usize;
        let mut off2 = 0_usize;
        for (r_px, a_px) in ref_rgb
            .as_chunks::<3>()
            .0
            .iter()
            .zip(actual.chunks_exact(route.dst_ch))
        {
            for c in 0..3 {
                let ref_code = r_px[c].clamp(0.0, 1.0) * scale;
                let ref_int = ref_code.round();
                let act = a_px[c].into();
                let dc = (act - ref_int).abs();
                let df = (act - ref_code).abs();
                max_code = max_code.max(dc);
                max_cont = max_cont.max(df);
                sum_sq += df * df;
                if dc >= 1.0 {
                    off1 += 1;
                }
                if dc >= 2.0 {
                    off2 += 1;
                }
            }
        }
        let rmse = (sum_sq / n).sqrt();
        eprintln!(
            "{} [vs f64] {engine}: max {max_code:.0} LSB (cont {max_cont:.2}), rmse {rmse:.3} LSB, >=1 LSB {:.1}%, >=2 LSB {:.2}%",
            route.label,
            off1 as f64 * 100.0 / n,
            off2 as f64 * 100.0 / n,
        );
    }
}

fn compare_outputs<T: Sample>(route: Route, engine: &str, exact: &[T], actual: &[T]) {
    let size = size_of::<T>();
    let different = bytemuck::cast_slice::<T, u8>(exact)
        .chunks_exact(size)
        .zip(bytemuck::cast_slice::<T, u8>(actual).chunks_exact(size))
        .filter(|(a, b)| a != b)
        .count();
    let quantize = |x: f64, max: f64| (x.clamp(0.0, 1.0) * max).round() as u16;
    let mut q8 = 0;
    let mut q16 = 0;
    let mut max_delta = 0.0f64;
    let mut max_in_gamut = 0.0f64;
    let mut out_of_gamut = 0;
    for (&a, &b) in exact.iter().zip(actual) {
        let (a, b) = (a.into(), b.into());
        let delta = (a - b).abs();
        max_delta = max_delta.max(delta);
        if route.dst_format.is_float() {
            if (0.0..=1.0).contains(&a) {
                max_in_gamut = max_in_gamut.max(delta);
            } else {
                out_of_gamut += 1;
            }
            q8 += usize::from(quantize(a, 255.0) != quantize(b, 255.0));
            q16 += usize::from(quantize(a, 65535.0) != quantize(b, 65535.0));
        }
    }
    eprint!(
        "{} {engine}: {different}/{} samples differ, max abs delta {max_delta:.9}",
        route.label,
        exact.len()
    );
    if route.dst_format.is_float() {
        eprint!(
            ", max in-gamut delta {max_in_gamut:.9}, {out_of_gamut} out-of-range reference samples, u8 {q8}, u16 {q16} different after rounding"
        );
    }
    eprintln!();
}

fn bench_with_samples<T: Sample>(
    suite: &mut Suite,
    route: Route,
    src_icc: &[u8],
    dst_icc: &[u8],
    generate: impl Fn(usize) -> T,
) {
    let cmyk = route.src_ch > route.dst_ch;
    let width = if cmyk { CMYK_WIDTH } else { WIDTH };
    let rows = if cmyk { 1 } else { HEIGHT };
    let pixels = width * rows;
    let in_row = width * route.src_ch;
    let out_row = width * route.dst_ch;
    let input: Arc<[T]> = (0..pixels * route.src_ch).map(generate).collect();
    let lcms_input: Arc<[T]> = if cmyk {
        input.iter().copied().map(T::cmyk_percent).collect()
    } else {
        Arc::clone(&input)
    };
    let src = Profile::open(src_icc).unwrap();
    let dst = Profile::open(dst_icc).unwrap();
    let m_src = ColorProfile::new_from_slice(src_icc).unwrap();
    let m_dst = ColorProfile::new_from_slice(dst_icc).unwrap();
    let alpha = if route.dst_ch == 4 {
        flags::COPY_ALPHA
    } else {
        0
    };
    let mox_options = TransformOptions {
        rendering_intent: RenderingIntent::RelativeColorimetric,
        allow_use_cicp_transfer: false,
        ..Default::default()
    };
    let mox = T::mox(&m_src, &m_dst, route, mox_options);
    let mox_tetra_high = (!T::is_float()).then(|| {
        T::mox(
            &m_src,
            &m_dst,
            route,
            TransformOptions {
                prefer_fixed_point: true,
                interpolation_method: InterpolationMethod::Tetrahedral,
                barycentric_weight_scale: BarycentricWeightScale::High,
                allow_extended_range_rgb_xyz: true,
                ..mox_options
            },
        )
    });
    let mox_high_prec = T::mox(
        &m_src,
        &m_dst,
        route,
        TransformOptions {
            prefer_fixed_point: false,
            interpolation_method: InterpolationMethod::Tetrahedral,
            barycentric_weight_scale: BarycentricWeightScale::High,
            allow_extended_range_rgb_xyz: true,
            ..mox_options
        },
    );
    let c_ff =
        CFastFloatTransform::new(src_icc, dst_icc, route.src_format, route.dst_format, alpha);
    let iccdev_xfm = c::iccdev::IccDevTransform::new(src_icc, dst_icc, 1);
    let options = PlanOptions::new()
        .intent(Intent::RelativeColorimetric)
        .flags(alpha);
    let sampled = route.float_matrix.then(|| {
        Plan::with_options(
            &src,
            &dst,
            route.src_format,
            route.dst_format,
            &options.approximate_float_curves(true),
        )
        .unwrap()
    });
    let qcms_xfm = QcmsTransform::new(src_icc, dst_icc, route);
    let tintbox_xfm = tintbox_transform(
        src_icc,
        dst_icc,
        route,
        false,
        route.dst_ch == 4,
        tintbox::opt::OptimizationStrategy::Lcms2Compat,
    );
    if std::env::var_os("LCMS_BENCH_COMPARE_OUTPUTS").is_some() {
        let ref_rgb = f64_reference_row(route, src_icc, dst_icc, &input[..in_row], width);
        let mut oracle = vec![T::default(); out_row];
        let mut actual = oracle.clone();
        let c = CTransform::new(src_icc, dst_icc, route.src_format, route.dst_format, alpha);
        c.apply(&lcms_input[..in_row], &mut oracle, width);
        compare_vs_f64_ref(route, "C Little CMS 2.20 (default)", &ref_rgb, &oracle);
        let exact =
            Plan::with_options(&src, &dst, route.src_format, route.dst_format, &options).unwrap();
        exact.apply_pixels(&mut exact.scratch(), &lcms_input[..in_row], &mut actual);
        compare_outputs(route, "Rust lcms exact vs C", &oracle, &actual);
        compare_vs_f64_ref(route, "Rust lcms (default)", &ref_rgb, &actual);
        if !T::is_float() {
            let noopt = Plan::with_options(
                &src,
                &dst,
                route.src_format,
                route.dst_format,
                &PlanOptions::new()
                    .intent(Intent::RelativeColorimetric)
                    .flags(flags::NO_OPTIMIZE | alpha),
            )
            .unwrap();
            noopt.apply_pixels(&mut noopt.scratch(), &lcms_input[..in_row], &mut actual);
            compare_vs_f64_ref(route, "Rust lcms (NO_OPTIMIZE)", &ref_rgb, &actual);
        }
        mox.transform(&input[..in_row], &mut actual).unwrap();
        compare_outputs(route, "moxcms default vs C", &oracle, &actual);
        compare_vs_f64_ref(route, "moxcms 0.9.2 (default)", &ref_rgb, &actual);
        if let Some(mox_th) = &mox_tetra_high {
            mox_th.transform(&input[..in_row], &mut actual).unwrap();
            compare_vs_f64_ref(route, "moxcms 0.9.2 (tetra+high)", &ref_rgb, &actual);
        }
        mox_high_prec
            .transform(&input[..in_row], &mut actual)
            .unwrap();
        compare_outputs(route, "moxcms high-prec vs C", &oracle, &actual);
        compare_vs_f64_ref(route, "moxcms 0.9.2 (high-prec)", &ref_rgb, &actual);
        if let Some(ff) = &c_ff {
            ff.apply(&lcms_input[..in_row], &mut actual, width);
            compare_vs_f64_ref(route, "C Little CMS 2.20 + FastFloat", &ref_rgb, &actual);
        }
        if let Some(idev) = &iccdev_xfm {
            T::apply_iccdev(idev, &input[..in_row], &mut actual, width, route);
            compare_vs_f64_ref(route, "iccDEV (IccProfLib)", &ref_rgb, &actual);
        }
        if let Some(plan) = &sampled {
            plan.apply_pixels(&mut plan.scratch(), &lcms_input[..in_row], &mut actual);
            compare_outputs(route, "Rust lcms sampled curves vs C", &oracle, &actual);
            compare_vs_f64_ref(route, "Rust lcms (SampledSdr)", &ref_rgb, &actual);
        }
        if let Some(q) = &qcms_xfm {
            q.apply(
                bytemuck::cast_slice(&input[..in_row]),
                bytemuck::cast_slice_mut(&mut actual),
            );
            compare_outputs(route, "qcms 0.3.0 vs C", &oracle, &actual);
            compare_vs_f64_ref(route, "qcms 0.3.0", &ref_rgb, &actual);
        }
        tintbox_xfm.do_transform(
            bytemuck::cast_slice(&lcms_input[..in_row]),
            bytemuck::cast_slice_mut(&mut actual),
            width,
        );
        compare_outputs(route, "tintbox 0.5.0 (Lcms2Compat) vs C", &oracle, &actual);
        compare_vs_f64_ref(route, "tintbox 0.5.0 (Lcms2Compat)", &ref_rgb, &actual);
        if !T::is_float() {
            let tb_acc = tintbox_transform(
                src_icc,
                dst_icc,
                route,
                false,
                route.dst_ch == 4,
                tintbox::opt::OptimizationStrategy::AccurateFast,
            );
            tb_acc.do_transform(
                bytemuck::cast_slice(&lcms_input[..in_row]),
                bytemuck::cast_slice_mut(&mut actual),
                width,
            );
            compare_vs_f64_ref(route, "tintbox 0.5.0 (AccurateFast)", &ref_rgb, &actual);
        }
    }
    suite.compare(route.label, |g| {
        g.throughput(Throughput::Elements(pixels as u64));
        let rounds = if cmyk { 20 } else { 6 };
        g.config()
            .auto_rounds(false)
            .min_rounds(rounds)
            .max_rounds(rounds);
        // Share one output frame across arms in a group (zenbench runs arms
        // sequentially) so registering 24 4K groups stays under ~2 GiB RSS.
        let shared_output = Arc::new(Mutex::new(vec![T::default(); out_row * rows]));
        let modes = [
            ("default", 0),
            ("no-cache", flags::NO_CACHE),
            (
                "no-cache + BPC",
                flags::NO_CACHE | flags::BLACK_POINT_COMPENSATION,
            ),
        ];
        for &(suffix, mode) in &modes[..if cmyk { 3 } else { 2 }] {
            // Both LCMS engines already turn off caching for float samples.
            if route.src_format.is_float() && mode == flags::NO_CACHE {
                continue;
            }
            let options = PlanOptions::new()
                .intent(Intent::RelativeColorimetric)
                .flags(mode | alpha);
            let plan = Plan::with_options(&src, &dst, route.src_format, route.dst_format, &options)
                .unwrap();
            let mut scratch = plan.scratch();
            let rust_input = Arc::clone(&lcms_input);
            let out_buf = Arc::clone(&shared_output);
            g.bench(format!("Rust lcms ({suffix})"), move |b| {
                b.iter(|| {
                    let mut output = out_buf.lock().unwrap_or_else(PoisonError::into_inner);
                    for (src, dst) in rust_input
                        .chunks_exact(in_row)
                        .zip(output.chunks_exact_mut(out_row))
                    {
                        plan.apply_pixels(&mut scratch, src, dst);
                    }
                    black_box(&*output);
                });
            });
            let c = CTransform::new(
                src_icc,
                dst_icc,
                route.src_format,
                route.dst_format,
                mode | alpha,
            );
            let lcms_input = Arc::clone(&lcms_input);
            let out_buf = Arc::clone(&shared_output);
            g.bench(format!("C Little CMS 2.20 ({suffix})"), move |b| {
                b.iter(|| {
                    let mut output = out_buf.lock().unwrap_or_else(PoisonError::into_inner);
                    for (src, dst) in lcms_input
                        .chunks_exact(in_row)
                        .zip(output.chunks_exact_mut(out_row))
                    {
                        c.apply(src, dst, width);
                    }
                    black_box(&*output);
                });
            });
        }
        if !T::is_float() {
            let noopt_options = PlanOptions::new()
                .intent(Intent::RelativeColorimetric)
                .flags(flags::NO_OPTIMIZE | flags::NO_CACHE | alpha);
            let plan = Plan::with_options(
                &src,
                &dst,
                route.src_format,
                route.dst_format,
                &noopt_options,
            )
            .unwrap();
            let mut scratch = plan.scratch();
            let rust_input = Arc::clone(&lcms_input);
            let out_buf = Arc::clone(&shared_output);
            g.bench("Rust lcms (no-optimize)", move |b| {
                b.iter(|| {
                    let mut output = out_buf.lock().unwrap_or_else(PoisonError::into_inner);
                    for (src, dst) in rust_input
                        .chunks_exact(in_row)
                        .zip(output.chunks_exact_mut(out_row))
                    {
                        plan.apply_pixels(&mut scratch, src, dst);
                    }
                    black_box(&*output);
                });
            });
        }
        if let Some(plan) = sampled {
            let mut scratch = plan.scratch();
            let rust_input = Arc::clone(&lcms_input);
            let out_buf = Arc::clone(&shared_output);
            g.bench("Rust lcms (sampled float curves)", move |b| {
                b.iter(|| {
                    let mut output = out_buf.lock().unwrap_or_else(PoisonError::into_inner);
                    for (src, dst) in rust_input
                        .chunks_exact(in_row)
                        .zip(output.chunks_exact_mut(out_row))
                    {
                        plan.apply_pixels(&mut scratch, src, dst);
                    }
                    black_box(&*output);
                });
            });
        }
        if let Some(ff) = c_ff {
            let lcms_input = Arc::clone(&lcms_input);
            let out_buf = Arc::clone(&shared_output);
            g.bench("C Little CMS 2.20 + FastFloat", move |b| {
                b.iter(|| {
                    let mut output = out_buf.lock().unwrap_or_else(PoisonError::into_inner);
                    for (src, dst) in lcms_input
                        .chunks_exact(in_row)
                        .zip(output.chunks_exact_mut(out_row))
                    {
                        ff.apply(src, dst, width);
                    }
                    black_box(&*output);
                });
            });
        }
        if let Some(idev) = iccdev_xfm {
            let input = input.clone();
            let out_buf = Arc::clone(&shared_output);
            g.bench("iccDEV (IccProfLib)", move |b| {
                b.iter(|| {
                    let mut output = out_buf.lock().unwrap_or_else(PoisonError::into_inner);
                    for (src, dst) in input
                        .chunks_exact(in_row)
                        .zip(output.chunks_exact_mut(out_row))
                    {
                        T::apply_iccdev(&idev, src, dst, width, route);
                    }
                    black_box(&*output);
                });
            });
        }
        for (name, transform) in [
            ("moxcms 0.9.2 (default)", Some(mox)),
            ("moxcms 0.9.2 (tetra+high)", mox_tetra_high),
            ("moxcms 0.9.2 (high-prec)", Some(mox_high_prec)),
        ] {
            if let Some(transform) = transform {
                let input = input.clone();
                let out_buf = Arc::clone(&shared_output);
                g.bench(name, move |b| {
                    b.iter(|| {
                        let mut output = out_buf.lock().unwrap_or_else(PoisonError::into_inner);
                        for (src, dst) in input
                            .chunks_exact(in_row)
                            .zip(output.chunks_exact_mut(out_row))
                        {
                            transform.transform(src, dst).unwrap();
                        }
                        black_box(&*output);
                    });
                });
            }
        }
        if let Some(q) = qcms_xfm {
            let input = input.clone();
            let out_buf = Arc::clone(&shared_output);
            g.bench("qcms 0.3.0", move |b| {
                b.iter(|| {
                    let mut output = out_buf.lock().unwrap_or_else(PoisonError::into_inner);
                    for (src, dst) in input
                        .chunks_exact(in_row)
                        .zip(output.chunks_exact_mut(out_row))
                    {
                        q.apply(bytemuck::cast_slice(src), bytemuck::cast_slice_mut(dst));
                    }
                    black_box(&*output);
                });
            });
        }
        {
            let tb_input = Arc::clone(&lcms_input);
            let out_buf = Arc::clone(&shared_output);
            g.bench("tintbox 0.5.0 (lcms2-compat)", move |b| {
                b.iter(|| {
                    let mut output = out_buf.lock().unwrap_or_else(PoisonError::into_inner);
                    for (src, dst) in tb_input
                        .chunks_exact(in_row)
                        .zip(output.chunks_exact_mut(out_row))
                    {
                        tintbox_xfm.do_transform(
                            bytemuck::cast_slice(src),
                            bytemuck::cast_slice_mut(dst),
                            width,
                        );
                    }
                    black_box(&*output);
                });
            });
        }
        if !T::is_float() {
            let tb_acc = tintbox_transform(
                src_icc,
                dst_icc,
                route,
                false,
                route.dst_ch == 4,
                tintbox::opt::OptimizationStrategy::AccurateFast,
            );
            let tb_input = Arc::clone(&lcms_input);
            let out_buf = Arc::clone(&shared_output);
            g.bench("tintbox 0.5.0 (accurate-fast)", move |b| {
                b.iter(|| {
                    let mut output = out_buf.lock().unwrap_or_else(PoisonError::into_inner);
                    for (src, dst) in tb_input
                        .chunks_exact(in_row)
                        .zip(output.chunks_exact_mut(out_row))
                    {
                        tb_acc.do_transform(
                            bytemuck::cast_slice(src),
                            bytemuck::cast_slice_mut(dst),
                            width,
                        );
                    }
                    black_box(&*output);
                });
            });
        }
    });
}

fn noise_bits(i: usize) -> u32 {
    let mut x = (i as u32).wrapping_add(0x9e37_79b9);
    x = (x ^ (x >> 16)).wrapping_mul(0x21f0_aaad);
    x = (x ^ (x >> 15)).wrapping_mul(0x735a_2d97);
    x ^ (x >> 15)
}

fn noise_f32(i: usize) -> f32 {
    (noise_bits(i) >> 8) as f32 / 16_777_216.0
}

/// Deterministic realistic noisy photograph sample in `[0, 1]`: smooth 2D
/// multi-frequency color field spanning the gamut plus Gaussian-like camera
/// sensor noise (sigma ~ 3/255). Preserves local spatial coherence (like real
/// photos) while defeating 1-pixel caches.
fn photo_f32(i: usize) -> f32 {
    let ch = i % 3;
    let px = i / 3;
    let x = (px % WIDTH) as f32 / WIDTH as f32;
    let y = (px / WIDTH) as f32 / HEIGHT as f32;
    let base = match ch {
        0 => 0.5 + 0.42 * (x * 4.7 + y * 1.3).sin() * (y * 3.1).cos() + 0.08 * x,
        1 => 0.5 + 0.40 * (y * 5.3 - x * 2.1).cos() * (x * 2.7).sin() + 0.08 * y,
        _ => 0.5 + 0.43 * ((x + y) * 3.9).sin() * ((x - y) * 2.3).cos(),
    };
    // Sum of 3 centered uniform samples -> triangular/Gaussian-like noise, sigma ~ 3/255.
    let h = noise_bits(i);
    let u1 = (h & 0x3ff) as f32 / 1023.0 - 0.5;
    let u2 = ((h >> 10) & 0x3ff) as f32 / 1023.0 - 0.5;
    let u3 = ((h >> 20) & 0x3ff) as f32 / 1023.0 - 0.5;
    (base + (u1 + u2 + u3) * (6.0 / 255.0)).clamp(0.0, 1.0)
}

zenbench::main!(|suite| {
    let p3 = matrix_profile("DisplayP3Compat-v4.icc", display_p3);
    let adobe = matrix_profile("AdobeCompat-v2.icc", adobe_rgb);
    let dst = Profile::srgb().save().unwrap();
    let rgb = synthetic_rgb_icc();
    let cmyk = synthetic_cmyk_icc();
    bench::<u8>(suite, Route::rgb("p3-rgb8", Format::RGB_8), &p3, &dst);
    bench::<u8>(suite, Route::rgb("p3-rgba8", Format::RGBA_8), &p3, &dst);
    bench::<u16>(suite, Route::rgb("p3-rgb16", Format::RGB_16), &p3, &dst);
    bench::<f32>(
        suite,
        Route::rgb("p3-rgbf32", Format::RGB_FLT).float_matrix(),
        &p3,
        &dst,
    );
    bench::<f32>(
        suite,
        Route::rgb("p3-rgbaf32", Format::RGBA_FLT).float_matrix(),
        &p3,
        &dst,
    );
    bench_with_samples(
        suite,
        Route::rgb("p3-noise-rgbf32", Format::RGB_FLT).float_matrix(),
        &p3,
        &dst,
        noise_f32,
    );
    bench::<u8>(suite, Route::rgb("adobe-rgb8", Format::RGB_8), &adobe, &dst);
    bench::<f32>(
        suite,
        Route::rgb("adobe-rgbf32", Format::RGB_FLT).float_matrix(),
        &adobe,
        &dst,
    );
    bench::<u8>(suite, Route::rgb("lut-rgb8", Format::RGB_8), &rgb, &dst);
    bench::<u16>(suite, Route::rgb("lut-rgb16", Format::RGB_16), &rgb, &dst);
    for (rgb8, rgb16, profile) in [
        ("p3-noise-rgb8", "p3-noise-rgb16", &p3),
        ("lut-noise-rgb8", "lut-noise-rgb16", &rgb),
    ] {
        bench_with_samples(suite, Route::rgb(rgb8, Format::RGB_8), profile, &dst, |i| {
            (noise_bits(i) >> 24) as u8
        });
        bench_with_samples(
            suite,
            Route::rgb(rgb16, Format::RGB_16),
            profile,
            &dst,
            |i| (noise_bits(i) >> 16) as u16,
        );
    }
    for (rgb8, rgb16, rgbf32, profile, is_mat) in [
        (
            "p3-photo-rgb8",
            "p3-photo-rgb16",
            "p3-photo-rgbf32",
            &p3,
            true,
        ),
        (
            "lut-photo-rgb8",
            "lut-photo-rgb16",
            "lut-photo-rgbf32",
            &rgb,
            false,
        ),
    ] {
        bench_with_samples(suite, Route::rgb(rgb8, Format::RGB_8), profile, &dst, |i| {
            (photo_f32(i) * 255.0).round() as u8
        });
        bench_with_samples(
            suite,
            Route::rgb(rgb16, Format::RGB_16),
            profile,
            &dst,
            |i| (photo_f32(i) * 65535.0).round() as u16,
        );
        let mut r = Route::rgb(rgbf32, Format::RGB_FLT);
        if is_mat {
            r = r.float_matrix();
        }
        bench_with_samples(suite, r, profile, &dst, photo_f32);
    }
    bench::<f32>(suite, Route::rgb("lut-rgbf32", Format::RGB_FLT), &rgb, &dst);
    bench::<u8>(
        suite,
        Route::cmyk("lut-cmyk8-rgb8", Format::CMYK_8, Format::RGB_8),
        &cmyk,
        &dst,
    );
    bench::<u16>(
        suite,
        Route::cmyk("lut-cmyk16-rgb16", Format::CMYK_16, Format::RGB_16),
        &cmyk,
        &dst,
    );
    bench::<f32>(
        suite,
        Route::cmyk("lut-cmykf32-rgbf32", Format::CMYK_FLT, Format::RGB_FLT),
        &cmyk,
        &dst,
    );
});
