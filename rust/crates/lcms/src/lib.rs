//! # lcms
//!
//! A pure-Rust, algorithm-for-algorithm port of
//! [Little CMS](https://github.com/mm2/Little-CMS) **2.20**, verified
//! bit-exact against the C library — which lives in `reference/lcms2` and is
//! compiled by the test-only `lcms-cref` crate as the differential oracle.
//!
//! Module layout mirrors the C source 1:1 (`pcs.rs` ↔ `cmspcs.c`, …);
//! `rust/docs/PORTING.md` maps each file to its parity gate.
//!
//! `#![forbid(unsafe_code)]` — including the table-driven half-float code.
//!
//! ## Cargo features
//!
//! - `math-zen` *(default)*: safe-Rust Arm Optimized Routines Full-FMA oracle
//!   for `pow`/`exp`/`exp2`/`ln`/`log2` (hardware FMA on `x86_64` AVX2+FMA3,
//!   `aarch64` NEON, and fused `wasm32` `+relaxed-simd`; fast non-FMA fallback
//!   on non-FMA ISAs) plus `libm` for the remaining functions.
//! - `precise-portable`: force IEEE-754 software FMA on non-FMA ISAs so
//!   `math-zen` produces bit-identical output on every target.
//! - `math-libm` / `math-rust`: pure-Rust `libm` or host-`std` math backends.
//! - `lcms2-api`: migration facade matching the `lcms2` crate (`lcms::lcms2`).
//! - `hdr`: opt-in ICC.1 CICP HDR transforms, 44-byte custom primaries,
//!   SMPTE ST 2094-50:2026 / ICC `'HAGC'` & ISO 22028-5 RWTMO (`lcms::hagc`),
//!   HDR Image `'meta'` (`CRWL`/`MDCV`/`CLL`/`CCV`), and Clause 8.7.1 HDR
//!   ColorSpace Profile authoring (default off).
//! - `little-cms-api`: C-shaped 1:1 parity surface (`lcms::*`).

#![forbid(unsafe_code)]

// Error traces link to this crate's sources in the repository.
whereat::define_at_crate_info!(path = "rust/crates/lcms/");

/// Declares a parity-layer struct that [`api`] also re-exports.
///
/// Its fields mirror the C struct and are `pub` only under `little-cms-api`
/// (the parity surface, where the differential tests poke at them). In the
/// default build every field is `pub(crate)`, so `lcms::api` users see a type
/// with no fields — C bookkeeping (`allocated`, `pool_used`, linked-list
/// `next`, fn pointers) stays internal while `&T` borrows stay zero-cost.
macro_rules! parity_struct {
    (
        $(#[$m:meta])*
        pub struct $name:ident {
            $( $(#[$fm:meta])* $fv:vis $f:ident : $t:ty ),* $(,)?
        }
    ) => {
        #[cfg(feature = "little-cms-api")]
        $(#[$m])*
        pub struct $name { $( $(#[$fm])* $fv $f: $t ),* }
        #[cfg(not(feature = "little-cms-api"))]
        $(#[$m])*
        pub struct $name { $( $(#[$fm])* pub(crate) $f: $t ),* }
    };
}

/// An `impl` block of parity-only methods on a type [`api`] re-exports:
/// `pub` under `little-cms-api`, `pub(crate)` otherwise (see
/// `parity_struct!`). Methods the api surface keeps go in a plain `impl`.
macro_rules! parity_impl {
    (
        impl $t:ty {
            $( $(#[$a:meta])* pub fn $name:ident $args:tt $(-> $ret:ty)? $body:block )*
        }
    ) => {
        #[cfg(feature = "little-cms-api")]
        impl $t { $( $(#[$a])* pub fn $name $args $(-> $ret)? $body )* }
        #[cfg(not(feature = "little-cms-api"))]
        #[allow(dead_code)]
        impl $t { $( $(#[$a])* pub(crate) fn $name $args $(-> $ret)? $body )* }
    };
}

#[cfg(feature = "little-cms-api")]
pub mod alpha;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod alpha;
pub mod api;
#[cfg(feature = "little-cms-api")]
pub mod cam02;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod cam02;
pub(crate) mod cancel;
#[cfg(feature = "little-cms-api")]
pub mod cgats;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod cgats;
#[cfg(feature = "hdr")]
pub(crate) mod cicp_hdr;
#[cfg(feature = "little-cms-api")]
pub mod context;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod context;
#[cfg(feature = "little-cms-api")]
pub mod err;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod err;
#[cfg(feature = "little-cms-api")]
pub mod fixed;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod fixed;
#[cfg(feature = "little-cms-api")]
pub mod gamma;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod gamma;
#[cfg(feature = "little-cms-api")]
pub mod gbd;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod gbd;
pub(crate) mod gmath;
#[cfg(feature = "hdr")]
pub mod hagc;
#[cfg(feature = "little-cms-api")]
pub mod half;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod half;
#[cfg(feature = "little-cms-api")]
pub mod half_tables;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod half_tables;
#[cfg(feature = "little-cms-api")]
pub mod intrp;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod intrp;
#[cfg(feature = "little-cms-api")]
pub mod io;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod io;
#[cfg(feature = "lcms2-api")]
pub mod lcms2;
#[cfg(feature = "little-cms-api")]
pub mod lut;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod lut;
#[cfg(feature = "little-cms-api")]
pub mod math;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod math;
#[cfg(all(
    feature = "math-zen",
    not(feature = "math-rust"),
    not(feature = "math-libm")
))]
pub(crate) mod math_zen;
#[cfg(all(
    feature = "math-zen",
    not(feature = "math-rust"),
    not(feature = "math-libm"),
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "wasm32"
    )
))]
pub(crate) mod math_zen_simd;
#[cfg(all(
    feature = "math-zen",
    not(feature = "math-rust"),
    not(feature = "math-libm")
))]
mod math_zen_tables;

/// Internal bridge for the test-only `lcms-cref` oracle crate so its
/// `math_abi` symbol interposition resolves `pow`/`exp`/`exp2`/`log`/`log2`
/// to `math_zen` whenever `math-zen` is the active provider in `lcms`.
/// Not part of the public API.
#[doc(hidden)]
pub mod __cref_math {
    #[inline(always)]
    pub fn pow(x: f64, y: f64) -> Option<f64> {
        #[cfg(all(
            feature = "math-zen",
            not(feature = "math-rust"),
            not(feature = "math-libm")
        ))]
        {
            Some(crate::math_zen::pow(x, y))
        }
        #[cfg(not(all(
            feature = "math-zen",
            not(feature = "math-rust"),
            not(feature = "math-libm")
        )))]
        {
            let _ = (x, y);
            None
        }
    }

    #[inline(always)]
    pub fn exp(x: f64) -> Option<f64> {
        #[cfg(all(
            feature = "math-zen",
            not(feature = "math-rust"),
            not(feature = "math-libm")
        ))]
        {
            Some(crate::math_zen::exp(x))
        }
        #[cfg(not(all(
            feature = "math-zen",
            not(feature = "math-rust"),
            not(feature = "math-libm")
        )))]
        {
            let _ = x;
            None
        }
    }

    #[inline(always)]
    pub fn exp2(x: f64) -> Option<f64> {
        #[cfg(all(
            feature = "math-zen",
            not(feature = "math-rust"),
            not(feature = "math-libm")
        ))]
        {
            Some(crate::math_zen::exp2(x))
        }
        #[cfg(not(all(
            feature = "math-zen",
            not(feature = "math-rust"),
            not(feature = "math-libm")
        )))]
        {
            let _ = x;
            None
        }
    }

    #[inline(always)]
    pub fn log(x: f64) -> Option<f64> {
        #[cfg(all(
            feature = "math-zen",
            not(feature = "math-rust"),
            not(feature = "math-libm")
        ))]
        {
            Some(crate::math_zen::log(x))
        }
        #[cfg(not(all(
            feature = "math-zen",
            not(feature = "math-rust"),
            not(feature = "math-libm")
        )))]
        {
            let _ = x;
            None
        }
    }

    #[inline(always)]
    pub fn log2(x: f64) -> Option<f64> {
        #[cfg(all(
            feature = "math-zen",
            not(feature = "math-rust"),
            not(feature = "math-libm")
        ))]
        {
            Some(crate::math_zen::log2(x))
        }
        #[cfg(not(all(
            feature = "math-zen",
            not(feature = "math-rust"),
            not(feature = "math-libm")
        )))]
        {
            let _ = x;
            None
        }
    }
}
#[cfg(feature = "little-cms-api")]
pub mod md5;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod md5;
#[cfg(feature = "little-cms-api")]
pub mod mtrx;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod mtrx;
#[cfg(feature = "little-cms-api")]
pub mod named;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod named;
#[cfg(feature = "little-cms-api")]
pub mod pcs;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod pcs;
mod spec;
mod spec_text;
// `types` + `signatures` are pure ICC vocabulary — POD structs and
// signature constants, no C-API functions. Always pub so the `api` and
// `lcms2` facades can name shared data types.
pub mod signatures;
#[cfg(feature = "little-cms-api")]
pub mod tagtypes;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod tagtypes;
pub mod types;
#[cfg(feature = "little-cms-api")]
pub mod wtpnt;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod wtpnt;

#[cfg(feature = "little-cms-api")]
pub mod cnvrt;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod cnvrt;
mod float_lut;
#[cfg(feature = "little-cms-api")]
pub mod io1;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod io1;
#[cfg(feature = "little-cms-api")]
pub mod opt;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod opt;
#[cfg(feature = "little-cms-api")]
pub mod pack;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod pack;
#[cfg(target_arch = "x86_64")]
mod packed_rgb_clut;
#[cfg(feature = "little-cms-api")]
pub mod profile;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod profile;
#[cfg(feature = "little-cms-api")]
pub mod ps2;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod ps2;
#[cfg(feature = "little-cms-api")]
pub mod sm;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod sm;
#[cfg(feature = "little-cms-api")]
pub mod virt;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod virt;
#[cfg(feature = "little-cms-api")]
pub mod xform;
#[cfg(not(feature = "little-cms-api"))]
#[allow(dead_code)]
pub(crate) mod xform;
