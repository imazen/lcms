//! `how-far` integration in `lcms::api`: cancellation and progress for plan
//! building and transforms.
//!
//! - The `*_with_pulse` transforms write exactly what the plain methods
//!   write, for packed, strided, planar and parallel layouts.
//! - A pulse stops plan building from inside the CLUT sampling, and the
//!   next build on the same thread is unaffected.
//! - Cancellation latency: the longest stretch without a check, measured on
//!   the slowest plans. The 20 ms bound applies to optimized builds
//!   (`just pulse-latency`); unoptimized test builds check count > 10 and a
//!   loose `total / 4` bound so shared CI runners don't flake.

use lcms::api::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn testbed(name: &str) -> Profile {
    let p = format!(
        "{}/../../../reference/lcms2/testbed/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    Profile::open(&std::fs::read(&p).unwrap_or_else(|e| panic!("testbed profile {p}: {e}")))
        .unwrap()
}

/// A stop token that records when it was checked and fires after
/// `fire_after` checks (`u64::MAX`: never).
struct Watch {
    checks: AtomicU64,
    fire_after: u64,
    times: Mutex<Vec<Instant>>,
}
impl Watch {
    fn new(fire_after: u64) -> Arc<Watch> {
        Arc::new(Watch {
            checks: AtomicU64::new(0),
            fire_after,
            times: Mutex::new(Vec::new()),
        })
    }
    fn checks(&self) -> u64 {
        self.checks.load(Ordering::Relaxed)
    }
}
impl Stop for Watch {
    fn check(&self) -> std::result::Result<(), StopReason> {
        self.times.lock().unwrap().push(Instant::now());
        let n = self.checks.fetch_add(1, Ordering::Relaxed) + 1;
        if n > self.fire_after {
            Err(StopReason::Cancelled)
        } else {
            Ok(())
        }
    }
    fn may_stop(&self) -> bool {
        true
    }
}
/// Owned, so `StopOnly::new` (and so `Pulse::share`) accepts it.
struct Shared(Arc<Watch>);
impl Stop for Shared {
    fn check(&self) -> std::result::Result<(), StopReason> {
        self.0.check()
    }
    fn may_stop(&self) -> bool {
        true
    }
}

fn pixels(n: usize, channels: usize) -> Vec<u8> {
    let mut s = 0x1357_9bdfu32;
    (0..n * channels)
        .map(|_| {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (s >> 24) as u8
        })
        .collect()
}

// -- transforms --------------------------------------------------------------

#[test]
fn pulse_transforms_match_plain_transforms() {
    let src = testbed("test1.icc");
    let plan = Plan::new(&src, &Profile::srgb(), Format::CMYK_8, Format::RGB_8).unwrap();
    // More than two chunks, and a partial last one.
    let n = 40_000;
    let input = pixels(n, 4);
    let mut want = vec![0u8; n * 3];
    plan.transform(&input, &mut want);

    let mut got = vec![0u8; n * 3];
    plan.transform_with_pulse(&input, &mut got, &NoPulse)
        .unwrap();
    assert!(got == want, "transform_with_pulse");

    let mut got = vec![0u8; n * 3];
    let watch = Watch::new(u64::MAX);
    plan.apply_par_with_pulse(&input, &mut got, 3, &StopOnly::new(Shared(watch.clone())))
        .unwrap();
    assert!(got == want, "apply_par_with_pulse");
    assert!(watch.checks() >= 3, "each worker checks");

    // Planar packed transform matches plain and chunks through apply_strided.
    let planar_plan = Plan::new(
        &src,
        &Profile::srgb(),
        Format::CMYK_8.planar(),
        Format::RGB_8.planar(),
    )
    .unwrap();
    let mut planar_want = vec![0u8; n * 3];
    planar_plan.transform(&input, &mut planar_want);
    let mut planar_got = vec![0u8; n * 3];
    let planar_watch = Watch::new(u64::MAX);
    planar_plan
        .transform_with_pulse(
            &input,
            &mut planar_got,
            &StopOnly::new(Shared(planar_watch.clone())),
        )
        .unwrap();
    assert!(planar_got == planar_want, "planar transform_with_pulse");
    assert!(planar_watch.checks() >= 3, "planar runs in multiple chunks");

    // Mixed planar input -> interleaved output.
    let mixed_plan = Plan::new(
        &src,
        &Profile::srgb(),
        Format::CMYK_8.planar(),
        Format::RGB_8,
    )
    .unwrap();
    let mut mixed_want = vec![0u8; n * 3];
    mixed_plan.transform(&input, &mut mixed_want);
    let mut mixed_got = vec![0u8; n * 3];
    mixed_plan
        .transform_with_pulse(&input, &mut mixed_got, &NoPulse)
        .unwrap();
    assert!(mixed_got == mixed_want, "mixed planar->packed");

    // Strided with row padding, bands of several rows.
    let (w, h) = (300usize, 150usize);
    let (si, so) = (w * 4 + 13, w * 3 + 5);
    let input = pixels(si * h / 4 + 1, 4);
    let mut want = vec![0xAAu8; so * h];
    plan.apply_strided(&mut plan.scratch(), &input, si, &mut want, so, w, h);
    let mut got = vec![0xAAu8; so * h];
    plan.apply_strided_with_pulse(
        &mut plan.scratch(),
        &input,
        si,
        &mut got,
        so,
        w,
        h,
        &NoPulse,
    )
    .unwrap();
    assert!(got == want, "apply_strided_with_pulse");
}

#[test]
fn pulse_strided_planar_matches_plain() {
    let srgb = Profile::srgb();
    let planar_in = Format::RGB_8.planar();
    let planar_out = Format::RGB_16.planar();
    let plan = Plan::new(&srgb, &srgb, planar_in, planar_out).unwrap();
    // Wide enough that a band is 16 rows, tall enough for several bands.
    let (w, h) = (1024usize, 70usize);
    let (si, so) = (w + 8, 2 * w + 6);
    let input = pixels(si * h * 3, 1);
    let mut want = vec![0u8; so * h * 3];
    plan.apply_strided(&mut plan.scratch(), &input, si, &mut want, so, w, h);
    let mut got = vec![0u8; so * h * 3];
    plan.apply_strided_with_pulse(
        &mut plan.scratch(),
        &input,
        si,
        &mut got,
        so,
        w,
        h,
        &NoPulse,
    )
    .unwrap();
    assert!(got == want, "planar banding keeps plane offsets");
}

#[test]
fn transform_stops_at_a_chunk_boundary() {
    let plan = Plan::new(
        &Profile::srgb(),
        &Profile::srgb(),
        Format::RGB_8,
        Format::BGR_8,
    )
    .unwrap();
    let n = 100_000;
    // Non-zero channels so every written pixel is distinct from zeroed output.
    let input: Vec<u8> = pixels(n, 3).into_iter().map(|b| b.max(1)).collect();
    let mut want = vec![0u8; n * 3];
    plan.transform(&input, &mut want);

    let mut out = vec![0u8; n * 3];
    // Check 1 is before the first pixel; checks 2.. follow each chunk.
    let watch = Watch::new(2);
    let err = plan
        .transform_with_pulse(&input, &mut out, &StopOnly::new(Shared(watch.clone())))
        .unwrap_err();
    assert_eq!(
        err.error().kind(),
        ErrorKind::Cancelled(StopReason::Cancelled)
    );
    assert_eq!(watch.checks(), 3);
    // A strict non-empty prefix was written and matches plain output; suffix is untouched.
    let written = out
        .as_chunks::<3>()
        .0
        .iter()
        .take_while(|&&px| px != [0, 0, 0])
        .count();
    assert!(written > 0 && written < n, "written={written}, n={n}");
    assert!(out[..written * 3] == want[..written * 3]);
    assert!(out[written * 3..].iter().all(|&b| b == 0));

    // Same for planar format: stops mid-image across all planes.
    let planar = Plan::new(
        &Profile::srgb(),
        &Profile::srgb(),
        Format::RGB_8.planar(),
        Format::RGB_8.planar(),
    )
    .unwrap();
    let mut planar_want = vec![0u8; n * 3];
    planar.transform(&input, &mut planar_want);
    let mut planar_out = vec![0u8; n * 3];
    let pwatch = Watch::new(2);
    let err = planar
        .transform_with_pulse(
            &input,
            &mut planar_out,
            &StopOnly::new(Shared(pwatch.clone())),
        )
        .unwrap_err();
    assert_eq!(
        err.error().kind(),
        ErrorKind::Cancelled(StopReason::Cancelled)
    );
    assert_eq!(pwatch.checks(), 3);
    let pwritten = planar_out[..n].iter().take_while(|&&b| b != 0).count();
    assert!(pwritten > 0 && pwritten < n, "pwritten={pwritten}, n={n}");
    for plane in 0..3 {
        let base = plane * n;
        assert!(planar_out[base..base + pwritten] == planar_want[base..base + pwritten]);
        assert!(
            planar_out[base + pwritten..base + n]
                .iter()
                .all(|&b| b == 0)
        );
    }
}

#[test]
fn empty_and_single_thread_pulse_checks_once() {
    let packed = Plan::new(
        &Profile::srgb(),
        &Profile::srgb(),
        Format::RGB_8,
        Format::RGB_8,
    )
    .unwrap();
    let planar = Plan::new(
        &Profile::srgb(),
        &Profile::srgb(),
        Format::RGB_8.planar(),
        Format::RGB_8.planar(),
    )
    .unwrap();

    // n == 0: one initial check, no pulse_step.
    for plan in [&packed, &planar] {
        let w = Watch::new(u64::MAX);
        plan.transform_with_pulse(&[], &mut [], &StopOnly::new(Shared(w.clone())))
            .unwrap();
        assert_eq!(w.checks(), 1);
    }

    // apply_par_with_pulse with threads <= 1 or n <= 1 delegates without double-checking.
    let w = Watch::new(u64::MAX);
    packed
        .apply_par_with_pulse(&[], &mut [], 1, &StopOnly::new(Shared(w.clone())))
        .unwrap();
    assert_eq!(w.checks(), 1);

    let w = Watch::new(u64::MAX);
    let mut out = [0u8; 3];
    packed
        .apply_par_with_pulse(
            &[10, 20, 30],
            &mut out,
            4,
            &StopOnly::new(Shared(w.clone())),
        )
        .unwrap();
    // 1 initial check + 1 step after the single pixel (not 2 initial checks).
    assert_eq!(w.checks(), 2);

    let w = Watch::new(u64::MAX);
    packed
        .apply_par_with_pulse(
            &[10, 20, 30],
            &mut out,
            1,
            &StopOnly::new(Shared(w.clone())),
        )
        .unwrap();
    assert_eq!(w.checks(), 2);
}

#[test]
fn reentrant_plan_build_inside_pulse_callback() {
    struct Reentrant {
        nested_ok: AtomicU64,
    }
    impl Stop for Reentrant {
        fn check(&self) -> std::result::Result<(), StopReason> {
            // Re-enter with &NoPulse (isolated scope) and with a fresh pulse;
            // neither may panic on RefCell borrow or inherit an outer stop.
            if self.nested_ok.load(Ordering::Relaxed) == 0 {
                let p = Plan::new(
                    &Profile::srgb(),
                    &Profile::lab4(),
                    Format::RGB_8,
                    Format::LAB_16,
                )
                .unwrap();
                let _ = p.input_format();
                let inner_w = Watch::new(u64::MAX);
                Plan::with_options_with_pulse(
                    &Profile::srgb(),
                    &Profile::lab4(),
                    Format::RGB_8,
                    Format::LAB_16,
                    &PlanOptions::new(),
                    &StopOnly::new(Shared(inner_w.clone())),
                )
                .unwrap();
                assert!(inner_w.checks() >= 2);
                self.nested_ok.store(1, Ordering::Relaxed);
            }
            Ok(())
        }
        fn may_stop(&self) -> bool {
            true
        }
    }
    let re = Arc::new(Reentrant {
        nested_ok: AtomicU64::new(0),
    });
    struct Wrap(Arc<Reentrant>);
    impl Stop for Wrap {
        fn check(&self) -> std::result::Result<(), StopReason> {
            self.0.check()
        }
        fn may_stop(&self) -> bool {
            true
        }
    }
    let a = testbed("test1.icc");
    let b = testbed("test2.icc");
    Plan::with_options_with_pulse(
        &a,
        &b,
        Format::CMYK_8,
        Format::CMYK_8,
        &PlanOptions::new().intent(Intent::PreserveKPlanePerceptual),
        &StopOnly::new(Wrap(re.clone())),
    )
    .unwrap();
    assert_eq!(re.nested_ok.load(Ordering::Relaxed), 1);
}

// -- plan building -------------------------------------------------------------

/// The slow links measured on dev (release): K-plane preservation 129 ms,
/// soft proofing with gamut check 206 ms.
/// A named plan build that takes the pulse to check.
type Build = (&'static str, Box<dyn Fn(&dyn Pulse) -> Result<Plan>>);

/// Profiles open before the timed builds, so parsing doesn't count as a
/// stretch without checks.
fn slow_builds() -> Vec<Build> {
    let (cmyk1, cmyk2, rgb) = (
        testbed("test1.icc"),
        testbed("test2.icc"),
        testbed("test5.icc"),
    );
    let (a, b) = (cmyk1, cmyk2.clone());
    let cmyk = cmyk2;
    vec![
        (
            "CMYK->CMYK black-preserving K-plane",
            Box::new(move |p: &dyn Pulse| {
                Plan::with_options_with_pulse(
                    &a,
                    &b,
                    Format::CMYK_8,
                    Format::CMYK_8,
                    &PlanOptions::new().intent(Intent::PreserveKPlanePerceptual),
                    p,
                )
            }),
        ),
        (
            "RGB->sRGB proofing on CMYK with gamut check",
            Box::new(move |p: &dyn Pulse| {
                Plan::proofing_with_options_with_pulse(
                    &rgb,
                    &Profile::srgb(),
                    &cmyk,
                    Format::RGB_8,
                    Format::RGB_8,
                    Intent::RelativeColorimetric,
                    &PlanOptions::new().flags(flags::SOFT_PROOFING | flags::GAMUT_CHECK),
                    p,
                )
            }),
        ),
    ]
}

/// The longest stretch without a check: from the start to the first check,
/// between checks, and from the last check to the return.
fn max_gap(start: Instant, times: &[Instant], end: Instant) -> Duration {
    let mut all = Vec::with_capacity(times.len() + 2);
    all.push(start);
    all.extend_from_slice(times);
    all.push(end);
    all.windows(2).map(|w| w[1] - w[0]).max().unwrap()
}

/// 20 ms is the cancellation target for optimized builds. Unoptimized
/// builds run 10-100x slower and may run on noisy shared CI VMs, so there
/// the bound is a loose `total / 4` (25%) alongside `checks > 10`.
fn latency_bound(total: Duration) -> Duration {
    if cfg!(debug_assertions) {
        total / 4
    } else {
        Duration::from_millis(20)
    }
}

#[test]
fn plan_building_checks_often_enough() {
    for (name, build) in slow_builds() {
        let watch = Watch::new(u64::MAX);
        let pulse = StopOnly::new(Shared(watch.clone()));
        let start = Instant::now();
        build(&pulse).unwrap_or_else(|e| panic!("{name}: {e}"));
        let end = Instant::now();
        let times = watch.times.lock().unwrap().clone();
        let gap = max_gap(start, &times, end);
        println!(
            "{name}: {:?} total, {} checks, longest gap {gap:?}",
            end - start,
            times.len()
        );
        assert!(times.len() > 10, "{name}: sampled without checks");
        let bound = latency_bound(end - start);
        assert!(
            gap <= bound,
            "{name}: {gap:?} without a check (bound {bound:?})"
        );
    }
}

#[test]
fn plan_building_stops_mid_sampling_and_recovers() {
    for (name, build) in slow_builds() {
        // Fire well inside the sampling, then confirm the stop surfaced
        // promptly and as Cancelled.
        let watch = Watch::new(20);
        let pulse = StopOnly::new(Shared(watch.clone()));
        let err = build(&pulse).expect_err(name);
        let returned = Instant::now();
        assert_eq!(
            err.error().kind(),
            ErrorKind::Cancelled(StopReason::Cancelled),
            "{name}: {err}"
        );
        let fired = watch.times.lock().unwrap()[20];
        // The scope is gone: the same build with no pulse succeeds. Its
        // duration sets the unoptimized-build bound.
        let start = Instant::now();
        build(&NoPulse).unwrap_or_else(|e| panic!("{name} after a cancel: {e}"));
        let bound = latency_bound(start.elapsed());
        assert!(
            returned - fired <= bound,
            "{name}: returned {:?} after the stop (bound {bound:?})",
            returned - fired
        );
    }
}

#[test]
fn direct_rgb16_can_stop_during_curve_build_and_recover() {
    let xy = |x, y| CiexyY { x, y, Y: 1.0 };
    let primaries = CiexyYTriple {
        Red: xy(0.68, 0.32),
        Green: xy(0.265, 0.69),
        Blue: xy(0.15, 0.06),
    };
    let curve = ToneCurve::gamma(2.2).unwrap();
    let src = Profile::rgb(&D65, &primaries, [&curve; 3]).unwrap();
    let dst = Profile::srgb();
    let build = |pulse: &dyn Pulse| {
        Plan::with_options_with_pulse(
            &src,
            &dst,
            Format::RGB_16,
            Format::RGB_16,
            &PlanOptions::new().direct_rgb16(true),
            pulse,
        )
    };
    let pulse = StopOnly::new(Shared(Watch::new(25)));
    assert_eq!(
        build(&pulse).unwrap_err().error().kind(),
        ErrorKind::Cancelled(StopReason::Cancelled)
    );
    build(&NoPulse).unwrap();
}

#[test]
fn borrowed_stop_is_checked_before_building() {
    struct Fired;
    impl Stop for Fired {
        fn check(&self) -> std::result::Result<(), StopReason> {
            Err(StopReason::TimedOut)
        }
    }
    let fired = Fired;
    // Not shareable: checked before and after the build only.
    let pulse = StopOnly::borrowed(&fired);
    let err = Plan::with_options_with_pulse(
        &Profile::srgb(),
        &Profile::lab4(),
        Format::RGB_8,
        Format::LAB_DBL,
        &PlanOptions::new(),
        &pulse,
    )
    .unwrap_err();
    assert_eq!(
        err.error().kind(),
        ErrorKind::Cancelled(StopReason::TimedOut)
    );

    // multiprofile_with_options_with_pulse also honours the pulse.
    let err = Plan::multiprofile_with_options_with_pulse(
        &[&Profile::srgb(), &Profile::lab4()],
        Format::RGB_8,
        Format::LAB_DBL,
        &PlanOptions::new(),
        &pulse,
    )
    .unwrap_err();
    assert_eq!(
        err.error().kind(),
        ErrorKind::Cancelled(StopReason::TimedOut)
    );
}

#[test]
fn errors_carry_a_trace_and_classify() {
    let err = Profile::open(b"short").at().unwrap_err();
    assert!(err.frame_count() >= 2, "at!() + .at() record frames");
    assert_eq!(err.error().as_stop_reason(), None);
    let stop: Error = StopReason::Cancelled.into();
    assert_eq!(stop.as_stop_reason(), Some(StopReason::Cancelled));
}
