//! `how-far` integration in `lcms::api`: cancellation and progress for plan
//! building and transforms.
//!
//! - The `*_with_pulse` transforms write exactly what the plain methods
//!   write, for packed, strided, planar and parallel layouts.
//! - A pulse stops plan building from inside the CLUT sampling, and the
//!   next build on the same thread is unaffected.
//! - Cancellation latency: the longest stretch without a check, measured on
//!   the slowest plans. The 20 ms bound applies to optimized builds
//!   (`just pulse-latency`); unoptimized test builds get a looser bound
//!   that still catches a missing checkpoint.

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
    let n = 2 * PULSE_PIXELS + 777;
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
    let n = 4 * PULSE_PIXELS;
    let input = pixels(n, 3);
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
    // Two chunks were written, the rest untouched.
    let mut want = vec![0u8; 2 * PULSE_PIXELS * 3];
    plan.transform(&input[..2 * PULSE_PIXELS * 3], &mut want);
    assert!(out[..want.len()] == want[..]);
    assert!(out[want.len()..].iter().all(|&b| b == 0));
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
                Plan::with_options(
                    &a,
                    &b,
                    Format::CMYK_8,
                    Format::CMYK_8,
                    &PlanOptions::new()
                        .intent(Intent::PreserveKPlanePerceptual)
                        .pulse(p),
                )
            }),
        ),
        (
            "RGB->sRGB proofing on CMYK with gamut check",
            Box::new(move |p: &dyn Pulse| {
                Plan::proofing_with_options(
                    &rgb,
                    &Profile::srgb(),
                    &cmyk,
                    Format::RGB_8,
                    Format::RGB_8,
                    Intent::RelativeColorimetric,
                    &PlanOptions::new()
                        .flags(flags::SOFT_PROOFING | flags::GAMUT_CHECK)
                        .pulse(p),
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
/// builds run 10-100x slower depending on the target, so there the bound is
/// relative: no stretch may exceed 5% of the build. Measured debug gaps are
/// 1.6-2.7% of the build; the missing curve-inversion check found during
/// development was 8.5% (19 of 222 ms).
fn latency_bound(total: Duration) -> Duration {
    if cfg!(debug_assertions) {
        total / 20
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
    let err = Plan::with_options(
        &Profile::srgb(),
        &Profile::lab4(),
        Format::RGB_8,
        Format::LAB_DBL,
        &PlanOptions::new().pulse(&pulse),
    )
    .unwrap_err();
    assert_eq!(
        err.error().kind(),
        ErrorKind::Cancelled(StopReason::TimedOut)
    );
}

#[test]
fn errors_carry_a_trace_and_classify() {
    let err = Profile::open(b"short").unwrap_err();
    assert!(err.frame_count() >= 1, "at!() records the failing call");
    assert_eq!(how_far::AsStopReason::as_stop_reason(err.error()), None);
    let stop: Error = StopReason::Cancelled.into();
    assert_eq!(
        how_far::AsStopReason::as_stop_reason(&stop),
        Some(StopReason::Cancelled)
    );
}
