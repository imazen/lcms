# Packed transform throughput

Run from `rust/`. The comparison uses the public `lcms::api::Plan` with
reused scratch, stock C Little CMS 2.20 (`lcms-cref`, the same C engine
wrapped by the `lcms2` crate), `moxcms 0.9.2` with its default SIMD features
and CICP transfer substitution disabled, `qcms 0.3.0` (with
`precache_output_transform()`, 8-bit formats), and `tintbox 0.5.0`
(`features = ["simd"]`, `OptimizationStrategy::Lcms2Compat`).

```sh
just bench-cms
just bench-cms --group=lut-cmyk --format=csv
LCMS_BENCH_COMPARE_OUTPUTS=1 just bench-cms --group=p3-rgbf32
```

The recipe builds C with `LCMS_CREF_MATH=sys`, using system libm. The Rust
engine keeps its default pure-Rust math provider. Differential tests
use the repository's shared-math oracle for bit-for-bit checks.

The profiles and transform plans are created outside the timed callbacks.
The callbacks reuse input and output buffers and apply a transform one row
at a time. Each RGB arm processes a 3840 × 2160 frame. Each CMYK arm
processes a 4096-pixel row. The primary comparison uses relative
colorimetric intent. RGBA routes copy alpha. Integer cases include cached
and uncached measurements, and CMYK includes a separate black-point
compensation measurement for both Little CMS engines. moxcms 0.9.2 has
no corresponding black-point compensation option. Float CMYK inputs
represent the same ink amounts as percentages in Little CMS and normalized
fractions in moxcms. The optional output check compares the first row
against the stock C engine outside timing.

The default fixtures generate Display P3 and Adobe RGB matrix profiles and
the 17³ RGB and 9⁴ CMYK Lab PCS LUTs. The repeating RGB sample sequences
reproduce the input structure in [issue 3](https://github.com/imazen/lcms/issues/3).
The P3 noise case uses an independent deterministic sequence of 24-bit
float samples. Set `LCMS_BENCH_PROFILE_DIR` to use the exact matrix
profile files from that report. The profile filenames and SHA-256 values
for the run below are:

| File | SHA-256 |
|---|---|
| `DisplayP3Compat-v4.icc` | `231752984cd4a5278e1b8d2390fe496767d4511fc81f54e1a5c69ae9ab4c42b5` |
| `AdobeCompat-v2.icc` | `60fb2adecacf82132db0b1c09b303316f3bbd9e2823e7ba096d01627d12d57c9` |

## `v0.1.2` Rank 1 & Gray ↔ RGB update (December 8, 2026)

PR `#23` (`bb0a811a`) generalized `PackedMatShaper8` via `archmage::attune` (`v3` / `neon` / `wasm128` / `scalar`) across all 16 `{RGB8, RGBA8, BGR8, BGRA8}` source/dest combinations, added a 256-entry L1 `PackedGray8` table for `GRAY8 → {GRAY8, RGB8, RGBA8, BGR8, BGRA8}`, extended `PackedRgbClut` to `GRAY8`/`GRAY16` outputs and `BGR`/`BGRA`, and wired prepared fast paths into `lcms::lcms2::Transform` as well as `lcms::api::Plan` (`+4.7 KB` raw / `+1.16 KB` gzip on `wasm32-wasip1`).

Measured on the same AMD Ryzen 9 7950X (4K `3840 × 2160` noisy photo, single thread, `zenbench`, default Cargo SIMD features, **0 differing bytes vs stock C Little CMS 2.20**):

| Route | `lcms 0.1.2` (def / no-cache) | `moxcms 0.9.2` (def / tetra+high / high-prec) | C Little CMS 2.20 `+FastFloat` | Max error vs `f64` (`lcms` / `moxcms`) |
|---|---:|---:|---:|---|
| Display P3 → sRGB `RGB8` | **10.7 ms** | 8.9 / 9.0 / 25.3 ms | 18.0 ms | `1` / `1` LSB |
| Display P3 → sRGB `RGBA8` (`COPY_ALPHA`) | **12.6 ms** *(was 22.5 ms)* | 9.7 / 9.6 / 27.0 ms | 19.1 ms | `1` / `1` LSB |
| Display P3 → sRGB `RGB8 → RGBA8` | **13.0 ms** *(was 58.4 ms)* | 9.8 / 9.7 / 25.3 ms | 18.7 ms | `1` / `1` LSB |
| Display P3 → sRGB `BGRA8` (`COPY_ALPHA`) | **12.9 ms** *(was 20.7 ms)* | — *(no native BGRA)* | 19.9 ms | `1` LSB / — |
| 17³ RGB CLUT `RGBA8` (`COPY_ALPHA`) | 31.8 / **24.6 ms** | 23.1 / 66.8 / 98.3 ms | 129.8 ms | `1` / `2` LSB |
| 17³ RGB CLUT `BGRA8` (`COPY_ALPHA`) | 32.7 / **25.1 ms** *(was 165–170 ms)* | — *(no native BGRA)* | 130.5 ms | `1` LSB / — |
| `GRAY8` (γ 2.2) → `GRAY8` (γ 1.8) | **1.91 ms** *(was 80.6 ms)* | 1.91 / — / 1.83 ms | 2.59 ms | `1` / `2` LSB |
| `GRAY8` (γ 2.2) → sRGB `RGB8` | **3.00 ms** *(was 118.7 ms)* | 2.87 / — / 2.82 ms | 99.1 ms | `1` / `1` LSB |
| `GRAY8` (γ 2.2) → sRGB `RGBA8` | **3.50 ms** *(was 124.1 ms)* | 4.13 / — / 3.73 ms | 102.9 ms | `1` / `1` LSB |
| sRGB `RGB8` → `GRAY8` (γ 2.2) | **29.1** / 30.7 ms *(was 136.2 ms)* | 10.5 / 10.6 / 10.5 ms | 120.1 ms | `1` / `1` LSB |
| sRGB `RGB16` → `GRAY16` (γ 2.2) | 40.4 / **36.0 ms** *(was 146.1 ms)* | 14.8 / — / 14.6 ms | 121.4 ms | — |

On `RGB → GRAY`, Little CMS's optimizer resamples into a 3D CLUT (so `lcms` is 3.4–4.1× faster than C `+FastFloat` while keeping bit-exact parity), whereas `moxcms` evaluates a direct 1-row luminance dot product + 1D TRC (`10.5` / `14.8 ms`).

## Full 7-engine shootout (`v0.1.1`, December 8, 2026)

Measured on an AMD Ryzen 9 7950X (x86-64, single thread, `rustc 1.99.1`,
`gcc 11.4.0`, `zenbench 0.1.11`, release profile with thin LTO and
`codegen-units = 1`, no `-C target-cpu`). Arms are interleaved within each
group (6 rounds per 4K RGB route, 20 rounds per 4096-pixel CMYK row). Three
input distributions are measured on RGB routes: **structured** (repeating issue
3 pattern), **photo** (smooth 2D multi-frequency color field + σ ≈ 3/255
sensor noise — locally coherent like a real photograph while defeating 1-pixel
caches), and **noise** (uniform white noise — worst-case branch/cache entropy).

Modes measured:
- **`lcms 0.1.1`**: default (Little CMS 2.20 bit-exact optimizer), `no-cache` (`flags::NO_CACHE`), `no-optimize` (`flags::NO_OPTIMIZE`, integer routes), and `SampledSdr` (`approximate_float_curves(true)`, float matrix routes).
- **C Little CMS 2.20**: stock `-O2 -fno-strict-aliasing` (`lcms-cref`, same C engine wrapped by `lcms2`), plus **`+FastFloat`** (upstream GPL-3.0 `plugins/fast_float`, opt-in via `--features little-cms-api,lcms-cref/fast-float`).
- **`iccDEV` (`IccProfLib 2.4.2.6`)**: ICC's official C++ reference CMM (`CIccCmm`, tetrahedral interpolation, optional via `LCMS_BENCH_ICCDEV_SRC` + `LCMS_BENCH_ICCDEV_LIB`).
- **`moxcms 0.9.2`**: `default` (`prefer_fixed_point: true`, `Linear`, `BarycentricWeightScale::Low`, ICC.1 `[0, 1]` clamped float), `tetra+high` (`prefer_fixed_point: true`, `Tetrahedral`, `BarycentricWeightScale::High`, `allow_extended_range_rgb_xyz: true`), and `high-prec` (`prefer_fixed_point: false`, `Tetrahedral`, `High`, `allow_extended_range_rgb_xyz: true`). Default Cargo SIMD features (AVX2) in main table; opt-in AVX-512 results listed separately below.
- **`qcms 0.3.0`**: 8-bit routes (`RGB8`, `RGBA8`, `CMYK8 → RGB8`) with `precache_output_transform()`.
- **`tintbox 0.5.0`** (`features = ["simd"]`): `Lcms2Compat` (stock Little CMS optimizer) and `AccurateFast` (`tintbox`'s default lossless `NO_OPTIMIZE` mode). `tintbox`'s `simd` feature selects instruction sets at compile time via `wide` (SSE2 on default x86-64 builds unless compiled with `-C target-cpu=x86-64-v3`), whereas `lcms`, `moxcms`, and `qcms` detect AVX2/SSE/NEON at runtime.

### Throughput across all 7 engines (`benchmarks/cms-shootout_2026-12-08.csv`, 266 arms)

Charts below were rendered directly from `benchmarks/cms-shootout_2026-12-08.csv` with `zenbench data read --save-charts` (adaptive dark/light SVGs, higher `Mpx/s` is better):

```sh
zenbench data read benchmarks/cms-shootout_2026-12-08.csv \
  --group p3-photo-rgb8 --group p3-photo-rgbf32 \
  --group lut-photo-rgb8 --group lut-cmyk8-rgb8 \
  --save-charts benchmarks/charts
```

| 4K Display P3 → sRGB (`RGB8`, photo) | 4K Display P3 → sRGB (`RGBF32`, photo) |
|---|---|
| ![p3-photo-rgb8](../../benchmarks/charts/p3-photo-rgb8.svg) | ![p3-photo-rgbf32](../../benchmarks/charts/p3-photo-rgbf32.svg) |

| 4K 17³ RGB CLUT (`RGB8`, photo) | 4096-px 9⁴ CMYK → sRGB (`RGB8`) |
|---|---|
| ![lut-photo-rgb8](../../benchmarks/charts/lut-photo-rgb8.svg) | ![lut-cmyk8-rgb8](../../benchmarks/charts/lut-cmyk8-rgb8.svg) |

| Source → sRGB | Format & input | `lcms 0.1.1` (def / no-cache) | C Little CMS 2.20 (stock / +FastFloat) | `moxcms 0.9.2` (def / tetra+high / high-prec) | `qcms 0.3.0` | `tintbox 0.5.0` (`Lcms2Compat`) | `iccDEV` |
|---|---|---:|---:|---:|---:|---:|---:|
| Display P3 | `RGB8` (structured) | **12.4** / 11.7 ms | 56.8 / 20.4 ms | 10.1 / 10.5 / 27.9 ms | 9.6 ms | 68.2 ms | 499.8 ms |
| Display P3 | `RGB8` (photo) | **11.4** / 10.9 ms | 52.4 / 18.1 ms | **8.9** / 9.1 / 25.6 ms | 9.3 ms | 62.6 ms | 481.2 ms |
| Display P3 | `RGB8` (noise) | **11.8** / 11.8 ms | 57.2 / 19.2 ms | **9.4** / 9.5 / 26.9 ms | 10.3 ms | 67.5 ms | 594.1 ms |
| Display P3 | `RGBA8` | **20.4** / 19.9 ms | 93.0 / 20.5 ms | **11.6** / 14.1 / 31.9 ms | 17.0 ms | 135.1 ms | 495.6 ms |
| Display P3 | `RGB16` (photo) | 39.8 / 36.9 ms | 132.5 / 134.6 ms | **31.0** / 30.8 / 30.7 ms | — | 245.4 ms | 477.2 ms |
| Display P3 | `RGB16` (noise) | 43.9 / 41.6 ms | 141.3 / 142.9 ms | **35.5** / 35.1 / 35.3 ms | — | 255.9 ms | 579.9 ms |
| Display P3 | `RGBF32` (photo) | **239.6 ms** exact / **24.9 ms** sampled | 1,126 / 158.9 ms | **23.0 ms** def / 360.4 ms high-prec | — | 1,136.5 ms | 452.0 ms |
| Display P3 | `RGBF32` (noise) | **253.8 ms** exact / **34.0 ms** sampled | 1,172 / 239.7 ms | **26.9 ms** def / 389.7 ms high-prec | — | 1,182.2 ms | 527.3 ms |
| RGB 17³ CLUT | `RGB8` (structured) | **29.5** / 25.0 ms | 123.6 / 87.5 ms | 25.7 / **18.8** / 28.5 ms | 129.3 ms | 134.2 ms | 365.4 ms |
| RGB 17³ CLUT | `RGB8` (photo) | **30.7** / **24.8 ms** | 165.1 / 132.6 ms | **23.8** / 69.6 / 93.1 ms | 218.2 ms | 175.3 ms | 441.1 ms |
| RGB 17³ CLUT | `RGB8` (noise) | **32.1** / **26.9 ms** | 163.9 / 133.5 ms | 27.2 / 69.4 / 96.0 ms | 225.0 ms | 179.0 ms | 457.8 ms |
| RGB 17³ CLUT | `RGB16` (structured) | 41.0 / 38.5 ms | 111.8 / 79.8 ms | **26.1** / 36.1 / 35.2 ms | — | 204.7 ms | 360.0 ms |
| RGB 17³ CLUT | `RGB16` (photo) | **40.4** / **36.9 ms** | 133.3 / 112.5 ms | **25.6** / 105.0 / 105.6 ms | — | 242.2 ms | 429.2 ms |
| RGB 17³ CLUT | `RGB16` (noise) | **44.5** / **43.0 ms** | 142.2 / 122.7 ms | **34.0** / 124.1 / 124.4 ms | — | 260.3 ms | 455.5 ms |
| RGB 17³ CLUT | `RGBF32` (structured) | **499.0 ms** | 1,549 / 124.9 ms | **52.5** / 60.4 ms | — | 1,430.7 ms | 342.2 ms |
| RGB 17³ CLUT | `RGBF32` (photo) | **488.7 ms** | 1,534 / 208.7 ms | **51.7** / 171.4 ms | — | 1,434.5 ms | 417.1 ms |
| CMYK 9⁴ CLUT | `CMYK8 → RGB8` (4096 px) | **17.3** / **16.0 µs** | 111.9 / 116.4 µs | 21.5 / 20.3 / 22.7 µs | 109.5 µs | 286.3 µs | 196.0 µs |
| CMYK 9⁴ CLUT | `CMYK16 → RGB16` (4096 px) | **22.0** / **21.5 µs** | 107.0 / 104.8 µs | **19.8** / 32.6 / 34.1 µs | — | 272.7 µs | 190.7 µs |
| CMYK 9⁴ CLUT | `CMYKF32 → RGBF32` (4096 px) | **289.6 µs** | 843.6 / 84.1 µs | **37.3** / 38.5 µs | — | 910.8 µs | 179.1 µs |

`NO_OPTIMIZE` / `AccurateFast` (exact `0` LSB integer pipeline eval): `p3-photo-rgb8` `778` / `731 ms`, `p3-photo-rgb16` `775` / `1,060 ms`, `lut-photo-rgb8` `1,206` / `1,231 ms`, `lut-photo-rgb16` `1,150` / `1,279 ms`, `lut-cmyk8` `644` / `750 µs`, `lut-cmyk16` `630` / `799 µs`.

**Opt-in `moxcms` AVX-512 / optimized shaper features** (`moxcms/avx512_shaper_fixed_point_paths`, `moxcms/avx512_shaper_optimized_paths`, `moxcms/avx_shaper_optimized_paths` on this Ryzen 9 7950X):
- `p3-photo-rgb8`: `moxcms` `high-prec` improves `25.6 → 12.7 ms` (default `10.5 ms`, `tetra+high` `10.4 ms`)
- `p3-rgba8`: `moxcms` `high-prec` improves `31.9 → 12.4 ms` (default `10.9 ms`)
- `p3-photo-rgb16`: `moxcms` improves `31.0 / 30.7 → 15.9 / 15.7 ms` (2.0× faster)
- `p3-photo-rgbf32`: unchanged (`27.3 ms` default / `375.1 ms` high-prec)

### Accuracy vs exact `f64` reference (`LCMS_BENCH_COMPARE_OUTPUTS=1`)

Each engine's first-row output is measured against an **unoptimized double-precision reference** (`C Little CMS 2.20` with `flags::NO_OPTIMIZE` and `Format::RGB_DBL`/`CMYK_DBL → RGB_DBL`). All engines clamp integer formats (`u8`/`u16`) to `[0, 1]`. On float formats, ICC.1:2022 Table 68 specifies clamping parametric curves to `[0, 1]` (followed by `moxcms` default, `iccDEV`, `C FastFloat`, and `lcms` `BehaviorMode::SpecExact`), whereas stock Little CMS 2.20 (`lcms` default) is intentionally unbounded for wide-gamut/HDR float workflows; **in-gamut `[0, 1]`** error is shown separately so clamping policy is never conflated with numerical error.

**Integer routes (`max LSB` / `RMSE LSB` / `% ≥ 1 LSB` vs exact `f64`):**

| Route | `lcms` / C 2.20 / `tintbox` (def) | C `+FastFloat` | `lcms` `NO_OPT` / `tintbox` `AccFast` | `moxcms` (def) | `moxcms` (`tetra+high` / `high-prec`) | `qcms` | `iccDEV` |
|---|---|---|---|---|---|---|---|
| `p3-photo-rgb8` | `1` / `0.291` / `0.8%` | `1` / `0.291` / `0.5%` | `0` / `0.291` / `0.0%` | `1` / `0.295` / `2.6%` | `1` (`2.6%`) / `1` (`2.0%`) | `1` / `0.292` / `1.4%` | `1` / `0.291` / `0.1%` |
| `p3-photo-rgb16` | `2,100` / `123.7` / `82.6%` | `2,100` / `123.7` / `82.6%` | `0` / `0.289` / `0.0%` | **`7` / `0.578` / `23.1%`** | **`7` / `0.578` / `23.1%`** | — | **`5` / `0.356` / `11.1%`** |
| `p3-noise-rgb16` | `3,220` / `143.9` / `67.2%` | `3,220` / `143.9` / `67.2%` | `0` / `0.259` / `0.0%` | **`7` / `0.842` / `27.1%`** | **`7` / `0.842` / `27.1%`** | — | **`5` / `0.403` / `11.2%`** |
| `lut-photo-rgb8` | `1` / `0.106` / `1.2%` | `1` / `0.106` / `1.2%` | `0` / `0.098` / `0.0%` | `2` / `0.534` / `29.2%` | `1` (`7.4%`) / `1` (`3.8%`) | `18` / `1.51` / `54.8%` | `1` / `0.098` / `0.0%` |
| `lut-noise-rgb8` | `1` / `0.166` / `2.4%` | `1` / `0.166` / `2.4%` | `0` / `0.154` / `0.0%` | `2` / `0.470` / `24.2%` | `2` (`9.4%`) / `2` (`7.3%`) | `18` / `2.43` / `63.6%` | `1` / `0.154` / `0.1%` |
| `lut-photo-rgb16` | `68` / `7.50` / `82.8%` | `68` / `7.50` / `82.8%` | `0` / `0.287` / `0.0%` | `288` / `96.0` / `99.6%` | `239` / `20.0` / `96.6%` | — | **`4` / `0.691` / `44.2%`** |
| `lut-noise-rgb16` | `167` / `19.0` / `86.6%` | `167` / `19.0` / `86.6%` | `0` / `0.287` / `0.0%` | `523` / `107.8` / `99.6%` | `539` / `32.2` / `95.9%` | — | **`19` / `1.49` / `51.6%`** |
| `lut-cmyk8-rgb8` | `3` / `0.391` / `8.1%` | `3` / `0.391` / `8.1%` | `0` / `0.285` / `0.0%` | `4` / `0.678` / `45.8%` | `2` (`43.0%`) / **`1` (`22.0%`)** | `5` / `1.045` / `41.7%` | **`1` / `0.355` / `15.2%`** |
| `lut-cmyk16-rgb16` | `626` / `73.8` / `91.3%` | `626` / `73.8` / `91.3%` | `0` / `0.280` / `0.0%` | `933` / `130.4` / `94.5%` | **`293` / `55.4` / `92.7%`** | — | **`146` / `44.3` / `92.3%`** |

**Float routes (in-gamut `[0, 1]` `max abs` / `RMSE` vs exact `f64`, plus out-of-gamut policy):**

| Route | `lcms` / C 2.20 / `tintbox` (exact) | `lcms` (`SampledSdr`) | C `+FastFloat` | `moxcms` (default) | `moxcms` (`high-prec`) | `iccDEV` |
|---|---|---|---|---|---|---|
| `p3-photo-rgbf32` | `0.00` / `0.00` (unbounded) | **`3.87e-7`** / `1.41e-7` (unbounded) | `5.96e-7` / `3.52e-8` (clamps) | `7.26e-4` / `5.24e-5` (clamps) | `5.91e-6` / `3.86e-7` (unbounded, full `1.88e-5`) | `6.50e-5` / `3.25e-6` (clamps) |
| `p3-noise-rgbf32` | `0.00` / `0.00` (unbounded) | **`7.58e-7`** / `1.26e-7` (unbounded, full `1.19e-6`) | `4.94e-6` / `6.87e-8` (clamps) | `1.42e-3` / `1.00e-4` (clamps) | `8.34e-6` / `5.89e-7` (unbounded, full `2.50e-4`) | `6.83e-5` / `5.25e-6` (clamps) |
| `lut-photo-rgbf32` | `0.00` / `0.00` | — | `1.04e-3` / `1.14e-4` | `4.66e-3` / `1.17e-3` | `3.65e-3` / `3.06e-4` | **`6.26e-5`** / `1.06e-5` |
| `lut-cmykf32-rgbf32` | `0.00` / `0.00` (unbounded) | — | `2.07` / `2.33e-1` ¹ | `3.44e-3` / `1.04e-3` (clamps) | `2.01e-3` / `5.91e-4` (full `7.56e-3`) | **`1.69e-3`** / `5.52e-4` (clamps) |

¹ Upstream `fast_float_cmyk.c` diverges on the synthetic v2 Lab `CMYKF32` fixture (`in-gamut max 2.07`, `8,183` differing u8 codes) while running in `84.1 µs`.

Key takeaways from pairing speed with `f64` error across all 7 engines:
- **vs C Little CMS 2.20 + FastFloat (GPL-3.0):** Safe-Rust `lcms` is **1.6× faster** on `RGB8` matrix-shapers (`11.4` vs `18.1 ms`), **3.0–5.3× faster** on 8/16-bit 3D CLUTs (`24.8` / `36.9 ms` vs `132.6` / `112.5 ms`), **4.9–7.3× faster** on 8/16-bit 4D CMYK CLUTs (`16.0` / `21.5 µs` vs `116.4` / `104.8 µs`), and **6.4× faster** on `SampledSdr` float matrix-shapers (`24.9` vs `158.9 ms`, while preserving out-of-gamut values). FastFloat is faster on resampled float CLUTs (`208.7 ms` / `84.1 µs` vs `488.7 ms` / `289.6 µs` exact `lcms`), at the cost of `1e-3`+ CLUT resampling error.
- **16-bit matrix-shapers (`p3-photo-rgb16`, `p3-noise-rgb16`):** Stock Little CMS 2.20 (and FastFloat) resamples 16-bit matrix-shapers into a 33³ tetrahedral CLUT, causing shadow-toe sag (`2,100`–`3,220` LSB max vs `f64`). `moxcms` (`7` LSB, `31 ms`, or `15.7 ms` with opt-in AVX-512) and `iccDEV` (`5` LSB, `477 ms`) evaluate 16-bit matrix-shapers directly. For exact 16-bit matrix-shaper output in `lcms`, use `flags::NO_OPTIMIZE` (`0` LSB, `775 ms`) or `RGB_FLT` + `FloatCurveMode::SampledSdr` (`24.9 ms`, `3.9e-7` max error ≈ `0.025` 16-bit LSB).
- **3D CLUT branch coherence (`lut-rgb*` vs `lut-photo-*` vs `lut-noise-*`):** On structured repeating input, `moxcms` `tetra+high` runs in `18.8 ms` (`RGB8`) / `36.1 ms` (`RGB16`). On both realistic noisy photographs (`σ ≈ 3 LSB`) and white noise, 6-way tetrahedral branching mispredicts (`69.6`–`124 ms`), whereas `lcms`'s branchless SIMD stays flat (`24.8`–`43.0 ms`, `2.8×` faster and lower error). `moxcms` default (trilinear, branchless) stays `23.8`–`34.0 ms` with higher LUT interpolation error (`2` LSB / `288`–`523` LSB).
- **4D CMYK integer CLUTs (`lut-cmyk8`/`16`):** `lcms` is fastest (`16.0`–`17.3 µs` / `21.5`–`22.0 µs`, **7×** C Little CMS + FastFloat, **12×** `iccDEV`). `moxcms` `high-prec` and `iccDEV` achieve lower max error (`1` LSB on `CMYK8`, `146`–`293` LSB on `CMYK16` vs `3` / `626` LSB for Little CMS's 17⁴ baked CLUT).
- **Float matrix-shapers (`p3-photo-rgbf32`):** `lcms` `SampledSdr` (`24.9 ms`) matches `moxcms` default (`23.0 ms`) in speed while preserving out-of-gamut values and achieving **~1,870× lower in-gamut error** (`3.9e-7` vs `7.3e-4`), and is **14.5× faster** and **~15× lower in-gamut error** than `moxcms` `high-prec` (`360.4 ms`). Even exact `lcms` (`239.6 ms`, `0.00` error) is `1.5×` faster than `moxcms` `high-prec` and `1.9×` faster than `iccDEV` (`452 ms`).

## Historical progression (pre-0.1.1, November 2026)

### Measured routes (November 23, 2026)

The November 23, 2026 measurements use an AMD Ryzen 9 7900X pinned to
logical CPU 6, Rust 1.99.1 and GCC 15.2.0. The Rust release profile uses
thin LTO and one codegen unit, with CPU features selected at runtime.
C uses `-O2 -fno-strict-aliasing` at the pinned 2.20 revision
`7717fce0d85447ef3b2df0cca2e99207c15eeecd`. The baseline is `c85eb7cd`
and the measured implementation is `09094e56`.
The arms are interleaved within each group by zenbench 0.1.11. RGB groups
use six rounds and CMYK groups use twenty. The timings are exploratory
mean latencies from separate builds and processes. The baseline and
candidate use isolated Cargo target directories. Both benchmark binaries
import `pow@GLIBC_2.29`.

| Source → sRGB | Format | Rust before | Rust after | C Little CMS 2.20 | moxcms 0.9.2 |
|---|---|---:|---:|---:|---:|
| Display P3 | RGB8 | 36.7 ms | 28.7 ms | 52.4 ms | 8.8 ms |
| Display P3 | RGBA8 | 64.3 ms | 30.9 ms | 84.2 ms | 9.5 ms |
| Display P3 | RGB16 | 87.7 ms | 86.7 ms | 107.2 ms | 31.5 ms |
| Display P3 | RGBF32 | 2,887.3 ms | 2,419.0 ms | 1,046.1 ms | 31.0 ms |
| Display P3 | RGBAF32 | 2,903.2 ms | 2,422.3 ms | 1,055.7 ms | 31.5 ms |
| Display P3, 24-bit noise | RGBF32 | 3,140.0 ms | 2,656.8 ms | 1,061.7 ms | 24.4 ms |
| Adobe RGB | RGB8 | 36.6 ms | 27.2 ms | 51.9 ms | 8.8 ms |
| Adobe RGB | RGBF32 | 2,898.0 ms | 2,374.6 ms | 1,030.2 ms | 28.3 ms |
| RGB 17³ CLUT | RGB8 | 132.5 ms | 72.3 ms | 119.6 ms | 22.0 ms |
| RGB 17³ CLUT | RGB16 | 86.7 ms | 86.9 ms | 107.3 ms | 24.8 ms |
| RGB 17³ CLUT | RGBF32 | 3,127.6 ms | 2,311.5 ms | 1,409.0 ms | 48.5 ms |
| CMYK 9⁴ CLUT | CMYK8 → RGB8 | 98.4 µs | 92.0 µs | 109.2 µs | 19.6 µs |
| CMYK 9⁴ CLUT | CMYK16 → RGB16 | 101.0 µs | 85.6 µs | 98.0 µs | 19.2 µs |
| CMYK 9⁴ CLUT | CMYKF32 → RGBF32 | 1,501.5 µs | 1,162.7 µs | 769.4 µs | 34.5 µs |

The table uses the default cache setting and no black-point compensation.
[The timing data](../../benchmarks/cms-throughput_2026-11-23.csv) also records
the explicit cache and black-point compensation arms.

## Exact packed RGB8 and RGB16

The November 25, 2026 benchmark interleaves `15e9947d`, `3dc4a616`,
stock C Little CMS 2.20 and moxcms 0.9.2 for 12 rounds per case on a
Ryzen 9 7900X pinned to logical CPU 6. It uses Rust 1.99.1 and
zenbench 0.1.11 with thread CPU time enabled in the paired harness.
All arms process a 3840 × 2160 frame through packed row APIs with
reusable output. The noise cases use the upper 8 or 16 bits of the same
deterministic mixer used for the float noise fixture. The Display P3
profile is the issue 3 fixture identified above.

The table reports mean thread CPU milliseconds per frame with default
caching. Wall time was affected by scheduling on the shared host. The
[timing data](../../benchmarks/packed-rgb-throughput_2026-11-25.csv)
records both clocks and the no-cache arms. The benchmark processes
peaked at 1.34 GiB RSS under `run-heavy`, including input and output
buffers for the paired engines.

| Input profile | Format and samples | Rust before | Rust after | C Little CMS 2.20 | moxcms 0.9.2 |
|---|---|---:|---:|---:|---:|
| Display P3 | RGB8, repeating | 17.9 | 10.9 | 52.1 | 8.7 |
| Display P3 | RGB8, noise | 41.6 | 12.1 | 55.7 | 8.7 |
| Display P3 | RGB16, repeating | 86.6 | 67.4 | 107.0 | 31.7 |
| Display P3 | RGB16, noise | 133.0 | 71.3 | 137.3 | 33.5 |
| RGB 17³ CLUT | RGB8, repeating | 73.5 | 61.7 | 120.3 | 21.9 |
| RGB 17³ CLUT | RGB8, noise | 109.1 | 69.9 | 161.8 | 26.6 |
| RGB 17³ CLUT | RGB16, repeating | 86.5 | 67.0 | 107.0 | 24.8 |
| RGB 17³ CLUT | RGB16, noise | 133.1 | 71.4 | 136.9 | 30.6 |

- The packed RGB8 matrix shaper adds its existing integer contribution
  tables in SIMD lanes and applies the original clamp and encode tables.
- The prepared RGB CLUTs load complete nodes and order the tetrahedron
  corners by carrying each grid step with its fraction. They preserve
  the wrapping fixed-point sum and rounding. RGB8 prepares the input
  coordinates and quantizes output in SIMD. Its cache compares packed
  byte keys and keeps the already encoded result for repeated pixels.
- RGB16 uses exact shifts and adds for the default 33³ grid. Other
  RGB16 grid sizes use the general evaluator. A 33³ direct CLUT adds
  71,874 bytes of table storage after sharing the original table with
  the fallback. RGB8 prelinearization can add up to 293,640 bytes of
  prepared tables. The stripped x86-64 conversion consumer grew from
  1,421,528 to 1,430,392 bytes.

C differential checks matched all 16,777,216 RGB8 triplets for each of
the Display P3 and RGB LUT fixtures with default caching and with
caching disabled. The strided differential tests cover mixed RGB16
endpoints, tied fractions, three grid resolutions, and scalar fallback.
The shared-math determinism manifest matched all 51 C cells with
digest `a0e0bf7ad99ca73d`. With system libm the differing cells were
PCS, Delta E, and CIECAM02. All transform cells matched in both runs.

## Implementation

- Use the packed RGB8, BGR8, RGBA8 and BGRA8 matrix-shaper loop when the
  stock optimizer adds its output-format hint. The loop uses the same
  fixed-point shaper tables and channel order as the normal formatters.
- Copy trailing 8-bit and float alpha with packed row loops. The color
  kernels write only the color samples.
- Use the packed RGB8 tetrahedral and prelinearized CLUT loops with both
  cache modes. The final corner load clamps to the end of the whole
  table, including when a 3-channel node has no fourth sample to load.
- Fuse stock packed CMYK8 and CMYK16 input with the existing 4D kernel
  and RGB, RGBA, or CMYK output. Preserve the last-pixel cache and
  destination alpha where applicable.
- Move CPU detection and its scalar-test override out of interpolation's
  per-pixel work. The prelinearized RGB8 SIMD loop orders the corners
  before applying its wrapping fixed-point sum.
- Evaluate packed RGB and CMYK float pixels using the original float
  pipeline, with small buffers and one packing decision per call. The
  3×3 matrix evaluator preserves the double-precision operation order.
  Profile curves and CMYK ink scaling retain their original precision.

Two experiments tested sharing corner-weight calculations more broadly.
Using one geometry calculation across both 4D tetrahedra raised CMYK8
and CMYK16 row times past 120 µs. Sharing the RGB8 calculation with the
general 3D kernel slowed uncached RGB16 CLUT by about 1.4% in repeated
runs. The final loops use the original 3D and 4D SIMD kernels for those
cases and retain the new packed dispatch.

The existing stripped x86-64 linked conversion example decreased from
1,395,360 to 1,390,048 bytes using its `opt-level=2`, thin-LTO profile.
The moxcms benchmark dependency is development-only.

## Float math provider

A separate Ryzen 9 9950X3D run pinned to logical CPU 4 measured the P3
noise frame at 2.25 s with Rust's default `math-libm` feature and
813.9 ms with the existing `math-rust` feature. Stock C on the latter
run took 924.8 ms and moxcms took 19.3 ms. A cycle profile of the
shared-math benchmark process attributed 88% of sampled user cycles to
`libm::pow`.

```sh
LCMS_CREF_MATH=sys cargo bench --locked -p lcms --no-default-features \
  --features little-cms-api,math-rust --bench cms_shootout -- --group=p3-noise-rgbf32
```

On that Linux host, `math-rust` matched C with system libm across all
51 determinism cells. PCS, Delta E and CIECAM02 differed from the
portable shared-math baseline. All transform cells matched both references
in that manifest.

The default provider is now `math-zen`, which ports Arm Optimized
Routines `pow`, `exp`, `exp2`, `ln`, and `log2` (plus 4-lane SIMD
`pow_x4` for exact float matrix-shaper and Lab/XYZ stage chains) to the
Full-FMA canonical oracle in safe Rust, with opt-in `precise-portable`
for bit-exact software FMA on non-FMA ISAs.

The timing comparison also measures different numerical contracts.
moxcms uses table-driven curves in its default float matrix-shaper path.
Stock Little CMS evaluates the linked parametric curves directly, including
out-of-gamut values. On the first P3 RGBF32 row, all 11,520 samples from
moxcms differed from stock C, with a maximum absolute delta of 1.19326.
The high-entropy P3 row differed at 11,518 of 11,520 samples. Little CMS
also documents a separate Fast Float plug-in that uses specialized
interpolation and SIMD. This benchmark uses the stock engine.
[moxcms transform options](https://docs.rs/crate/moxcms/0.9.2/source/src/transform.rs)
[Little CMS Fast Float documentation](https://littlecms.com/plugin/)

## Exact curve and matrix-shaper optimizations

The Little CMS inverse type 4 curve computes a fixed cutoff from its
parameters. The Rust port now prepares the cutoff and reciprocal gamma
when it builds the curve. The evaluator checks the live parameters and
callback so direct edits through the Little CMS API remain effective.
The shared-math determinism manifest still matches all 51 C cells with
digest `a0e0bf7ad99ca73d`.

For frozen packed RGB8, BGR8, RGBA8 and BGRA8 matrix-shaper plans, Little
CMS's wrapping Q14 products can be computed for every input code at
link time. This adds 12 KiB of contribution tables per eligible plan.
The row kernel adds the existing integer products, applies the same
bias, shift and clamp, and reads the byte already stored in each
quantized output entry. The mutable Little CMS API evaluates the live
tables directly. The public `Plan` matched that path on all 16,777,216
RGB8 triplets for the Display P3 ICC fixture and the same serialized
sRGB destination. Focused C differential tests cover the four layouts,
strided rows and alpha copying with P3 and Adobe RGB input.

Zenbench 0.1.11 measurements below use a Ryzen 9 7900X pinned to
logical CPU 6 and Rust 1.99.1, with the standalone Cargo release
profile and runtime SIMD selection. Setup runs outside timing.
The float measurements are mean ranges from two eight-round processes
per revision in base, candidate, candidate, base order, with isolated
build outputs. The RGB8 arms are interleaved for twelve rounds in one
process. These are exploratory results. RGB8 coefficients of variation
were 29% and 34%, and part of the float measurement was noisy.
Peak RSS was 0.14 GiB for the float runs and 0.17 GiB for the RGB8 run.

| Display P3 ICC → sRGB | Work per round | Previous mean | Exact optimized mean |
|---|---:|---:|---:|
| RGBF32, deterministic 24-bit samples | 3,840 × 270 | 472.7–475.5 ms | 351.4–365.1 ms |
| RGB8, repeating issue 3 samples | 3,840 × 2,160 | 48.2 ms | 40.7 ms |

## MageMath and Zenpixels 0.5 experiments

The float prototype runs the two linked ICC powers on contiguous row
buffers with MageMath 0.1.1's unit-domain `Powf`. It uses the actual
profile TRC coefficients and retains the double-precision matrix
accumulation and operation order. Inputs outside [0, 1] use the scalar
pipeline for the whole pixel. An encode argument above 1 uses the
original scalar curve with the prototype's intermediate value.
Both profiles are the same serialized ICCs as in the exact float run.

| RGBF32 at 3,840 × 270 | Mean | Different float samples | Maximum absolute delta | Different after u8 rounding | Different after u16 rounding |
|---|---:|---:|---:|---:|---:|
| Exact with cutoff cache | 351.4–365.1 ms | reference | reference | reference | reference |
| MageMath Highp | 34.4–39.7 ms | 1,506,542 / 3,110,400 | 5.96 × 10⁻⁷ | 16 | 3,406 |
| MageMath Midp | 25.8–32.6 ms | 1,823,580 / 3,110,400 | 8.94 × 10⁻⁷ | 19 | 4,624 |

The rounding columns clamp and quantize the float results for
comparison. A second input mixed in 64,800 negative or above-one
pixels, all of which took the exact fallback and matched bit-for-bit.
The changed float and rounded samples keep MageMath an experimental
approximation for this transform.

Zenpixels 0.5 selects its native u8 kernel at row-plan construction.
Its exact kernel fuses the sRGB decode lookup, float matrix and encode
with byte packing. Its optional Q14 kernel stores the three
premultiplied matrix columns and an encode lookup. These paths cover
full-range sRGB-transfer RGB spaces with matching white and clipping
semantics. The exact reference is Zenpixels' scalar conversion.
Re-running the release test at `c4626b22` verified scalar/SIMD agreement
for each kernel over the full RGB8 cube on all four tested routes.
For P3 → sRGB with rounding, Q14 differed from the exact result by one
code in 410,084 of 50,331,648 channels (0.81%).

The contribution-table idea transfers to Little CMS while retaining
its profile-dependent shapers, fixed-point arithmetic and quantization.
An experimental byte-packed copy of the three output tables brought
the standalone RGB8 row kernel to 21.4–21.9 ms in two exploratory 4K
runs. The initial production kernel reused the original output table.
[Zenpixels row selection](https://github.com/imazen/zenpixels/blob/c4626b22eff6be78c30c4dfaeea082d709e68e96/zenpixels-convert/src/strip.rs#L711)
[Zenpixels exhaustive witness](https://github.com/imazen/zenpixels/blob/c4626b22eff6be78c30c4dfaeea082d709e68e96/zenpixels-convert/tests/audit_05_regressions.rs#L1455)
[MageMath profiles](https://docs.rs/magemath/0.1.1/magemath/powf/index.html)

## Sampled float curves and packed byte output

`PlanOptions::approximate_float_curves(true)` prepares sampled input and
output curves for eligible `RGB_FLT` and `RGBA_FLT` matrix-shaper plans.
The grid uses 1,024 intervals per binary exponent. Each table contains
samples of the original curve, and the evaluator interpolates within
the same analytic branch. The matrix still uses the original f64
arithmetic. The existing pipeline handles any pixel with a color
component outside [0, 1], including NaN and infinity. For a normalized
input the linked matrix can still yield extended-range output. The
sampled encoder preserves it and evaluates its original curve outside
the table. Both ICC specification modes, explicitly unoptimized
plans, and CLUT pipelines retain their corresponding evaluation paths.

For exact 8-bit output, the prepared matrix-shaper plan stores the
original quantized output codes in byte tables. Identical output
curves share a 16 KiB table. Three distinct curves use 48 KiB.
RGBA and BGRA copy alpha in the same row loop when requested.
Before and after matched on the full 16,777,216-triplet RGB8 cube.
Stock C differential tests also passed for all four packed layouts,
strided rows, alpha copying and separate destination curves.

The November 24 measurements use the same serialized Display P3 and
Adobe RGB input fixtures, serialized sRGB output, 4K frame size,
Ryzen 9 7900X pinned to logical CPU 6 and Rust 1.99.1. Float timings
use six interleaved rounds on `61129f85` with the default pure Rust
math provider. The RGB8 and RGBA8 comparison links `f6d7fe63` and
`61129f85` into the same benchmark and interleaves 24 rounds per
process, repeated twice. These are exploratory means with substantial
variance in the fastest arms. Peak RSS was 1.46 GiB for the five-arm
float benchmark and 0.30 GiB for the paired integer benchmark.
[Timing data](../../benchmarks/cms-matrix_2026-11-24.csv)

| ICC → sRGB at 4K | Exact Rust lcms | Sampled Rust lcms | C Little CMS 2.20 | moxcms default | moxcms extended range |
|---|---:|---:|---:|---:|---:|
| Display P3 RGBF32, 24-bit noise | 2,831 ms | 165 ms | 1,548 ms | 33 ms | 541 ms |
| Adobe RGB RGBF32 | 2,591 ms | 146 ms | 1,505 ms | 46 ms | 486 ms |
| Display P3 RGBAF32, alpha copied | 2,655 ms | 115 ms | 1,542 ms | 40 ms | 500 ms |

| Exact Display P3 ICC → sRGB at 4K | Before | Packed byte output |
|---|---:|---:|
| RGB8 | 29.83–30.93 ms | 24.87–25.07 ms |
| RGBA8, alpha copied | 34.03–34.24 ms | 28.26–28.31 ms |

The first row of each float route matched stock C in exact mode. The
sampled path changed zero codes after clipping and rounding each of
those rows to u8. For P3 noise, 2,207 of the 11,520 C reference samples
were outside [0, 1]. The maximum absolute error in that row was
`4.77e-7` with sampled curves. moxcms 0.9.2 had maximum absolute
error `2.81` with defaults and `2.56e-4` with extended range enabled.
Over the reference samples within [0, 1], the corresponding maxima
were `2.31e-7`, `1.67e-3` and `9.78e-5`.

| First-row output vs stock C | P3 RGBF32 noise | Adobe RGBF32 | P3 RGBAF32 |
|---|---:|---:|---:|
| Sampled Rust lcms, differing u16 codes | 21 / 11,520 | 15 / 11,520 | 16 / 15,360 |
| moxcms extended range, differing u16 codes | 3,721 / 11,520 | 621 / 11,520 | 3,725 / 15,360 |

The rounding comparison describes the float result. Integer LCMS
transforms use their own exact shapers and packing. The test suite
also checks exact extended-input fallback and alpha preservation on
strided rows with a non-vector-width tail.

### 8-lane SIMD log-spaced float LUT and HDR mode (`FloatCurveMode`)

The December 2, 2026 measurements replace the scalar sampled curve path with
an 8-lane safe-Rust SIMD log-spaced `f32::to_bits()` lookup table
(`float_lut.rs`, 512 intervals per octave, packed `[lo, delta]` pairs) and
add `FloatCurveMode::SampledHdr` alongside `SampledSdr`. Measurements ran
on an AMD Ryzen 9 7950X (x86-64 AVX2+FMA3) and an Apple M6 (macOS arm64
NEON) at 4K (`3840 × 2160`, `8.29M` pixels) using zenbench 0.1.11 against
stock C Little CMS 2.20 and `moxcms 0.9.2`.

| Route at 4K (8.29M px) | Host | Exact Rust (`math-zen`) | Sampled Rust (`SampledSdr`/`Hdr`) | C Little CMS 2.20 | moxcms 0.9.2 (def / ext) |
|---|---|---:|---:|---:|---:|
| Display P3 `RGBF32` → sRGB | x86-64 | 242.7 ms | **30.9 ms** (268 Mpx/s) | 1,049.3 ms | 28.7 / 352.1 ms |
| Display P3 `RGBAF32` → sRGB | x86-64 | 253.6 ms | **34.4 ms** (241 Mpx/s) | 1,076.1 ms | 32.2 / 358.8 ms |
| Display P3 noise `RGBF32` → sRGB | x86-64 | 249.6 ms | **29.9 ms** (277 Mpx/s) | 1,122.6 ms | 24.8 / 380.2 ms |
| Adobe RGB `RGBF32` → sRGB | x86-64 | 240.0 ms | **29.2 ms** (284 Mpx/s) | 1,072.8 ms | 28.3 / 406.3 ms |
| Display P3 `RGBF32` → sRGB | Apple M6 | 213.3 ms | **27.6 ms** (301 Mpx/s) | 562.8 ms | 13.0 / 140.6 ms |
| Display P3 `RGBAF32` → sRGB | Apple M6 | 215.0 ms | **30.3 ms** (273 Mpx/s) | 568.8 ms | 14.3 / 140.4 ms |
| Display P3 noise `RGBF32` → sRGB | Apple M6 | 212.7 ms | **27.8 ms** (298 Mpx/s) | 607.6 ms | 12.7 / 191.4 ms |
| Adobe RGB `RGBF32` → sRGB | Apple M6 | 203.5 ms | **27.6 ms** (301 Mpx/s) | 547.2 ms | 12.8 / 206.6 ms |
| ACEScg Linear `[-0.25..100]` → sRGB (`SampledHdr`) | x86-64 | 241.8 ms | **19.1 ms** (433 Mpx/s) | — | 21.5 / 126.5 ms |
| Extended P3 `[-0.15..16]` → sRGB (`SampledHdr`) | x86-64 | 246.2 ms | **32.3 ms** (256 Mpx/s) | — | 21.9 / 333.1 ms |
| ST 2084 PQ 4096-tab float → P3 (`SampledHdr`) | x86-64 | 826.6 ms | **34.9 ms** (237 Mpx/s) | — | 26.3 / 1,081.8 ms |
| ACEScg Linear `[-0.25..100]` → sRGB (`SampledHdr`) | Apple M6 | 202.5 ms | **15.0 ms** (551 Mpx/s) | — | 11.7 / 57.8 ms |
| Extended P3 `[-0.15..16]` → sRGB (`SampledHdr`) | Apple M6 | 213.4 ms | **28.6 ms** (290 Mpx/s) | — | 11.5 / 130.5 ms |
| ST 2084 PQ 4096-tab float → P3 (`SampledHdr`) | Apple M6 | 309.5 ms | **30.9 ms** (268 Mpx/s) | — | 11.7 / 731.3 ms |

- **Accuracy**: On `p3-noise-rgbf32`, `SampledSdr` measured `1.19e-6` max abs delta vs C (`0.0` clipping distortion on the 2,218 out-of-range samples), whereas `moxcms 0.9.2` default clipped to `[0, 1]` (`2.813` max abs) and `moxcms 0.9.2` extended-range measured `2.50e-4` max abs. On HDR routes, `SampledHdr` measured `max_rel = 2.36e-7` on ACEScg Linear, `1.63e-6` on Extended P3, and `3.10e-5` max abs on ST 2084 PQ (`moxcms 0.9.2` default clipped HDR to `1.0`; extended-range measured `max_rel = 8.81e-5` and `8.75e-5`).
- **Plan build & RAM**: `FloatMatrixShaper::new` builds in `86.1 µs` (`SampledSdr`, `96 KiB`) and `211.7 µs` (`SampledHdr`, `128–256 KiB`) on x86-64 (`45.4 µs` / `112.2 µs` on Apple M6), vs `2,335 µs` (`371 µs` on Apple M6) for `moxcms 0.9.2` `create_transform`.

```sh
LCMS_BENCH_COMPARE_OUTPUTS=1 just bench-cms --group=p3-noise-rgbf32
LCMS_BENCH_COMPARE_OUTPUTS=1 just bench-cms --group=adobe-rgbf32
```

[moxcms 0.9.2 transform options](https://docs.rs/moxcms/0.9.2/moxcms/struct.TransformOptions.html)

## Exact packed float device-link CLUTs

The packed float worker handles a stock pipeline whose only stage is
a u16 CLUT, as well as plans with precomputed CLUT optimization data.
It selects the tetrahedral or four-dimensional kernel once per call.
CMYK input still uses ink percentages, and the RGB output stays
normalized. RGBA alpha is copied by the existing extra-channel path.
Foreign interpolation and formatters keep their normal dispatch.

On a Ryzen 9 7950X pinned to logical CPU 6, zenbench 0.1.11 interleaved
18 rounds per arm using deterministic random samples in 64 rows of
4,096 pixels. Both arms used the same 9-node-per-axis device link, Rust
1.99.1, thin LTO and runtime SIMD selection. These exploratory timings
had substantial variance. Peak benchmark RSS was 0.26 GiB.

| 262,144 pixels | Before | Fused |
|---|---:|---:|
| RGBF32 → RGBF32 | 17.86 ms | 8.79 ms |
| CMYKF32 → RGBF32 | 17.32 ms | 13.46 ms |

The C parity tests cover both stock and preoptimized tables, strided
rows and packed alpha, with AVX2 enabled and disabled. The multi-stage
ICC routes in issue 3 continue to use their linked PCS and curve
operations. [Timing data](../../benchmarks/float-device-link_2026-11-24.csv)

## Rust 1.101 `optimize(size)` / `optimize(speed)` impact (December 30, 2026)

Measured on AMD Ryzen 9 7950X (x86-64, single thread, `rustc 1.101.0`, thin LTO,
`codegen-units = 1`, default Cargo SIMD features without `-C target-cpu`,
exploratory `zenbench 0.1.11` iterate mode: 6 rounds per 4K RGB route, 20 rounds
per 4096-pixel CMYK row; `main` `ad858f3f` vs PR `#29` with `#[optimize(size)]`
on cold setup/I/O paths and `#[optimize(speed)]` on hot per-pixel kernels):

| Route (`cms_shootout`) | `opt-level = 3` (`main` → PR `#29`) | `opt-level = "s"` (`main` → PR `#29`) | `opt-level = "z"` (`main` → PR `#29`) |
|---|---:|---:|---:|
| Display P3 → sRGB `RGB8` (default) | 11.52 → **11.19 ms** (−2.8%) | 15.87 → **12.20 ms** (−23.1%) | 13.17 → **12.17 ms** (−7.6%) |
| Display P3 → sRGB `RGB8` (no-cache) | 11.72 → **11.36 ms** (−3.1%) | 16.31 → **12.03 ms** (−26.2%) | 12.81 → 12.92 ms (+0.9%) |
| Display P3 → sRGB `RGB16` (no-cache) | 50.44 → **39.53 ms** (−21.6%) | 52.70 → **51.97 ms** (−1.4%) | 87.58 → **50.71 ms** (−42.1%) |
| Display P3 → sRGB `RGBF32` (exact) | 250.8 → **246.3 ms** (−1.8%) | 709.9 → 712.6 ms (+0.4%) | 885.5 → **729.8 ms** (−17.6%) |
| Display P3 → sRGB `RGBF32` (sampled) | 27.48 → **26.13 ms** (−4.9%) | 30.29 → **29.46 ms** (−2.8%) | 39.95 → **30.09 ms** (−24.7%) |
| 17³ RGB CLUT `RGB8` (default) | 32.52 → **30.17 ms** (−7.2%) | 41.99 → **38.73 ms** (−7.7%) | 47.78 → **44.36 ms** (−7.2%) |
| 17³ RGB CLUT `RGB16` (no-cache) | 38.99 → 40.14 ms (+2.9%) | 52.55 → **51.05 ms** (−2.9%) | 72.52 → **50.76 ms** (−30.0%) |
| 9⁴ CMYK8 → `RGB8` (no-cache) | 16.44 → 16.95 µs (+3.1%) | 26.14 → **23.83 µs** (−8.8%) | 49.84 → **28.30 µs** (−43.2%) |

Key takeaways:
- **`opt-level = 3`:** No throughput regressions from `#[optimize(size)]` on cold
  I/O/setup paths; hot loops remain at full speed.
- **`opt-level = "s"` and `"z"`:** Annotating hot pixel kernels with
  `#[optimize(speed)]` recovers up to **26%** at `opt-level = "s"` (`RGB8`
  matrix-shaper) and **25–43%** at `opt-level = "z"` (`RGB16`, sampled `RGBF32`,
  3D/4D CLUTs) while cutting `wasm32-wasip1` `convert` size at `opt-level = "z"`
  by **40.7 KB** (`697 → 657 KB`; see [CODEGEN.md](CODEGEN.md#rust-1101-optimizesize--optimizespeed-december-30-2026)).
- Exact float `RGBF32` remains slower under global `opt-level = "s"`/`"z"`
  (`713–730 ms` vs `246 ms`) because `#[optimize(speed)]` does not override
  global size-opt inlining of transitive helpers; use `FloatCurveMode::SampledSdr`
  (`29–30 ms`) when compiling size-optimized float pipelines.
