//! Safe wrappers over a compile-time-selectable math provider.
//!
//! Three providers, picked by Cargo feature:
//!
//! - **`math-zen`** (default) — table-driven `pow`, `exp`, `exp2`, `ln`, and
//!   `log2` ported from Arm Optimized Routines (safe Rust, Full-FMA canonical
//!   oracle on AVX2+FMA3, AArch64 NEON, and fused `wasm32` `+relaxed-simd`),
//!   plus the pure-Rust `libm` crate for the remaining functions. On non-FMA
//!   ISAs (pre-2013 x86-64 v1/v2, `i686`, non-relaxed `wasm128`, or unfused
//!   `wasm32` relaxed-simd), it falls back to a fast non-FMA path (<= 1 ULP
//!   on ~0.07% of inputs); opt into **`precise-portable`** to force IEEE-754
//!   software FMA (`libm::fma` / vectorized `magetypes` fused FMA) so every
//!   target reproduces the exact FMA oracle bits. The C oracle (`lcms-cref`)
//!   resolves its math calls to this provider too, so parity holds by
//!   construction.
//! - **`math-libm`** — the pure-Rust `libm` crate for every function.
//!   Deterministic on every host, slower on float transforms because
//!   `libm::pow` uses the table-less FreeBSD/Sun 2004 algorithm.
//! - **`math-rust`** — `f64` methods, which call the platform's math
//!   library. Fast on hosts with FMA-accelerated `libm`, but results follow
//!   the host.
//!
//! Features unify across a dependency graph, so several may be on at once:
//! explicit opt-ins win over the default — **`math-rust`** over
//! **`math-libm`** over **`math-zen`**.
//!
#![forbid(unsafe_code)]

// --- provider impls — one `mod imp` per feature -------------------------

#[cfg(feature = "math-rust")]
#[allow(
    dead_code,
    reason = "the full libm surface lcms2 calls, kept complete so a newly ported call site uses the glibc-exact wrapper instead of std"
)]
pub(super) mod imp {
    #[inline]
    pub fn cos(x: f64) -> f64 {
        x.cos()
    }
    #[inline]
    pub fn sin(x: f64) -> f64 {
        x.sin()
    }
    #[inline]
    pub fn tan(x: f64) -> f64 {
        x.tan()
    }
    #[inline]
    pub fn atan2(y: f64, x: f64) -> f64 {
        y.atan2(x)
    }
    #[inline]
    pub fn atan(x: f64) -> f64 {
        x.atan()
    }
    #[inline]
    pub fn asin(x: f64) -> f64 {
        x.asin()
    }
    #[inline]
    pub fn acos(x: f64) -> f64 {
        x.acos()
    }
    #[inline]
    pub fn hypot(x: f64, y: f64) -> f64 {
        x.hypot(y)
    }
    #[inline]
    pub fn fmod(x: f64, y: f64) -> f64 {
        x % y
    }
    #[inline]
    pub fn cbrt(x: f64) -> f64 {
        x.cbrt()
    }
    #[inline]
    pub fn log2(x: f64) -> f64 {
        x.log2()
    }
    #[inline]
    pub fn exp2(x: f64) -> f64 {
        x.exp2()
    }
    #[inline]
    pub fn expm1(x: f64) -> f64 {
        x.exp_m1()
    }
    #[inline]
    pub fn log1p(x: f64) -> f64 {
        x.ln_1p()
    }
    #[inline]
    pub fn pow(x: f64, y: f64) -> f64 {
        x.powf(y)
    }
    #[inline]
    pub fn exp(x: f64) -> f64 {
        x.exp()
    }
    #[inline]
    pub fn ln(x: f64) -> f64 {
        x.ln()
    }
    #[inline]
    pub fn log10(x: f64) -> f64 {
        x.log10()
    }
    #[inline]
    pub fn atanh(x: f64) -> f64 {
        x.atanh()
    }
    #[inline]
    pub fn acosh(x: f64) -> f64 {
        x.acosh()
    }
    /// `sin_cos` — `f64::sin_cos` is the fused libcall when the stdlib
    /// provides it; falls back to separate sin/cos otherwise.
    #[inline]
    pub fn sin_cos(x: f64) -> (f64, f64) {
        x.sin_cos()
    }
}

/// `math-libm` — the pure-Rust `libm` crate: C99 math with no libm
/// dependency. Deterministic on every platform by construction — the
/// same input produces the same bits everywhere. Diverges from the
/// system-libm oracle wherever libm's approximation differs (the
/// correctly-rounded glibc fns on 2.39+ mostly match; musl/fdlibm and
/// MSVCRT diverge more).
#[cfg(all(not(feature = "math-rust"), feature = "math-libm"))]
#[allow(
    dead_code,
    reason = "the full libm surface lcms2 calls, kept complete so a newly ported call site uses the glibc-exact wrapper instead of std"
)]
pub(super) mod imp {
    #[inline]
    pub fn cos(x: f64) -> f64 {
        libm::cos(x)
    }
    #[inline]
    pub fn sin(x: f64) -> f64 {
        libm::sin(x)
    }
    #[inline]
    pub fn tan(x: f64) -> f64 {
        libm::tan(x)
    }
    #[inline]
    pub fn atan2(y: f64, x: f64) -> f64 {
        libm::atan2(y, x)
    }
    #[inline]
    pub fn atan(x: f64) -> f64 {
        libm::atan(x)
    }
    #[inline]
    pub fn asin(x: f64) -> f64 {
        libm::asin(x)
    }
    #[inline]
    pub fn acos(x: f64) -> f64 {
        libm::acos(x)
    }
    #[inline]
    pub fn hypot(x: f64, y: f64) -> f64 {
        libm::hypot(x, y)
    }
    #[inline]
    pub fn fmod(x: f64, y: f64) -> f64 {
        libm::fmod(x, y)
    }
    #[inline]
    pub fn cbrt(x: f64) -> f64 {
        libm::cbrt(x)
    }
    #[inline]
    pub fn log2(x: f64) -> f64 {
        libm::log2(x)
    }
    #[inline]
    pub fn exp2(x: f64) -> f64 {
        libm::exp2(x)
    }
    #[inline]
    pub fn expm1(x: f64) -> f64 {
        libm::expm1(x)
    }
    #[inline]
    pub fn log1p(x: f64) -> f64 {
        libm::log1p(x)
    }
    #[inline]
    pub fn pow(x: f64, y: f64) -> f64 {
        libm::pow(x, y)
    }
    #[inline]
    pub fn exp(x: f64) -> f64 {
        libm::exp(x)
    }
    #[inline]
    pub fn ln(x: f64) -> f64 {
        libm::log(x)
    }
    #[inline]
    pub fn log10(x: f64) -> f64 {
        libm::log10(x)
    }
    #[inline]
    pub fn atanh(x: f64) -> f64 {
        libm::atanh(x)
    }
    #[inline]
    pub fn acosh(x: f64) -> f64 {
        libm::acosh(x)
    }
    /// `sincos` — libm computes `sin`/`cos` independently (no fused
    /// kernel), matching neither GCC's merged `sincos` codegen nor
    /// Apple's `__sincos` — but deterministic.
    #[inline]
    pub fn sin_cos(x: f64) -> (f64, f64) {
        libm::sincos(x)
    }
}

#[cfg(all(
    not(feature = "math-rust"),
    not(feature = "math-libm"),
    feature = "math-zen"
))]
#[allow(
    dead_code,
    reason = "the full libm surface lcms2 calls, kept complete so a newly ported call site uses the glibc-exact wrapper instead of std"
)]
pub(super) mod imp {
    // `math-zen`: table-driven `pow`/`exp`/`exp2`/`ln`/`log2` ported from Arm
    // Optimized Routines (Full-FMA canonical oracle; fast non-FMA fallback on
    // non-FMA ISAs unless `precise-portable` is enabled), plus the pure-Rust
    // `libm` crate for the remaining functions.
    #[inline]
    pub fn cos(x: f64) -> f64 {
        libm::cos(x)
    }
    #[inline]
    pub fn sin(x: f64) -> f64 {
        libm::sin(x)
    }
    #[inline]
    pub fn tan(x: f64) -> f64 {
        libm::tan(x)
    }
    #[inline]
    pub fn atan2(y: f64, x: f64) -> f64 {
        libm::atan2(y, x)
    }
    #[inline]
    pub fn atan(x: f64) -> f64 {
        libm::atan(x)
    }
    #[inline]
    pub fn asin(x: f64) -> f64 {
        libm::asin(x)
    }
    #[inline]
    pub fn acos(x: f64) -> f64 {
        libm::acos(x)
    }
    #[inline]
    pub fn hypot(x: f64, y: f64) -> f64 {
        libm::hypot(x, y)
    }
    #[inline]
    pub fn fmod(x: f64, y: f64) -> f64 {
        libm::fmod(x, y)
    }
    #[inline]
    pub fn cbrt(x: f64) -> f64 {
        libm::cbrt(x)
    }
    #[inline]
    pub fn log2(x: f64) -> f64 {
        crate::math_zen::log2(x)
    }
    #[inline]
    pub fn exp2(x: f64) -> f64 {
        crate::math_zen::exp2(x)
    }
    #[inline]
    pub fn expm1(x: f64) -> f64 {
        libm::expm1(x)
    }
    #[inline]
    pub fn log1p(x: f64) -> f64 {
        libm::log1p(x)
    }
    #[inline]
    pub fn pow(x: f64, y: f64) -> f64 {
        crate::math_zen::pow(x, y)
    }
    #[inline]
    pub fn exp(x: f64) -> f64 {
        crate::math_zen::exp(x)
    }
    #[inline]
    pub fn ln(x: f64) -> f64 {
        crate::math_zen::log(x)
    }
    #[inline]
    pub fn log10(x: f64) -> f64 {
        libm::log10(x)
    }
    #[inline]
    pub fn atanh(x: f64) -> f64 {
        libm::atanh(x)
    }
    #[inline]
    pub fn acosh(x: f64) -> f64 {
        libm::acosh(x)
    }
    #[inline]
    pub fn sin_cos(x: f64) -> (f64, f64) {
        libm::sincos(x)
    }
}

#[cfg(not(any(feature = "math-rust", feature = "math-libm", feature = "math-zen")))]
compile_error!("lcms: select a math provider: math-rust | math-libm | math-zen");

pub(crate) use imp::*;
