# Changelog

[![commits since latest release](https://img.shields.io/github/commits-since/imazen/lcms/latest?style=flat-square)](https://github.com/imazen/lcms/releases)

## [Unreleased]

### Added

- `FloatCurveMode` (`Exact`, `SampledSdr`, `SampledHdr`) and `PlanOptions::float_curve_mode`: opt-in 8-lane safe-Rust SIMD log-spaced tone-curve lookup tables (`float_lut.rs`, `#![forbid(unsafe_code)]`, 512 intervals/octave, `<= ~3e-6` per-curve relative error) for packed `RGB_FLT`/`RGBA_FLT` matrix-shaper plans. `SampledSdr` (~96 KiB/plan) covers `[0.0, 1.0]` with bit-exact exact fallback outside `[0, 1]`; `SampledHdr` (~128–192 KiB/plan) extends coverage to `[2^-24, 256.0]` decode / `[2^-24, 16384.0]` encode, handles negative out-of-gamut values branchlessly, and supports smooth 3-segment tabulated float PQ/HLG curves. `approximate_float_curves(true)` remains as a shorthand for `SampledSdr`.
- Opt-in `precise-portable` Cargo feature: forces IEEE-754 software FMA (`libm::fma` on scalar targets, vectorized `wasm128` fused FMA on non-relaxed WebAssembly) so `math-zen` reproduces the exact Full-FMA oracle bits on non-FMA ISAs (`x86_64` without FMA3, `i686`, non-relaxed `wasm128`).
- Self-contained synthetic v2 CMYK Saturation+BPC regression test (`synthetic_cmyk_v2_saturation_bpc_nonmonotonic_black`) in `c_parity_opt_u16` guarding `detect_destination_black_point`'s `(1..255).rev()` loop bound in CI, plus `just test-staged-corpus` for the two local staged-corpus parity regressions.

### Changed

- Standardize default `math-zen` (`pow`, `exp`, `exp2`, `log`, `log2`, and 4-lane SIMD `pow_x4`) on the Arm Optimized Routines Full-FMA (`HAVE_FAST_FMA = 1`) canonical oracle, executing hardware FMA directly on `x86_64` AVX2+FMA3, `aarch64` NEON (`fmla.2d`), and fused `wasm32` `+relaxed-simd`. Non-FMA ISAs use the fast non-FMA fallback (`<= 1 ULP` on `~0.07%` of inputs) unless `precise-portable` is enabled.

### QUEUED BREAKING CHANGES

## [0.1.0] - 2026-12-02

First release, licensed MIT OR Apache-2.0: a safe-Rust port of Little CMS 2.20 that reproduces its
output bit for bit by default (`lcms::api`), with opt-in ICC.1
specification modes, `how-far` cancellation, `whereat` error traces, and
an `lcms2`-crate migration layer (`lcms2-api`). The entries below record
changes made while preparing it.

### Added

- Cancellation and progress for `lcms::api` through `how-far`: `Plan::with_options_with_pulse`, `multiprofile_with_options_with_pulse` and `proofing_with_options_with_pulse` stop plan building from inside CLUT sampling and between optimizer stages (at most 2.3 ms between checks on the slowest measured links), and `transform_with_pulse` / `apply_with_pulse` / `apply_strided_with_pulse` / `apply_par_with_pulse` check every 16K pixels (planar formats included) and report pixels done. `Plan::proofing_with_options` joins the options-taking constructors; `lcms::api` re-exports `how_far::AsStopReason` and `whereat::ResultAtExt`. (5ed3d5cc, 1d93a612)

- `lcms2-api` shim matches `lcms2` 6.3.0: 563 of 571 API items and 126 of 139 checked signatures, all 157 `PixelFormat` constants, the remaining `Intent` and `ColorSpaceSignature` variants, profile header and query methods, context-generic constructors, transform format and global-state accessors; `just lcms2-api-probe` remeasures. (25393b12)

- Add explicit sampled tone curves for eligible packed float matrix-shaper plans. (61129f85)

- Add opt-in ICC.1 SpecExact profiles, transforms, and curves. Lcms2Exact remains the compatibility default. (e3d3bf31b6)

- Add opt-in SpecDefault with compact ICC v2 description recovery and import diagnostics. (efd85b9542)

- Preserve unreadable rendering-independent metadata at SpecDefault import and report affected tags. (1dfb775843)

### Changed

- `api::Result<T>` is `Result<T, At<Error>>`: `whereat` traces record where each error started (read it with `err.error()`). `Error` and `ErrorKind` are `#[non_exhaustive]`, with `ErrorKind::Cancelled(StopReason)` for a stopped pulse. (5ed3d5cc)

- Align `lcms2-api` shim signatures with `lcms2` 6.3.0 (the shim has no users yet): `Profile::new_rgb` takes `(&CIExyY, &CIExyYTRIPLE, &[&ToneCurve])`; `Profile::pcs` returns `ColorSpaceSignature`; `remove_tag` returns `bool`; `MLU::new` takes `usize`; `ColorSpaceSignatureExt::pixel_type` returns `PixelType`; `ThreadContext::supported_intents` returns C's intent names; `ColorimetricIntentImageState` uses the ICC signature values; `ViewingConditions` has the lcms2-sys field names; `new_lab4_context` takes a white point; unknown header values read as the lcms2 crate's defaults.; drop the duplicate spellings `CIEXYZTRIPLE`, `CIELAB`, `PixelFormat::LAB_*`/`RGBA_DBL` and `Transform::new_proofing_flags`. (25393b12, 5334eabb)

- Point C and C++ users to Little CMS; the `lcms2-ffi` C ABI and `lcms-cref` oracle are for parity testing only, and `lcms2-ffi` is no longer publishable. (93ce8281)
- Accelerate packed RGB8 matrix-shaper and CLUT transforms and default-grid RGB16 CLUT transforms on AVX2-capable x86-64 while preserving stock Little CMS output. (f93411cc)
- Fuse exact packed RGBF32 and CMYKF32 device-link CLUT transforms. (0faedf7c1d)
- Pack exact byte output tables and copy alpha in the main RGB8 matrix-shaper loop. (61129f85)

- Declare Rust 1.89 as the minimum supported version for the workspace. (171eeebcc9)
- Use registry releases of Magetypes and Archmage 0.9.33. (25e6dedb86)
- Reduce linked transform code by specializing three integer formatter pairs and selecting portable integer-loop SIMD tiers. (a74fa4a4e8)

### Fixed

- Math providers combine when Cargo features unify: enabling `math-rust` next to the default `math-libm` failed to compile (no provider selected). An opt-in now wins: `math-rust`, then `math-zen`, then `math-libm`. (2ebbc38c)
- `detect_black_point` returns no black point for intents a profile can't use as input, as C does (was a zero XYZ). (0737bfa5)
- Parity C ABI: `cmsCreateProofingTransform` builds a plain transform without the proofing flags and applies BPC to the first two profiles only, as C does. (4e2ff8ef)

- `lcms2-api` shim: `Profile::read_tag` and `info` read v2 `desc` and `text` tags (were `Tag::None`/`None` on v2 profiles), and `Profile::new_device_link` honors its flags (was always 16-bit). (1d93a612)
- The crate package includes Little CMS's MIT copyright notice (`LICENSE-LCMS2-MIT`). (8df98f9a)
- License: MIT OR Apache-2.0 (was AGPL-3.0 or commercial). (2c24eca1)

- `lcms2-api` shim transforms now honor black-point compensation, use the global adaptation state (was 3.0) and build C's proofing layout; opened profiles save and hash as the lcms2 crate does instead of re-encoding every tag. (25393b12)

- Supply all variadic output pointers to the C stage retrieval gate and check real RGB and CMYK profiles with nonuniform input. (a64c59ab)

- Prepare the inverse type 4 cutoff once per curve while preserving mutable Little CMS evaluators. (0696cef478)
- Precompute exact wrapping matrix-shaper products for packed RGB8 plans. (1f0289dd55)
- Speed up packed matrix-shaper and CLUT transforms and correct the final RGB8 CLUT corner lookup. (6b6e706e)
- Preserve RGBA float alpha, CMYK float ink units, and gray output formatting in fused transforms. (bd4bad00d2)
- Correct native date storage and planar stride buffer sizing in the C oracle tests. (929c4c0745)
- Honor ICC LUT precedence and direct absolute PCS, preserve legacy LUT encodings on resave, and validate SpecExact export models. (732a9f3c12)
