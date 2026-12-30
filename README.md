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
- **Opt-in ICC.1 HDR & CICP (`hdr` feature, default off).** Execute
  normative `'cicp'` transforms (including 2026-10-19 44-byte custom
  chromaticities), SMPTE ST 2094-50:2026 / ICC `'HAGC'` headroom-adaptive
  gain curves and ISO 22028-5 RWTMO tone mapping, and author conforming
  ICC.1 Clause 8.7.1 HDR ColorSpace Profiles (`MDCV`/`CLL`/`CCV`/`CRWL`
  metadata plus shadow-preserving `AToB0`/`BToA0` SDR fallback LUTs).
- **Transforms** for 8- and 16-bit integer, half, float and double pixels,
  packed, planar or strided, with multiprofile chains, proofing, gamut
  checks and parallel apply.
- **Cancellation** for plan building, and cancellation and progress for
  transforms, through [how-far](https://docs.rs/how-far); error traces
  through [whereat](https://docs.rs/whereat).
- **Pure safe-Rust (`#![forbid(unsafe_code)]`).** Runtime CPU SIMD dispatch
  (`x86_64` AVX2/FMA3, `aarch64` NEON, `wasm32` SIMD; `428 KB` / `165 KB` gz
  minimal Wasm transform), opt-in SIMD log-spaced float curves
  (`FloatCurveMode::SampledSdr` / `SampledHdr`), and automatic
  `#[optimize(size)]` / `#[optimize(speed)]` separation on Rust 1.101+
  (smaller cold I/O paths and up to 43% faster hot pixel loops under
  `opt-level = "z"`).
- **Migration.** The `lcms2-api` feature follows most of the API of the
  [`lcms2`](https://crates.io/crates/lcms2) crate.

Rust 1.89 or later · MIT or Apache-2.0.

## Quick start

```toml
[dependencies]
lcms = "0.1.2"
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
covers embedded profiles, ICC behavior modes, opt-in CICP/HDR/HAGC support
(`hdr` feature), tags, strided and parallel transforms, cancellation, Cargo
math features (`math-zen`, `precise-portable`, `math-libm`, `math-rust`),
and the `lcms2` migration layer.

## Benchmarks (speed & accuracy vs exact `f64`)

Single-threaded 4K (`3840 × 2160`) noisy-photo and CMYK benchmarks against stock C Little CMS 2.20, C Little CMS 2.20 `+FastFloat`, `moxcms 0.9.2`, `qcms 0.3.0`, `tintbox 0.5.0`, and `iccDEV` (AMD Ryzen 9 7950X, default Cargo SIMD features without `-C target-cpu`, interleaved via `zenbench`):

<p>
  <img alt="Display P3 to sRGB RGB8 photo throughput across 7 CMS engines (zenbench)" src="https://raw.githubusercontent.com/imazen/lcms/main/benchmarks/charts/p3-photo-rgb8.svg" width="49%">
  <img alt="17x17x17 RGB CLUT RGB8 photo throughput across 7 CMS engines (zenbench)" src="https://raw.githubusercontent.com/imazen/lcms/main/benchmarks/charts/lut-photo-rgb8.svg" width="49%">
</p>

- **Bit-exact vs C Little CMS 2.20 (`0` differing samples):** On 4K Display P3 → sRGB photos, `lcms 0.1.2` runs in **10.7 ms** (`RGB8`), **12.6 ms** (`RGBA8`), **12.9 ms** (`BGRA8`), and **13.0 ms** (`RGB8 → RGBA8`) — **4.6–7× faster** than stock C, **1.5–1.7× faster** than C `+FastFloat`, and **2.1× faster** than `moxcms 0.9.2` `high-prec`. On 8-bit `GRAY8 → GRAY8/RGB8/RGBA8`, `lcms` runs at **1.9–3.5 ms** (tied with or faster than `moxcms`, **29–33× faster** than C `+FastFloat`). On 3D RGB CLUTs (`24.6–25.1 ms`, `≤1` LSB) and 4D CMYK LUTs (`16.0 µs`), `lcms` is **5.2–7.3× faster** than C `+FastFloat` and **2.7× faster** than `moxcms` tetrahedral.
- **Accuracy disclosed alongside speed:** All integer engines are within `≤1` LSB on 8-bit matrix-shapers; on 16-bit matrix-shapers, Little CMS's default 33³ CLUT optimizer (both C and Rust) trades dark-toe accuracy (`2,100` LSB vs `f64`) for speed unless `flags::NO_OPTIMIZE` is set. For float matrix-shapers, opt-in `FloatCurveMode::SampledSdr` runs in **24.9 ms** (**6.4× faster** than C `+FastFloat`, `3.9e-7` max error, unbounded).
- **Full 24-route tables, `f64` error audit, charts, and CSVs:** See [Transform throughput & accuracy](https://github.com/imazen/lcms/blob/main/rust/docs/TRANSFORM-THROUGHPUT.md) (`just bench-cms`, charts generated from `benchmarks/cms-shootout_2026-12-08.csv` via `zenbench data read --save-charts`).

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

- [Porting map](https://github.com/imazen/lcms/blob/main/rust/docs/PORTING.md): the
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
