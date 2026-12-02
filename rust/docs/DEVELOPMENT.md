# Developing lcms

How to build, test and benchmark the port. The [porting map](../../PORTING.md)
lists each module's differential gate; [WORKING-ON-THIS.md](WORKING-ON-THIS.md)
covers the port loop and its numeric traps.

## Testing on a fresh box

```bash
git clone --recurse-submodules https://github.com/imazen/lcms && cd lcms
cd rust && cargo test --workspace --features "little-cms-api lcms2-api"
```

The C oracle is built by cargo (`lcms-cref/build.rs` runs `cc` over
`reference/lcms2/src/*.c`) — needs a C compiler, nothing else.

The `just` recipes cover the rest:

```bash
just verify     # the full gate: cargo tests + testbed + api-doc check + diffs
just test       # the workspace cargo tests (the c_parity_* oracle gates)
just testbed    # build+run upstream testcms2 against both; pass/fail counts
just bench      # C-vs-Rust MPix/s table + differential-dump counts
just c-oracle   # just the oracle static lib (bench/out/liblcms2_c.a)
just coverage   # source-based coverage of the lcms crate (cargo-llvm-cov)
just coverage-testbed  # two-sided coverage through testcms2 (C vs Rust)
just api-doc    # regenerate docs/public-api/*.txt snapshots
```

Coverage is measured on **both** sides through the upstream testbed
(`just coverage-testbed` builds each lib instrumented and runs `testcms2`
against it):

| | lines | functions |
|---|---|---|
| C oracle (`liblcms2_c`) | ~74% | ~83% |
| Rust (`liblcms2_ffi`) | ~67% | ~68% |

The gap is the foreign-plugin checks `testplugin.c` exercises (the C
testbed runs 161 checks, the Rust build runs the 144 it supports). Neither
side approaches 100% — lcms2 carries error paths and uncommon formats the
suite doesn't reach. `just coverage` (`cargo llvm-cov` on the `cargo test`
parity gates) is the deeper kernel-level number: `intrp` 91%, `pcs` 95%,
`mtrx`/`half`/`cam02` ~100%.

## Benchmarks (historical)

Historical results from `just bench` (best of 10, `release` build). They
predate a recorded benchmark revision and environment; the dated, paired
measurements are in [TRANSFORM-THROUGHPUT.md](TRANSFORM-THROUGHPUT.md).

| path | Rust | C oracle | rust/c |
|---|---|---|---|
| 16-bit CLUT | ~100 MPix/s | ~67 MPix/s | ~1.5× |
| 8-bit CMYK | ~45 MPix/s | ~35 MPix/s | ~1.3× |
| 8-bit SAME MatShaper | ~980 MPix/s | ~260 MPix/s | ~3.8× |
| 8-bit curves | ~950 MPix/s | ~230 MPix/s | ~4× |
| 16-bit curves | ~1.6 kMPix/s | ~250 MPix/s | ~6× |
| 32-bit float CLUT | ~6.7 MPix/s | ~6.4 MPix/s | ~1.05× |

The 32-bit float paths sit at ~0.94–1.05× of C — roughly parity.
The C column is stock Little CMS 2.20, built without its Fast Float or
Multithreaded plug-ins.

`rust/bench/*.c` are the benchmark sources, linked once against
`liblcms2_ffi.so` (the Rust build) and once against `liblcms2_c.a` (the oracle
built from `reference/lcms2/src/*.c` with `cc -O2 -fno-strict-aliasing` — the
same flags the `lcms-cref` differential oracle uses). `just bench` builds
both, runs each benchmark in the upstream testbed dir, and prints the
side-by-side table plus the differential-dump counts.

See [linked consumer code size](CODEGEN.md) for matching Rust and
C executables on x86-64 Linux, Apple ARM64, and WASI.
