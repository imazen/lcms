# lcms [![CI](https://img.shields.io/github/actions/workflow/status/imazen/lcms/ci.yml?style=flat-square&label=CI)](https://github.com/imazen/lcms/actions/workflows/ci.yml) [![crates.io](https://img.shields.io/crates/v/lcms?style=flat-square)](https://crates.io/crates/lcms) [![lib.rs](https://img.shields.io/crates/v/lcms?style=flat-square&label=lib.rs&color=blue)](https://lib.rs/crates/lcms) [![docs.rs](https://img.shields.io/docsrs/lcms?style=flat-square)](https://docs.rs/lcms) [![license](https://img.shields.io/crates/l/lcms?style=flat-square)](https://github.com/imazen/lcms#license)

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
- **`#![forbid(unsafe_code)]`.** SIMD comes from runtime CPU dispatch.
- **Migration.** The `lcms2-api` feature follows most of the API of the
  [`lcms2`](https://crates.io/crates/lcms2) crate.

Rust 1.89 or later · MIT or Apache-2.0.

## Quick start

```toml
[dependencies]
lcms = "0.1"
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
transforms, cancellation, and the `lcms2` migration layer.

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
  dated measurements against Little CMS and moxcms.
- [Developing](https://github.com/imazen/lcms/blob/main/rust/docs/DEVELOPMENT.md):
  building, the test gates, benchmarks and coverage.

## License

Licensed under either of
[MIT](https://github.com/imazen/lcms/blob/main/LICENSE-MIT) or
[Apache-2.0](https://github.com/imazen/lcms/blob/main/LICENSE-APACHE), at
your option.

The `reference/lcms2` submodule keeps its upstream MIT license. The Rust
port is a derivative work of that MIT-licensed C source; its copyright
notice ships with the crate as
[LICENSE-LCMS2-MIT](https://github.com/imazen/lcms/blob/main/LICENSE-LCMS2-MIT).
The default `math-zen` transcendental implementations (`pow`, `exp`,
`exp2`, `log`, `log2`) are safe-Rust ports of Arm Optimized Routines
(MIT); their notice ships as
[LICENSE-ARM-MIT](https://github.com/imazen/lcms/blob/main/LICENSE-ARM-MIT).

## AI-Generated Code Notice

Developed with AI coding assistance. Not all code has been manually
line-reviewed; review critical paths before production use.

## Acknowledgments

- [Little CMS](https://github.com/mm2/Little-CMS) (Martí Maria Saguer): the
  C library this port is built on.
- [Arm Optimized Routines](https://github.com/ARM-software/optimized-routines):
  reference double-precision `pow`/`exp`/`log` algorithms ported into
  `math-zen`.
