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

## Current shootout (`v0.1.1`, December 8, 2026)

Measured on an AMD Ryzen 9 7950X (x86-64, single thread, `rustc 1.99.1`,
`gcc 11.4.0`, `zenbench 0.1.11`, release profile with thin LTO and `codegen-units = 1`,
no `-C target-cpu`; peak RSS `7.10 GiB` for the full 5-engine 4K suite under
`run-heavy`). Arms are interleaved within each group (6 rounds per 4K RGB
route, 20 rounds per 4096-pixel CMYK row).

Modes measured:
- **`lcms 0.1.1`**: default (Little CMS 2.20 bit-exact optimizer), `no-cache` (`flags::NO_CACHE`), `no-optimize` (`flags::NO_OPTIMIZE`, integer routes), and `SampledSdr` (`approximate_float_curves(true)`, float matrix routes).
- **C Little CMS 2.20**: stock `-O2 -fno-strict-aliasing` (`lcms-cref`, same C engine wrapped by `lcms2`).
- **`moxcms 0.9.2`**: `default` (`prefer_fixed_point: true`, `InterpolationMethod::Linear`, `BarycentricWeightScale::Low`, clamped float) and `high-prec` (`prefer_fixed_point: false`, `InterpolationMethod::Tetrahedral`, `BarycentricWeightScale::High`, `allow_extended_range_rgb_xyz: true`).
- **`qcms 0.3.0`**: 8-bit routes (`RGB8`, `RGBA8`, `CMYK8 → RGB8`) with `precache_output_transform()`.
- **`tintbox 0.5.0`** (`features = ["simd"]`): `Lcms2Compat` (stock Little CMS optimizer) and `AccurateFast` (`tintbox`'s default lossless `NO_OPTIMIZE` mode on integer routes). Note `tintbox`'s `simd` feature selects instruction sets at compile time via `wide` (SSE2 on default `x86-64` builds unless compiled with `-C target-cpu=x86-64-v3`), whereas `lcms`, `moxcms`, and `qcms` detect AVX2/SSE/NEON at runtime.

### Median throughput (`benchmarks/cms-shootout_2026-12-08.csv`, 155 arms)

| Source → sRGB | Format | `lcms 0.1.1` (def / no-cache / no-opt) | C Little CMS 2.20 (def / no-cache) | `moxcms 0.9.2` (def / high-prec) | `qcms 0.3.0` | `tintbox 0.5.0` (compat / acc-fast) |
|---|---|---:|---:|---:|---:|---:|
| Display P3 | `RGB8` (4K) | **11.6** / 12.0 / 814.5 ms | 57.3 / 57.2 ms | 10.0 / 26.7 ms | 9.5 ms | 68.9 / 779.9 ms |
| Display P3 | `RGBA8` (4K) | **20.1** / 19.9 / 827.0 ms | 89.6 / 88.9 ms | 9.7 / 26.0 ms | 10.8 ms | 127.6 / 807.2 ms |
| Display P3 (noise) | `RGB8` (4K) | **12.8** / **12.1** / 851.2 ms | 59.9 / 56.6 ms | 9.2 / 27.8 ms | 9.5 ms | 68.9 / 835.1 ms |
| Display P3 | `RGB16` (4K) | **41.3** / **37.0** / 769.8 ms | 111.4 / 89.2 ms | 32.1 / 32.6 ms | — | 201.6 / 1,044 ms |
| Display P3 (noise) | `RGB16` (4K) | **43.3** / **41.2** / 799.1 ms | 141.1 / 131.4 ms | 33.3 / 32.5 ms | — | 251.9 / 1,174 ms |
| Display P3 | `RGBF32` (4K) | **248.3 ms** (exact) / **29.0 ms** (sampled) | 1,116.7 ms | 28.3 / 363.2 ms | — | 1,145.5 ms |
| Display P3 | `RGBAF32` (4K) | **254.8 ms** (exact) / **34.8 ms** (sampled) | 1,130.0 ms | 29.5 / 361.7 ms | — | 1,147.2 ms |
| Display P3 (noise) | `RGBF32` (4K) | **257.4 ms** (exact) / **30.5 ms** (sampled) | 1,174.3 ms | 25.7 / 390.3 ms | — | 1,212.6 ms |
| Adobe RGB | `RGB8` (4K) | **11.9** / **11.5** / 772.2 ms | 55.1 / 54.6 ms | 9.2 / 26.1 ms | 9.1 ms | 65.4 / 738.3 ms |
| Adobe RGB | `RGBF32` (4K) | **244.9 ms** (exact) / **29.0 ms** (sampled) | 1,136.5 ms | 26.5 / 405.9 ms | — | 1,150.9 ms |
| RGB 17³ CLUT | `RGB8` (4K) | **30.6** / **25.1** / 1,175 ms | 124.5 / 110.8 ms | 23.4 / 28.2 ms | 132.4 ms | 138.1 / 1,200 ms |
| RGB 17³ CLUT (noise) | `RGB8` (4K) | **32.6** / **26.9** / 1,189 ms | 158.8 / 160.7 ms | 25.7 / 95.7 ms | 222.3 ms | 178.9 / 1,218 ms |
| RGB 17³ CLUT | `RGB16` (4K) | **41.6** / **37.1** / 1,154 ms | 111.5 / 93.1 ms | 26.9 / 36.6 ms | — | 210.0 / 1,323 ms |
| RGB 17³ CLUT (noise) | `RGB16` (4K) | **43.2** / **40.5** / 1,170 ms | 140.9 / 132.2 ms | 29.1 / 117.1 ms | — | 248.6 / 1,320 ms |
| RGB 17³ CLUT | `RGBF32` (4K) | **504.3 ms** | 1,553.1 ms | 51.0 / 60.0 ms | — | 1,451.2 ms |
| CMYK 9⁴ CLUT | `CMYK8 → RGB8` (4096 px) | **17.4** / **17.0** / 657.3 µs | 111.2 / 108.7 µs | 21.5 / 23.9 µs | 110.3 µs | 288.9 / 816.8 µs |
| CMYK 9⁴ CLUT | `CMYK16 → RGB16` (4096 px) | **22.1** / **21.3** / 653.6 µs | 108.5 / 99.5 µs | 20.6 / 32.7 µs | — | 280.8 / 819.9 µs |
| CMYK 9⁴ CLUT | `CMYKF32 → RGBF32` (4096 px) | **281.2 µs** | 839.3 µs | 36.4 / 40.7 µs | — | 906.8 µs |

### Accuracy vs exact `f64` reference (`LCMS_BENCH_COMPARE_OUTPUTS=1`)

Each engine's first-row output is measured against an **unoptimized double-precision reference** (`C Little CMS 2.20` with `flags::NO_OPTIMIZE` and `Format::RGB_DBL`/`CMYK_DBL → RGB_DBL`, converting raw `u8`/`u16`/`f32` inputs without intermediate quantization). On every route, `lcms` (default) and `tintbox` (`Lcms2Compat`) match stock C Little CMS 2.20 bit-for-bit (`0 / N` differing samples), and `lcms` (`NO_OPTIMIZE`) and `tintbox` (`AccurateFast`) achieve **`0` LSB max error** (continuous `≤ 0.50` LSB — mathematically optimal rounding to `f64`).

**Integer routes (`max LSB` / `RMSE LSB` / `% ≥ 1 LSB` vs exact `f64`):**

| Route | `lcms` / C 2.20 / `tintbox` (default) | `lcms` (`NO_OPTIMIZE`) / `tintbox` (`AccurateFast`) | `moxcms` (default) | `moxcms` (`high-prec`) | `qcms 0.3.0` |
|---|---|---|---|---|---|
| `p3-rgb8` | `1` / `0.274` / `0.8%` | `0` / `0.274` / `0.0%` | `1` / `0.279` / `2.1%` | `1` / `0.276` / `1.4%` | `1` / `0.276` / `1.3%` |
| `p3-noise-rgb8` | `1` / `0.259` / `1.0%` | `0` / `0.259` / `0.0%` | `1` / `0.270` / `3.4%` | `1` / `0.264` / `2.5%` | `1` / `0.262` / `1.8%` |
| `adobe-rgb8` | `1` / `0.271` / `0.7%` | `0` / `0.271` / `0.0%` | `1` / `0.282` / `4.0%` | `1` / `0.276` / `3.4%` | `1` / `0.277` / `2.0%` |
| `p3-rgb16` | `523` / `57.3` / `59.1%` | `0` / `0.264` / `0.0%` | **`7` / `0.726` / `27.6%`** | **`7` / `0.726` / `27.6%`** | — |
| `p3-noise-rgb16` | `3,220` / `143.9` / `67.2%` | `0` / `0.259` / `0.0%` | **`7` / `0.842` / `27.1%`** | **`7` / `0.842` / `27.1%`** | — |
| `lut-noise-rgb8` | `1` / `0.166` / `2.4%` | `0` / `0.154` / `0.0%` | `2` / `0.470` / `24.2%` | `2` / `0.253` / `7.3%` | `18` / `2.432` / `63.6%` |
| `lut-noise-rgb16` | `167` / `19.0` / `86.6%` | `0` / `0.287` / `0.0%` | `523` / `107.8` / `99.6%` | `539` / `32.2` / `95.9%` | — |
| `lut-cmyk8-rgb8` | `3` / `0.391` / `8.1%` | `0` / `0.285` / `0.0%` | `4` / `0.678` / `45.8%` | **`1` / `0.401` / `22.0%`** | `5` / `1.045` / `41.7%` |
| `lut-cmyk16-rgb16` | `626` / `73.8` / `91.3%` | `0` / `0.280` / `0.0%` | `933` / `130.4` / `94.5%` | **`293` / `55.4` / `92.7%`** | — |

**Float routes (`max abs` / `RMSE`, full range and in-gamut `[0, 1]`, vs exact `f64`):**

| Route | `lcms` / C 2.20 / `tintbox` (exact) | `lcms` (`SampledSdr`) | `moxcms` (default) | `moxcms` (`high-prec`) |
|---|---|---|---|---|
| `p3-rgbf32` | `0.00` / `0.00` | `5.96e-7` / `1.19e-7` (ig `3.58e-7`) | `1.21` / `1.43e-1` (ig `3.59e-4`) | `1.10e-4` / `1.29e-5` (ig `1.07e-5`) |
| `p3-noise-rgbf32` | `0.00` / `0.00` | `1.19e-6` / `1.91e-7` (ig `7.58e-7`) | `2.81` / `3.54e-1` (ig `1.42e-3`) | `2.50e-4` / `3.24e-5` (ig `8.34e-6`) |
| `adobe-rgbf32` | `0.00` / `0.00` | `4.17e-7` / `1.05e-7` (ig `4.17e-7`) | `5.46e-1` / `6.07e-2` (ig `5.51e-4`) | `4.79e-5` / `5.27e-6` (ig `9.14e-6`) |
| `lut-rgbf32` | `0.00` / `0.00` | — | `3.40e-3` / `1.18e-3` (`1,127` u8) | `2.08e-3` / `3.21e-4` (`510` u8) |
| `lut-cmykf32-rgbf32` | `0.00` / `0.00` | — | `2.19` / `2.39e-1` (ig `3.44e-3`) | `7.56e-3` / `9.17e-4` (ig `2.01e-3`) |

Key takeaways from pairing speed with `f64` error:
- **16-bit matrix-shapers (`p3-rgb16`, `p3-noise-rgb16`):** Stock Little CMS 2.20 resamples 16-bit matrix-shapers into a 33³ tetrahedral CLUT, which causes shadow-toe sag (`523`–`3,220` LSB max error vs `f64`). `moxcms` evaluates 16-bit matrix-shapers directly (`7` LSB max, `0.73`–`0.84` RMSE) at `32.5 ms`. If you need exact 16-bit matrix-shaper output from `lcms`, pass `flags::NO_OPTIMIZE` (`0` LSB error, `770`–`799 ms`) or use `RGB_FLT` with `FloatCurveMode::SampledSdr` (`30.5 ms`, `1.2e-6` max error ≈ `0.08` 16-bit LSB!).
- **8-bit & 16-bit 3D CLUTs (`lut-noise-rgb8`/`16`):** `lcms` (`no-cache`) is both **2.9–3.6× faster** (`26.9` / `40.5 ms` vs `95.7` / `117.1 ms`) and **more accurate** (`1` / `167` LSB max vs `2` / `539` LSB max) than `moxcms` `high-prec`.
- **4D CMYK integer CLUTs (`lut-cmyk8`/`16`):** `lcms` (`no-cache`) is the fastest (`17.0 µs` / `21.3 µs`). `moxcms` `high-prec` achieves lower max error (`1` LSB on `CMYK8`, `293` LSB on `CMYK16` vs `3` / `626` LSB for Little CMS's 17⁴ baked CLUT) at `23.9 µs` / `32.7 µs`.
- **Float matrix-shapers (`p3-noise-rgbf32`):** `lcms` `SampledSdr` (`30.5 ms`) is **12.8× faster** and **~210× lower max error** (`1.19e-6` vs `2.50e-4`) than `moxcms` `high-prec` (`390.3 ms`), while preserving all out-of-gamut floats (`moxcms` default runs in `25.7 ms` by clipping out-of-gamut values to `[0, 1]`). Even exact `lcms` (`257.4 ms`, `0.00` error) is `1.5×` faster than `moxcms` `high-prec`.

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
