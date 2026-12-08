# <img src="https://raw.githubusercontent.com/imazen/lcms/main/assets/icon.svg" width="32" height="32" align="absmiddle" alt=""> lcms

<!-- crates.io:skip-start -->
[![CI](https://img.shields.io/github/actions/workflow/status/imazen/lcms/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/imazen/lcms/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/lcms?style=flat-square)](https://crates.io/crates/lcms)
[![docs.rs](https://img.shields.io/docsrs/lcms/latest?style=flat-square)](https://docs.rs/lcms/latest/lcms/)
[![deps.rs](https://deps.rs/crate/lcms/latest/status.svg?style=flat-square)](https://deps.rs/crate/lcms)
[![MSRV](https://img.shields.io/badge/MSRV-1.89-52525b?style=flat-square)](https://github.com/imazen/lcms/blob/main/rust/crates/lcms/Cargo.toml)
<!-- crates.io:skip-end -->

<a href="#license--support">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://www.imazen.io/badges/lcms-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://www.imazen.io/badges/lcms-light.svg">
    <img alt="Imazen-Supported Tier 1 | 100% Safe Rust | API Semver Evolving | Linux/Mac/Win · x86/ARM/WASM | MIT OR Apache-2.0" src="https://www.imazen.io/badges/lcms.svg">
  </picture>
</a>

Color management in safe Rust: read, build and write ICC profiles, and
convert pixels between color spaces. `lcms` is a port of
[Little CMS](https://github.com/mm2/Little-CMS) 2.20 that reproduces its
output bit for bit by default, with opt-in ICC.1 specification modes.

- **Little CMS results.** The default mode is differentially tested
  against the C library, function by function, on the same inputs.
- **ICC v2 and v4 profiles.** Open, inspect and edit tags; build sRGB, Lab,
  XYZ, gray and RGB profiles, abstract profiles and device links; save.
- **Transforms** for 8- and 16-bit integer, half, float and double pixels,
  packed, planar or strided, with multiprofile chains, proofing, gamut
  checks and parallel apply.
- **Cancellation** for plan building, and cancellation and progress for
  transforms, through [how-far](https://docs.rs/how-far); error traces
  through [whereat](https://docs.rs/whereat).
- **`#![forbid(unsafe_code)]`.** Runtime CPU SIMD dispatch (`x86_64` AVX2/FMA3,
  `aarch64` NEON, `wasm32` SIMD; `428 KB` / `165 KB` gz minimal Wasm transform),
  plus opt-in SIMD log-spaced float curves (`FloatCurveMode::SampledSdr` / `SampledHdr`).
- **Migration.** The `lcms2-api` feature follows most of the API of the
  [`lcms2`](https://crates.io/crates/lcms2) crate.

Rust 1.89 or later · MIT or Apache-2.0.

## Quick start

```toml
[dependencies]
lcms = "0.1.1"
```

```rust
use lcms::api::{Format, Plan, Profile};

fn main() -> lcms::api::Result<()> {
    let plan = Plan::new(&Profile::srgb(), &Profile::lab4(), Format::RGB_8, Format::LAB_DBL)?;
    let mut lab = [[0.0_f64; 3]];
    plan.transform_pixels(&[[255_u8, 0, 0]], &mut lab);
    assert!(lab[0][1] > 60.0); // red has a large positive a*
    Ok(())
}
```

The [API guide](https://github.com/imazen/lcms/blob/main/rust/README.md)
covers embedded profiles, ICC behavior modes, tags, strided and parallel
transforms, cancellation, Cargo math features (`math-zen`, `precise-portable`,
`math-libm`, `math-rust`), and the `lcms2` migration layer.

## Benchmarks (speed & accuracy vs exact `f64`)

Single-threaded on AMD Ryzen 9 7950X (`rustc 1.99.1`, `gcc 11.4.0`, default
release builds without `-C target-cpu`, interleaved via `zenbench`). RGB routes
process a 4K (`3840 × 2160`, `8.29M` px) frame; CMYK routes process a `4096`-px
row. Each cell shows **median time** and **max error vs an unoptimized `f64`
reference** (`C Little CMS 2.20 NO_OPTIMIZE RGB_DBL/CMYK_DBL`):

| Route | `lcms 0.1.1` | C Little CMS 2.20 | `moxcms 0.9.2` (default / high-prec) | `qcms 0.3.0` | `tintbox 0.5.0` (`Lcms2Compat`) |
|---|---:|---:|---:|---:|---:|
| Display P3 → sRGB `RGB8` (4K) | **11.6 ms** · `≤1` LSB | 57.3 ms · `≤1` LSB | 10.0 ms (`≤1`) / 26.7 ms (`≤1`) | 9.5 ms · `≤1` LSB | 68.9 ms · `≤1` LSB |
| Display P3 → sRGB `RGBA8` (4K) | **20.1 ms** · `≤1` LSB | 89.6 ms · `≤1` LSB | 9.7 ms (`≤1`) / 26.0 ms (`≤1`) | 10.8 ms · `≤1` LSB | 127.6 ms · `≤1` LSB |
| Display P3 → sRGB `RGB16` noise | **41.2 ms** ¹ · `3,220` LSB ² | 131.4 ms · `3,220` LSB | **33.3 ms** (`7` LSB) / **32.5 ms** (`7` LSB) | — | 251.9 ms · `3,220` LSB |
| Display P3 → sRGB `RGBF32` noise (exact) | **257.4 ms** · `0.00` | 1,174 ms · `0.00` | 390.3 ms · `2.5e-4` (high-prec) | — | 1,213 ms · `0.00` |
| Display P3 → sRGB `RGBF32` noise (sampled) | **30.5 ms** ³ · `1.2e-6` | — | 25.7 ms · `2.81` (clips `[0,1]`) | — | — |
| 17³ RGB CLUT → sRGB `RGB8` noise | **26.9 ms** ¹ · `≤1` LSB | 158.8 ms · `≤1` LSB | 25.7 ms (`2`) / 95.7 ms (`2`) | 222.3 ms · `18` LSB | 178.9 ms · `≤1` LSB |
| 17³ RGB CLUT → sRGB `RGB16` noise | **40.5 ms** ¹ · `167` LSB | 132.2 ms · `167` LSB | 29.1 ms (`523`) / 117.1 ms (`539`) | — | 248.6 ms · `167` LSB |
| 17³ RGB CLUT → sRGB `RGBF32` | **504.3 ms** · `0.00` | 1,553 ms · `0.00` | 51.0 ms (`3.4e-3`) / 60.0 ms (`2.1e-3`) | — | 1,451 ms · `0.00` |
| 9⁴ CMYK → sRGB `RGB8` (4096 px) | **17.0 µs** ¹ · `3` LSB | 108.7 µs · `3` LSB | 21.5 µs (`4`) / 23.9 µs (`1`) | 110.3 µs · `5` LSB | 288.9 µs · `3` LSB |
| 9⁴ CMYK → sRGB `RGB16` (4096 px) | **21.3 µs** ¹ · `626` LSB | 99.5 µs · `626` LSB | 20.6 µs (`933`) / 32.7 µs (`293`) | — | 280.8 µs · `626` LSB |
| 9⁴ CMYK → sRGB `RGBF32` (4096 px) | **281.2 µs** · `0.00` | 839.3 µs · `0.00` | 36.4 µs (`2.19`) / 40.7 µs (`7.6e-3`) | — | 906.8 µs · `0.00` |

- **Bit-exactness & modes:** `lcms` (default) and `tintbox` (`Lcms2Compat`) are
  bit-identical (`0` differing samples) to stock C Little CMS 2.20 on every
  route. `moxcms` `high-prec` enables `prefer_fixed_point: false`,
  `InterpolationMethod::Tetrahedral`, `BarycentricWeightScale::High`, and
  `allow_extended_range_rgb_xyz: true`.
- **Comparators:** C Little CMS 2.20 is stock `-O2` (the same C library wrapped
  by the `lcms2` crate), without Little CMS's GPL3/commercial Fast Float or
  Multithreaded plug-ins. `lcms`, `moxcms`, and `qcms` (8-bit only) use runtime
  SIMD dispatch; `tintbox` (`simd` feature) uses compile-time `wide` SIMD (SSE2
  on default x86-64 builds unless compiled with `-C target-cpu=x86-64-v3`).
- ¹ `flags::NO_CACHE` (default cached `lcms` is within ~1–6 ms on RGB and 0.4–0.8 µs on CMYK).
- ² Little CMS's default optimizer resamples 16-bit matrix-shapers into a 33³
  CLUT, causing shadow-toe sag (`3,220` LSB max vs `f64`); `moxcms` evaluates
  16-bit matrix-shapers directly (`7` LSB max), and `lcms` `flags::NO_OPTIMIZE`
  (`799 ms`) or `tintbox` `AccurateFast` (`1,174 ms`) achieve `0` LSB error.
- ³ Opt-in `FloatCurveMode::SampledSdr` (`max abs 1.19e-6`, `RMSE 1.91e-7`,
  preserves out-of-gamut floats; `SampledHdr` covers PQ/HLG/extended HDR).

Full RMSE, in-gamut vs out-of-gamut deltas, `NO_OPTIMIZE` / `AccurateFast`
timings, ARM64 (Apple M6) float/HDR measurements, and raw CSVs are in
[Transform throughput](https://github.com/imazen/lcms/blob/main/rust/docs/TRANSFORM-THROUGHPUT.md)
(`just bench-cms`).

## C and C++ users

[Little CMS](https://github.com/mm2/Little-CMS) is the authoritative
implementation, and C and C++ projects should use it. We test this port's
accuracy against the ICC specification, Little CMS 2.20 and moxcms (the
[conformance audit](https://github.com/imazen/lcms/blob/main/rust/docs/CONFORMANCE.md)
lists the gates and their limits). The C API in this repository, the
`lcms2-ffi` C ABI and the `lcms-cref` oracle, exists only for parity
testing and is not for production use.

We recommend that C and C++ users use the official Little CMS and support
its development. Its [Fast Float and Multithreaded
plug-ins](https://www.littlecms.com/plugin/) are GPL3, with commercial
licenses for closed-source products, and the vendor reports roughly ×8 to
×12 throughput for the multithreaded plug-in.
[LittleCMS PRO](https://www.littlecms.com/color-engine/) is the commercial
edition, with new features and direct support.

## Status

The port covers profile I/O, curves and interpolation, pixel formatting,
linking, black-point and gamut operations, and colorimetry.

- [Porting map](https://github.com/imazen/lcms/blob/main/PORTING.md): the
  differential gate for each module.
- [Conformance audit](https://github.com/imazen/lcms/blob/main/rust/docs/CONFORMANCE.md):
  ICC.1 coverage, the behavior modes, and known differences.
- [Transform throughput](https://github.com/imazen/lcms/blob/main/rust/docs/TRANSFORM-THROUGHPUT.md):
  dated measurements against Little CMS, `moxcms`, `qcms`, and `tintbox`.
- [Developing](https://github.com/imazen/lcms/blob/main/rust/docs/DEVELOPMENT.md):
  building, the test gates, benchmarks and coverage.

## License & Support

Licensed under either of
[MIT](https://github.com/imazen/lcms/blob/main/LICENSE-MIT) or
[Apache-2.0](https://github.com/imazen/lcms/blob/main/LICENSE-APACHE), at
your option.

The `reference/lcms2` submodule keeps its upstream MIT license. The Rust
port is a derivative work of that MIT-licensed C source; its copyright
notice ships with the crate as
[LICENSE-LCMS2-MIT](https://github.com/imazen/lcms/blob/main/LICENSE-LCMS2-MIT)
(and [LICENSE-ARM-MIT](https://github.com/imazen/lcms/blob/main/LICENSE-ARM-MIT)
for the Arm Optimized Routines math polynomials).

**Imazen-Supported:** Tier 1 — Core Production · **API (Semver):** Evolving

**Engineering & QA:** Tested on Linux (`x86_64`, `aarch64`, `i686`), macOS (`aarch64`), Windows (`x86_64`, `aarch64`), and `wasm32` · differentially tested bit-for-bit against Little CMS 2.20 · 100% safe Rust (`#![forbid(unsafe_code)]`) · versioned `public-api` snapshots (`just api-doc-check`) · feature-powerset gated (`cargo-hack`).

Sustainably maintained by [Imazen](https://www.imazen.io). Our business, for the last 15 years, has been entirely focused on providing reliable OSS libraries, tools, and imaging servers to developers. Need our dual-licensed `zen*` codecs or imaging servers in closed-source or SaaS projects? One [All Products Pack](https://www.imazen.io/pricing) commercial-permissive license covers all of them (starting at $1 for qualifying startups/OSS).

### Production Supply Chain

Non-dev (`[dependencies]`) graph: **15 crates** (6 direct, 9 transitive) — dev, test, C-oracle (`lcms-cref`), and benchmark dependencies excluded.

- **Imazen-maintained (7):** `archmage`, `how-far`, `magetypes`, `whereat` (transitive: `archmage-macros`, `enough`, `winarm-cpufeatures`) — maintained in-house under the same security, semver, and `#![forbid(unsafe_code)]` standards.
- **Audited external runtime (3):**
  - `bytemuck`: widely audited POD/zeroable casts & fallible allocations (`no_std`, Lokathor).
  - `libm`: rust-lang maintained pure-Rust `no_std` math library.
  - `safe_unaligned_simd`: minimal safe wrapper over `core::arch` unaligned SIMD loads/stores (`no_std`).
- **Compile-time proc-macro only (5):** `syn`, `quote`, `proc-macro2`, `unicode-ident`, `rustversion` (dtolnay ecosystem; zero runtime code).

## AI-Generated Code Notice

Developed with AI coding assistance. Not all code has been manually
line-reviewed; review critical paths before production use.

## Acknowledgments

- [Little CMS](https://github.com/mm2/Little-CMS) (Martí Maria Saguer): the
  C library this port is built on.
- [Arm Optimized Routines](https://github.com/ARM-software/optimized-routines):
  reference double-precision `pow`/`exp`/`log` algorithms ported into this
  crate's internal `math-zen` feature/module (exact `f64` math for Little CMS
  parity, distinct from the `f32` `magemath` crate).

## Part of the Imazen Ecosystem

| | |
|:--|:--|
| **Codecs** ¹ | [zenjpeg] · [zenpng] · [zenwebp] · [zengif] · [zenavif] · [zenjxl] · [zenjxl-decoder] · [jxl-encoder] · [zenbitmaps] · [zentiff] · [ultrahdr] |
| Internals & compression | [rav1d-safe] · [zenavif-parse] · [zenavif-serialize] · [zenav1-svt] · [zenflate] · [zenzstd] · [zenhash] |
| Processing & color | [zenresize] · [zenquant] · [zenblend] · [zenfilters] · [zensally] · [zentone] · [zenpixels] · [zenpixels-convert] · [linear-srgb] · [garb] · [zenyuv] · **lcms** |
| Pipeline, metrics & ML | [zenpipe] · [zencodec] · [zencodecs] · [zenlayout] · [zennode] · [zenwasm] · [zensim] · [zensim-regress] · [fast-ssim2] · [butteraugli] · [zenanalyze] · [zenpredict] · [zenpicker] · [zenanalyze-api] · [imazen-26] |
| Rust foundations | [archmage] · [magetypes] · [magemath] · [enough] · [how-far] · [how-far-really] · [whereat] · [zenbench] · [winarm-cpufeatures] · [cargo-copter] · [cargo-read] |
| Products & catalog | [Imageflow] ([.NET][imageflow-dotnet] · [Node][imageflow-node] · [Go][imageflow-go]) · [Imageflow Server] · [ImageResizer] (C#) · [All 80+ crates & support tiers](https://www.imazen.io/open-source) · [All Products Pack](https://www.imazen.io/pricing) |

<sub>¹ 100% safe, pure-Rust codecs</sub>

[Imazen Open Source](https://www.imazen.io/open-source) · [All Products Pack ($1+)](https://www.imazen.io/pricing) · [@imazen](https://github.com/imazen) · [@lilith](https://github.com/lilith) · [lib.rs/~lilith](https://lib.rs/~lilith)

[zenjpeg]: https://github.com/imazen/zenjpeg
[zenpng]: https://github.com/imazen/zenpng
[zenwebp]: https://github.com/imazen/zenwebp
[zengif]: https://github.com/imazen/zengif
[zenavif]: https://github.com/imazen/zenavif
[zenjxl]: https://github.com/imazen/zenjxl
[zenjxl-decoder]: https://github.com/imazen/zenjxl-decoder
[jxl-encoder]: https://github.com/imazen/jxl-encoder
[zenbitmaps]: https://github.com/imazen/zenbitmaps
[zentiff]: https://github.com/imazen/zenextras
[ultrahdr]: https://github.com/imazen/ultrahdr
[rav1d-safe]: https://github.com/imazen/rav1d-safe
[zenavif-parse]: https://github.com/imazen/zenavif
[zenavif-serialize]: https://github.com/imazen/zenavif
[zenav1-svt]: https://github.com/imazen/zenav1-svt
[zenflate]: https://github.com/imazen/zenflate
[zenzstd]: https://github.com/imazen/zenzstd
[zenhash]: https://github.com/imazen/zenhash
[zenresize]: https://github.com/imazen/zenresize
[zenquant]: https://github.com/imazen/zenquant
[zenblend]: https://github.com/imazen/zenblend
[zenfilters]: https://github.com/imazen/zenpipe
[zensally]: https://github.com/imazen/zensally
[zentone]: https://github.com/imazen/zentone
[zenpixels]: https://github.com/imazen/zenpixels
[zenpixels-convert]: https://github.com/imazen/zenpixels
[linear-srgb]: https://github.com/imazen/linear-srgb
[garb]: https://github.com/imazen/garb
[zenyuv]: https://github.com/imazen/zenjpeg
[zenpipe]: https://github.com/imazen/zenpipe
[zencodec]: https://github.com/imazen/zencodec
[zencodecs]: https://github.com/imazen/zenpipe
[zenlayout]: https://github.com/imazen/zenpipe
[zennode]: https://github.com/imazen/zennode
[zenwasm]: https://github.com/imazen/zenwasm
[zensim]: https://github.com/imazen/zensim
[zensim-regress]: https://github.com/imazen/zensim
[fast-ssim2]: https://github.com/imazen/fast-ssim2
[butteraugli]: https://github.com/imazen/butteraugli
[zenanalyze]: https://github.com/imazen/zenanalyze
[zenpredict]: https://github.com/imazen/zenanalyze
[zenpicker]: https://github.com/imazen/zenanalyze
[zenanalyze-api]: https://github.com/imazen/zenanalyze
[imazen-26]: https://github.com/imazen/imazen-26
[archmage]: https://github.com/imazen/archmage
[magetypes]: https://github.com/imazen/archmage
[magemath]: https://github.com/imazen/archmage
[enough]: https://github.com/imazen/enough
[how-far]: https://github.com/imazen/how-far
[how-far-really]: https://github.com/imazen/how-far
[whereat]: https://github.com/lilith/whereat
[zenbench]: https://github.com/imazen/zenbench
[winarm-cpufeatures]: https://github.com/imazen/winarm-cpufeatures
[cargo-copter]: https://github.com/imazen/cargo-copter
[cargo-read]: https://github.com/imazen/cargo-read
[Imageflow]: https://github.com/imazen/imageflow
[Imageflow Server]: https://github.com/imazen/imageflow-dotnet-server
[ImageResizer]: https://github.com/imazen/resizer
[imageflow-dotnet]: https://github.com/imazen/imageflow-dotnet
[imageflow-node]: https://github.com/imazen/imageflow-node
[imageflow-go]: https://github.com/imazen/imageflow-go
