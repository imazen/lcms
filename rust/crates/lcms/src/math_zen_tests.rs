//! Accuracy (ULP vs 106-bit double-double reference) and IEEE-754 special-case
//! tests for [`crate::math_zen`].

use super::{DOMAIN_NAN, exp, exp2, fma_oracle, log, log2, nofma, pow};

// ---------------------------------------------------------------------------
// Independent pure-Rust double-double (~106-bit) reference evaluator
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Dd {
    hi: f64,
    lo: f64,
}

const LN2_DD: Dd = Dd {
    hi: f64::from_bits(0x3fe6_2e42_fefa_39ef),
    lo: f64::from_bits(0x3c7a_bc9e_3b39_803f),
};

const SPLIT: f64 = 134_217_729.0; // 2^27 + 1 (Veltkamp split)

impl Dd {
    const ZERO: Self = Self { hi: 0.0, lo: 0.0 };
    const ONE: Self = Self { hi: 1.0, lo: 0.0 };

    fn from_f64(x: f64) -> Self {
        Self { hi: x, lo: 0.0 }
    }

    fn two_sum(a: f64, b: f64) -> Self {
        let s = a + b;
        let bb = s - a;
        let e = (a - (s - bb)) + (b - bb);
        Self { hi: s, lo: e }
    }

    fn quick_two_sum(a: f64, b: f64) -> Self {
        let s = a + b;
        let e = b - (s - a);
        Self { hi: s, lo: e }
    }

    fn split(a: f64) -> (f64, f64) {
        let t = SPLIT * a;
        let hi = t - (t - a);
        let lo = a - hi;
        (hi, lo)
    }

    fn two_prod(a: f64, b: f64) -> Self {
        let p = a * b;
        let (a_hi, a_lo) = Self::split(a);
        let (b_hi, b_lo) = Self::split(b);
        let err = ((a_hi * b_hi - p) + a_hi * b_lo + a_lo * b_hi) + a_lo * b_lo;
        Self { hi: p, lo: err }
    }

    fn add(self, o: Self) -> Self {
        let s = Self::two_sum(self.hi, o.hi);
        let t = Self::two_sum(self.lo, o.lo);
        let c = s.lo + t.hi;
        let v = Self::quick_two_sum(s.hi, c);
        Self::quick_two_sum(v.hi, v.lo + t.lo)
    }

    fn sub(self, o: Self) -> Self {
        self.add(Self {
            hi: -o.hi,
            lo: -o.lo,
        })
    }

    fn mul(self, o: Self) -> Self {
        let p = Self::two_prod(self.hi, o.hi);
        let e = p.lo + (self.hi * o.lo + self.lo * o.hi);
        Self::quick_two_sum(p.hi, e)
    }

    fn mul_f64(self, b: f64) -> Self {
        let p = Self::two_prod(self.hi, b);
        let e = p.lo + self.lo * b;
        Self::quick_two_sum(p.hi, e)
    }

    fn div(self, o: Self) -> Self {
        let q1 = self.hi / o.hi;
        let r = self.sub(o.mul_f64(q1));
        let q2 = r.hi / o.hi;
        let r2 = r.sub(o.mul_f64(q2));
        let q3 = r2.hi / o.hi;
        let s = Self::quick_two_sum(q1, q2);
        s.add(Self::from_f64(q3))
    }

    fn ldexp(self, mut k: i32) -> Self {
        let mut r = self;
        while k > 1000 {
            let s = f64::from_bits((1023 + 1000u64) << 52);
            r = Self {
                hi: r.hi * s,
                lo: r.lo * s,
            };
            k -= 1000;
        }
        while k < -1000 {
            let s = f64::from_bits((1023 - 1000u64) << 52);
            r = Self {
                hi: r.hi * s,
                lo: r.lo * s,
            };
            k += 1000;
        }
        let s = f64::from_bits(((1023 + k) as u64) << 52);
        Self {
            hi: r.hi * s,
            lo: r.lo * s,
        }
    }
}

/// Independent 106-bit `ln(x)` for positive finite `x`.
fn dd_log(x: f64) -> Dd {
    assert!(x > 0.0 && x.is_finite());
    let mut bits = x.to_bits();
    let mut k: i32 = 0;
    if (bits >> 52) == 0 {
        bits = (x * f64::from_bits(0x4330_0000_0000_0000)).to_bits();
        k -= 52;
    }
    let exp_unbiased = ((bits >> 52) & 0x7ff) as i32 - 1023;
    k += exp_unbiased;
    let mut m = f64::from_bits((bits & 0x000f_ffff_ffff_ffff) | 0x3ff0_0000_0000_0000);
    // Reduce m into [sqrt(2)/2, sqrt(2)] so |(m-1)/(m+1)| <= 0.1716.
    if m > core::f64::consts::SQRT_2 {
        m *= 0.5;
        k += 1;
    }
    let md = Dd::from_f64(m);
    let t = md.sub(Dd::ONE).div(md.add(Dd::ONE));
    let t2 = t.mul(t);
    let mut term = t;
    let mut sum = Dd::ZERO;
    for n in 0..26u32 {
        let denom = Dd::from_f64((2 * n + 1) as f64);
        sum = sum.add(term.div(denom));
        term = term.mul(t2);
    }
    let ln_m = sum.mul_f64(2.0);
    ln_m.add(LN2_DD.mul_f64(k as f64))
}

/// Independent 106-bit `exp(z)` for finite `z` producing finite normal/subnormal result.
fn dd_exp(z: Dd) -> Dd {
    let kf = (z.hi / LN2_DD.hi).round();
    let k = kf as i32;
    let r = z.sub(LN2_DD.mul_f64(kf));
    let mut sum = Dd::ONE;
    let mut term = Dd::ONE;
    for n in 1..30u32 {
        term = term.mul(r).div(Dd::from_f64(n as f64));
        sum = sum.add(term);
    }
    sum.ldexp(k)
}

fn dd_exp2(x: f64) -> Dd {
    dd_exp(LN2_DD.mul_f64(x))
}

fn dd_log2(x: f64) -> Dd {
    dd_log(x).div(LN2_DD)
}

fn dd_pow(x: f64, y: f64) -> Dd {
    dd_exp(dd_log(x).mul_f64(y))
}

/// Harrison ULP error of `got` relative to high-precision `exact`.
fn ulp_err(got: f64, exact: Dd) -> f64 {
    if got == exact.hi && exact.lo == 0.0 {
        return 0.0;
    }
    let ab = exact.hi.abs();
    let e = ((ab.to_bits() >> 52) & 0x7ff) as i32;
    let mut ulp = if e > 52 {
        f64::from_bits(((e - 52) as u64) << 52)
    } else if e >= 1 {
        f64::from_bits(1u64 << (e - 1))
    } else {
        f64::from_bits(1)
    };
    // Exact power of two boundary: if exact value is strictly below 2^k in
    // magnitude, Harrison ULP spacing is half the upper interval spacing.
    if e > 53 && (ab.to_bits() & 0x000f_ffff_ffff_ffff) == 0 && (exact.hi.signum() * exact.lo) < 0.0
    {
        ulp *= 0.5;
    }
    ((got - exact.hi) - exact.lo).abs() / ulp
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 * (1.0 / 9_007_199_254_740_992.0)
    }
}

#[test]
fn pow_accuracy_double_double() {
    let mut rng = Rng(0x51a7_9c03_b4f2_1e09);
    let mut max_ulp = 0.0_f64;

    // Color-management exponents on [0, 1] + extended range.
    for &y in &[2.4, 1.0 / 2.4, 2.2, 1.0 / 2.2, 1.0 / 3.0, 1.8, 0.42, 7.0] {
        for _ in 0..5_000 {
            let x = 1e-6 + rng.unit() * 4.0;
            let got = pow(x, y);
            let exact = dd_pow(x, y);
            let err = ulp_err(got, exact);
            if err > max_ulp {
                max_ulp = err;
            }
        }
    }

    // Wide positive bases and positive/negative exponents staying normal.
    for _ in 0..20_000 {
        let exp_bits = 0x3eb0_0000_0000_0000u64 + (rng.next() % (40u64 << 52));
        let x = f64::from_bits(exp_bits);
        let y = rng.unit() * 40.0 - 20.0;
        let got = pow(x, y);
        if got.is_finite() && got > f64::MIN_POSITIVE * 1e6 && got < f64::MAX * 1e-6 {
            let exact = dd_pow(x, y);
            let err = ulp_err(got, exact);
            if err > max_ulp {
                max_ulp = err;
            }
        }
    }

    // Near x = 1 with large exponents (cancellation stress).
    for _ in 0..5_000 {
        let x = 1.0 + (rng.unit() - 0.5) * 1e-6;
        let y = (rng.unit() - 0.5) * 1e6;
        let got = pow(x, y);
        let exact = dd_pow(x, y);
        let err = ulp_err(got, exact);
        if err > max_ulp {
            max_ulp = err;
        }
    }

    assert!(
        max_ulp <= 0.55,
        "pow max ULP error {max_ulp:.6} exceeded 0.55 ULP bound"
    );
}

#[test]
fn exp_exp2_log_log2_accuracy_double_double() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut max_exp = 0.0_f64;
    let mut max_exp2 = 0.0_f64;
    let mut max_log = 0.0_f64;
    let mut max_log2 = 0.0_f64;

    for _ in 0..20_000 {
        // exp across [-700, 700]
        let x = (rng.unit() - 0.5) * 1400.0;
        max_exp = max_exp.max(ulp_err(exp(x), dd_exp(Dd::from_f64(x))));

        // exp2 across [-1000, 1000]
        let x2 = (rng.unit() - 0.5) * 2000.0;
        max_exp2 = max_exp2.max(ulp_err(exp2(x2), dd_exp2(x2)));

        // log and log2 across full normal range + near 1.0
        let lx = if rng.next() & 3 == 0 {
            1.0 + (rng.unit() - 0.5) * 0.2
        } else {
            f64::from_bits(0x0010_0000_0000_0000 + (rng.next() % (0x7fe0_0000_0000_0000)))
        };
        if lx != 1.0 {
            max_log = max_log.max(ulp_err(log(lx), dd_log(lx)));
            max_log2 = max_log2.max(ulp_err(log2(lx), dd_log2(lx)));
        }
    }

    assert!(max_exp <= 0.52, "exp max ULP {max_exp:.6} > 0.52");
    assert!(max_exp2 <= 0.52, "exp2 max ULP {max_exp2:.6} > 0.52");
    assert!(max_log <= 0.54, "log max ULP {max_log:.6} > 0.54");
    assert!(max_log2 <= 0.56, "log2 max ULP {max_log2:.6} > 0.56");
}

#[test]
fn special_cases_ieee754() {
    let snan = f64::from_bits(0x7ff0_0000_0000_0001);
    let qnan = f64::NAN;

    // pow IEEE-754 special cases
    assert_eq!(pow(1.0, qnan).to_bits(), 1.0_f64.to_bits());
    assert_eq!(pow(1.0, f64::INFINITY).to_bits(), 1.0_f64.to_bits());
    assert_eq!(pow(1.0, f64::NEG_INFINITY).to_bits(), 1.0_f64.to_bits());
    assert_eq!(pow(qnan, 0.0).to_bits(), 1.0_f64.to_bits());
    assert_eq!(pow(qnan, -0.0).to_bits(), 1.0_f64.to_bits());
    assert!(pow(snan, 0.0).is_nan());
    assert!(pow(1.0, snan).is_nan());
    assert_eq!(pow(-1.0, f64::INFINITY).to_bits(), 1.0_f64.to_bits());
    assert_eq!(pow(-1.0, f64::NEG_INFINITY).to_bits(), 1.0_f64.to_bits());
    assert_eq!(pow(0.0, 2.0).to_bits(), 0.0_f64.to_bits());
    assert_eq!(pow(-0.0, 2.0).to_bits(), 0.0_f64.to_bits());
    assert_eq!(pow(-0.0, 3.0).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(pow(0.0, -2.0).to_bits(), f64::INFINITY.to_bits());
    assert_eq!(pow(-0.0, -3.0).to_bits(), f64::NEG_INFINITY.to_bits());
    assert_eq!(pow(-0.0, -2.0).to_bits(), f64::INFINITY.to_bits());
    assert_eq!(
        pow(f64::NEG_INFINITY, 3.0).to_bits(),
        f64::NEG_INFINITY.to_bits()
    );
    assert_eq!(
        pow(f64::NEG_INFINITY, 2.0).to_bits(),
        f64::INFINITY.to_bits()
    );
    assert_eq!(pow(f64::NEG_INFINITY, -3.0).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(pow(f64::NEG_INFINITY, -2.0).to_bits(), 0.0_f64.to_bits());
    assert_eq!(pow(-2.0, 3.0).to_bits(), (-8.0_f64).to_bits());
    assert_eq!(pow(-2.0, 2.0).to_bits(), 4.0_f64.to_bits());
    assert_eq!(pow(-2.0, 0.5).to_bits(), DOMAIN_NAN.to_bits());
    assert_eq!(pow(0.5, f64::INFINITY).to_bits(), 0.0_f64.to_bits());
    assert_eq!(
        pow(0.5, f64::NEG_INFINITY).to_bits(),
        f64::INFINITY.to_bits()
    );
    assert_eq!(pow(2.0, f64::INFINITY).to_bits(), f64::INFINITY.to_bits());
    assert_eq!(pow(2.0, f64::NEG_INFINITY).to_bits(), 0.0_f64.to_bits());
    // Subnormal base & subnormal output
    assert_eq!(pow(f64::from_bits(1), 1.0).to_bits(), 1u64);
    assert_eq!(pow(2.0, -1074.0).to_bits(), 1u64);
    assert_eq!(pow(2.0, -1075.0).to_bits(), 0u64);
    assert_eq!(pow(-2.0, -1075.0).to_bits(), (-0.0_f64).to_bits());

    // exp / exp2 special cases
    assert_eq!(exp(0.0).to_bits(), 1.0_f64.to_bits());
    assert_eq!(exp(-0.0).to_bits(), 1.0_f64.to_bits());
    assert_eq!(exp(f64::NEG_INFINITY).to_bits(), 0.0_f64.to_bits());
    assert_eq!(exp(f64::INFINITY).to_bits(), f64::INFINITY.to_bits());
    assert!(exp(qnan).is_nan());
    assert_eq!(exp(1000.0).to_bits(), f64::INFINITY.to_bits());
    assert_eq!(exp(-1000.0).to_bits(), 0.0_f64.to_bits());
    assert_eq!(exp2(0.0).to_bits(), 1.0_f64.to_bits());
    assert_eq!(exp2(10.0).to_bits(), 1024.0_f64.to_bits());
    assert_eq!(exp2(-1074.0).to_bits(), 1u64);
    assert_eq!(exp2(-1075.0).to_bits(), 0u64);
    assert_eq!(exp2(1024.0).to_bits(), f64::INFINITY.to_bits());
    assert_eq!(exp2(f64::NEG_INFINITY).to_bits(), 0.0_f64.to_bits());
    assert_eq!(exp2(f64::INFINITY).to_bits(), f64::INFINITY.to_bits());
    assert!(exp2(qnan).is_nan());

    // log / log2 special cases
    assert_eq!(log(1.0).to_bits(), 0.0_f64.to_bits());
    assert_eq!(log(0.0).to_bits(), f64::NEG_INFINITY.to_bits());
    assert_eq!(log(-0.0).to_bits(), f64::NEG_INFINITY.to_bits());
    assert_eq!(log(f64::INFINITY).to_bits(), f64::INFINITY.to_bits());
    assert_eq!(log(-1.0).to_bits(), DOMAIN_NAN.to_bits());
    assert!(log(qnan).is_nan());
    assert_eq!(log2(1.0).to_bits(), 0.0_f64.to_bits());
    assert_eq!(log2(1024.0).to_bits(), 10.0_f64.to_bits());
    assert_eq!(log2(f64::from_bits(1)).to_bits(), (-1074.0_f64).to_bits());
    assert_eq!(log2(0.0).to_bits(), f64::NEG_INFINITY.to_bits());
    assert_eq!(log2(-0.0).to_bits(), f64::NEG_INFINITY.to_bits());
    assert_eq!(log2(f64::INFINITY).to_bits(), f64::INFINITY.to_bits());
    assert_eq!(log2(-1.0).to_bits(), DOMAIN_NAN.to_bits());
    assert!(log2(qnan).is_nan());
}

#[test]
fn hw_fma_matches_soft_fma_bit_exact() {
    let uses_fma_oracle = cfg!(any(
        feature = "precise-portable",
        target_arch = "aarch64",
        target_feature = "fma"
    )) || {
        #[cfg(target_arch = "x86_64")]
        {
            use archmage::SimdToken;
            archmage::X64V3Token::summon().is_some()
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            false
        }
    };
    if !uses_fma_oracle {
        return;
    }

    let mut rng = Rng(0x243f_6a88_85a3_08d3);

    // 1. pow: color exponents, wide bases, subnormals, overflow/underflow, near-1 cancellation
    let special_xs = [
        0.0,
        -0.0,
        1.0,
        -1.0,
        0.5,
        f64::from_bits(1),
        f64::MIN_POSITIVE,
        1.0 + 1e-16,
        1.0 - 1e-16,
        1e-300,
        1e300,
        f64::MAX,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];
    let special_ys = [
        0.0,
        -0.0,
        1.0,
        -1.0,
        2.4,
        1.0 / 2.4,
        1.0 / 3.0,
        -1074.0,
        1024.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];
    for &x in &special_xs {
        for &y in &special_ys {
            let hw = pow(x, y);
            let sw = fma_oracle::pow_fma_core::<fma_oracle::SoftFma>(x, y);
            assert_eq!(
                hw.to_bits(),
                sw.to_bits(),
                "pow special hw!=sw for ({x:?}, {y:?})"
            );
        }
    }
    for &y in &[2.4, 1.0 / 2.4, 2.2, 1.0 / 3.0, -0.75, 17.3] {
        for _ in 0..4_000 {
            let x = 1e-8 + rng.unit() * 4.0;
            assert_eq!(
                pow(x, y).to_bits(),
                fma_oracle::pow_fma_core::<fma_oracle::SoftFma>(x, y).to_bits(),
                "pow hw!=sw for ({:016x}, {:016x})",
                x.to_bits(),
                y.to_bits()
            );
        }
    }
    // Wide + subnormal + near-overflow pow
    for _ in 0..10_000 {
        let x = f64::from_bits(rng.next());
        let y = (rng.unit() - 0.5) * 60.0;
        let hw = pow(x, y);
        let sw = fma_oracle::pow_fma_core::<fma_oracle::SoftFma>(x, y);
        if hw.is_nan() && sw.is_nan() {
            assert_eq!(hw.to_bits(), sw.to_bits());
        } else {
            assert_eq!(
                hw.to_bits(),
                sw.to_bits(),
                "pow wide hw!=sw for ({:016x}, {:016x})",
                x.to_bits(),
                y.to_bits()
            );
        }
    }

    // 2. exp, exp2, log, log2: full range + near-1 + subnormals + special cases
    for _ in 0..20_000 {
        let xe = (rng.unit() - 0.5) * 1500.0;
        assert_eq!(
            exp(xe).to_bits(),
            fma_oracle::exp_fma_core::<fma_oracle::SoftFma>(xe).to_bits(),
            "exp hw!=sw for {:016x}",
            xe.to_bits()
        );

        let x2 = (rng.unit() - 0.5) * 2200.0;
        assert_eq!(
            exp2(x2).to_bits(),
            fma_oracle::exp2_fma_core::<fma_oracle::SoftFma>(x2).to_bits(),
            "exp2 hw!=sw for {:016x}",
            x2.to_bits()
        );

        let xl = match rng.next() & 3 {
            0 => 1.0 + (rng.unit() - 0.5) * 0.2,
            1 => f64::from_bits(1 + (rng.next() % (1u64 << 52))), // subnormals
            _ => f64::from_bits(0x0010_0000_0000_0000 + (rng.next() % 0x7fe0_0000_0000_0000)),
        };
        assert_eq!(
            log(xl).to_bits(),
            fma_oracle::log_fma_core::<fma_oracle::SoftFma>(xl).to_bits(),
            "log hw!=sw for {:016x}",
            xl.to_bits()
        );
        assert_eq!(
            log2(xl).to_bits(),
            fma_oracle::log2_fma_core::<fma_oracle::SoftFma>(xl).to_bits(),
            "log2 hw!=sw for {:016x}",
            xl.to_bits()
        );
    }
}

#[test]
fn nofma_fallback_accuracy_double_double() {
    let mut rng = Rng(0x1319_8a2e_0370_7344);
    let mut max_pow = 0.0_f64;
    let mut max_exp = 0.0_f64;
    let mut max_exp2 = 0.0_f64;
    let mut max_log = 0.0_f64;
    let mut max_log2 = 0.0_f64;

    for &y in &[2.4, 1.0 / 2.4, 2.2, 1.0 / 3.0] {
        for _ in 0..3_000 {
            let x = 1e-6 + rng.unit() * 4.0;
            max_pow = max_pow.max(ulp_err(nofma::pow_nofma(x, y), dd_pow(x, y)));
        }
    }
    for _ in 0..10_000 {
        let xe = (rng.unit() - 0.5) * 1400.0;
        max_exp = max_exp.max(ulp_err(nofma::exp_nofma(xe), dd_exp(Dd::from_f64(xe))));

        let x2 = (rng.unit() - 0.5) * 2000.0;
        max_exp2 = max_exp2.max(ulp_err(nofma::exp2_nofma(x2), dd_exp2(x2)));

        let xl = if rng.next() & 3 == 0 {
            1.0 + (rng.unit() - 0.5) * 0.2
        } else {
            f64::from_bits(0x0010_0000_0000_0000 + (rng.next() % 0x7fe0_0000_0000_0000))
        };
        if xl != 1.0 {
            max_log = max_log.max(ulp_err(nofma::log_nofma(xl), dd_log(xl)));
            max_log2 = max_log2.max(ulp_err(nofma::log2_nofma(xl), dd_log2(xl)));
        }
    }

    assert!(max_pow <= 0.55, "nofma pow max ULP {max_pow:.6} > 0.55");
    assert!(max_exp <= 0.52, "nofma exp max ULP {max_exp:.6} > 0.52");
    assert!(max_exp2 <= 0.52, "nofma exp2 max ULP {max_exp2:.6} > 0.52");
    assert!(max_log <= 0.54, "nofma log max ULP {max_log:.6} > 0.54");
    assert!(max_log2 <= 0.56, "nofma log2 max ULP {max_log2:.6} > 0.56");
}
