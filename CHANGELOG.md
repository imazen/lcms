# Changelog

[![commits since latest release](https://img.shields.io/github/commits-since/imazen/lcms/latest?style=flat-square)](https://github.com/imazen/lcms/releases)

## [Unreleased]

### QUEUED BREAKING CHANGES

## [0.1.1] - 2026-12-03

Security, correctness, throughput, and Wasm size release. `0.1.0` should be
yanked in favor of `0.1.1` due to the untrusted-ICC allocation bounds fixes.

### Security & Fixed

- **Bound tag-reader allocations against malformed ICC profiles (`#7`):** validate record counts, directory sizes, tag sizes, and CLUT dimensions against remaining tag and stream bytes before allocating in `type_mlu_read`, `type_dictionary_read`, `read_clut`, `type_mpe_clut_read`, `read_segmented_curve`, `type_lut8_read`, `type_text_read`, `type_data_read`, and array readers; switch reservations to fallible `try_reserve_exact` and `bytemuck::try_zeroed_vec`. Eliminates OOM aborts from adversarial `mluc` / `mAB ` / `mft1` tags (verified over 600s ASan fuzzing, 399k runs, 0 crashes/OOMs).
- **100% C Little CMS 2.20 optimizer & BPC parity (`#7`):** match `cmsDetectRGBProfileGamma` (RGB→XYZ transform at relative intent), `AllCurvesAreLinear` (`<= 0x0f`), and `detect_destination_black_point` `(1..255).rev()` loop bounds. Brings full 219-profile corpus parity against C 2.20 to 2,744,320 / 2,744,320 exact pixels at every depth (`u8`, `u16`, `f32`).
- **Lock safety & reentrancy (`#11`, `#13`):** recover from `PoisonError` via `into_inner` on all internal `Mutex`/`RwLock` locks, and release the global log-hook mutex before invoking user callbacks so callbacks can re-enter or replace the hook without deadlocking.

### Performance

- **Transposed AVX2 4D CMYK integer CLUTs (`#14`, closes `#6`):** transpose the outer K axis innermost with one duplicated tail slice (`stride_k = dk + 2`) in a power-of-two padded table for single-instruction `vpmovzxwd` corner loads, zero inner-loop bounds checks, dual-K-plane `i32x8` tetrahedral evaluation, and vectorized `i32x4` `CMYK_16` scaling (`CMYK_8 → RGB_8/RGBA_8/CMYK_8` and `CMYK_16 → RGB_16/RGBA_16/CMYK_16`, 100% C 2.20 bit-exact). On `cms_shootout` (17⁴ CLUT): `lut-cmyk8-rgb8` `38.7 → 253 Mops/s` default / `298 Mops/s` no-cache (6.5–7.5× faster, 1.26–1.48× `moxcms 0.9.2`); `lut-cmyk16-rgb16` `44.6 → 183–188 Mops/s` (4.1× faster).
- **Vectorized 3D CLUTs, `RGB → CMYK`, and float CLUT stage chains (`#15`):** upgrade `PackedRgbClut` to power-of-two `[[u16; 4]]` with `vpmovzxwd` loads, zero bounds checks, general `i32x4` 16-bit scaling, and 3D→4D output support (`RGB/RGBA → RGB/RGBA/CMYK`, 8- and 16-bit): `lut-rgb8` `135–160 → 266 / 340 Mops/s`, `p3-rgb16` `125 → 186 / 213 Mops/s`, `lut-rgb16` `125 → 189 / 217 Mops/s`. Extend `ExactStageChain` to 3D/4D float CLUT pipelines (`lut-rgbf32` `6.66 → 16.3 Mops/s`, `lut-cmykf32-rgbf32` `6.38 → 14.3–14.6 Mops/s`, 3.0× C 2.20) and inline 1D float lerp inside `eval_segmented_fn`.
- **Deterministic fast `math-zen` default + 4-lane SIMD exact float `pow` (`#8`, `#9`, closes `#5`):** replace default `math-libm` with safe-Rust Arm Optimized Routines `pow`/`exp`/`exp2`/`log`/`log2` standardized on the Full-FMA canonical oracle (`x86_64` AVX2+FMA3, `aarch64` NEON, fused `wasm32` `+relaxed-simd`), plus 4-lane SIMD `pow_x4` for exact float matrix-shaper and Lab/XYZ chains (`p3-rgbf32` `4.37 → 28.8 Mpx/s`, 3.9× C 2.20).
- **8-lane SIMD log-spaced float curve LUT & HDR mode (`#10`):** replace scalar sampled float curves with safe 8-lane SIMD log-spaced LUTs (`FloatCurveMode::SampledSdr` / `SampledHdr`, `~3e-6` relative error; 4K `p3-rgbf32` `88.6 → 30.9 ms`, HDR/PQ 6–31× faster than `moxcms` extended range).
- **58% smaller Wasm bundles (`#12`):** cut `minimal-transform` `wasm32-unknown-unknown` (`opt-level="z"`, LTO) size from `1,018 KB` (`273 KB` gz) to `428 KB` (`165 KB` gz) by skipping unused `std::io::Read/Write` monomorphizations, lazy-initializing formatter dispatch, and dropping dead `x86_64`/unused tables on Wasm.

### Added

- `FloatCurveMode` (`Exact`, `SampledSdr`, `SampledHdr`) and `PlanOptions::float_curve_mode` (`#10`; `approximate_float_curves(true)` remains as a shorthand for `SampledSdr`).
- Opt-in `precise-portable` Cargo feature (`#9`): forces software FMA on non-FMA ISAs (`x86_64` without FMA3, `i686`, non-relaxed `wasm128`) to reproduce exact Full-FMA oracle bits everywhere.
- Self-contained synthetic v2 CMYK Saturation+BPC regression test in `c_parity_opt_u16` and `just test-staged-corpus`.

### Changed

- Default math provider changed from `math-libm` to `math-zen` (`#8`, `#9`). `math-libm` remains available as an explicit feature (`default-features = false, features = ["math-libm"]`).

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
