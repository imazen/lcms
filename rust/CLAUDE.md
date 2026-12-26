# lcms Rust Port Rules

## START HERE

New to this port, or resuming after a gap? Read
**`docs/WORKING-ON-THIS.md`** before your first change — the port loop,
discipline, and numeric traps. `docs/PORTING.md` maps C files to Rust
modules and the gate for each.

## Conformance mandate

Lcms2Exact is the compatibility default. Keep each differential oracle
gate bit-exact across its declared sweep. Investigate divergences at the
first failing input and preserve established expectations.

SpecExact is the opt-in ICC.1 behavior. Test it against the normative
clauses and the independent checker in `tests/support/icc_spec.rs`. Record
writable cases, typed refusals and unimplemented semantics in
[CONFORMANCE.md](docs/CONFORMANCE.md). Keep work bounded to the requested gate.

## Envelope guards (settled facts — don't re-derive)

1. **The oracle is lcms2.20 upstream, unmodified**, at `reference/lcms2`
   (submodule → mm2/Little-CMS, tag `lcms2.20`, commit `7717fce`). If it ever
   needs a patch, that moves to an imazen fork; say so loudly.
2. **The oracle build flags are the contract**: `cc -O2
   -fno-strict-aliasing`. Changing them changes what "bit-exact" means
   (`sincos` merging, `pow` lowering). Bump `STAMP`/comment loudly if flags
   ever change. **One exception (2026-12-02, stamp v4):** 32-bit x86 adds
   `-msse2 -mfpmath=sse`, because C's default x87 math rounds differently
   from Rust's SSE2 i686 targets (a one-code RGB_FLT difference in
   `api_c_parity` before the change). **Stamp v7 (2026-12-02), every
   non-MSVC target:** `-ffp-contract=off` (clang/GCC fuse a*b+c on aarch64;
   Rust never does). A no-op on x86_64: the full suite was unchanged there.
3. **The oracle runs the port's math provider.** `lcms-cref`'s `math_abi` defines
   `pow`/`sin`/... (and `sincos`, Apple's `__sincos_stret`/`__exp10`) so C
   resolves them to the same deterministic provider `lcms` uses (`math-zen`
   by default, or `math-libm` when opted in).
   On Windows, stamp v8 force-includes `shims/windows_math.h` in the C
   oracle so it calls private `lcms_cref_*` symbols without colliding with
   the CRT. `LCMS_CREF_MATH=sys` keeps the system math calls intact.
   Linux x64 runs the full parity suite in CI. Linux aarch64 (glibc) and
   macOS arm64 each have one documented non-ASCII MLU difference.
   - **aarch64 Linux** (`text_and_desc_mlu`): `char` and `wchar_t` are
     unsigned there, signed on x86_64. `cmsMLUsetASCII` widens each byte
     with `(wchar_t)c` and `cmsMLUgetASCII` keeps `wc < 0xff`, so a v2
     'desc' Unicode part reads 0x00C2 for 'Â' instead of x86's 0xFFC2.
     `-fsigned-char` only moves the difference to the 'text' type ('?'),
     since no flag changes wchar_t's sign.
   - **macOS** (`mlu_multi_entry`): upstream's `#if (WCHAR_MAX > 0xFFFF)` in
     cmstypes.c is false under glibc (header not included) and true on
     macOS, so C writes '?' for astral MLU characters there.
   The port follows x86_64 glibc in both. Windows x64 CI runs
   `api_c_parity`, `lcms2_shim_c_parity` and `c_parity_pcs`. Keep the ICC
   platform field in byte comparisons. New profiles use `MSFT` on Windows
   and `APPL` elsewhere, following `cmsCreateProfilePlaceholder`.

## Known Bugs

The C stage-retrieval test must pass one output pointer for each expected
stage after the type arguments to `cmsPipelineCheckAndRetreiveStages`.
The successful match reads those pointers and writes the retrieved stages.
The gate now verifies both stage addresses and the mismatched-type result.

All PostScript parity cases in one test binary must take `PS_LOCK` before
calling the C emitters. The C oracle shares a current output column across
calls, so concurrent emitters can change the hex wrapping of either call.

The release `c_parity_xform2` optimizer fixtures used to pass four pixels
to C with buffers too short for their RGB16, Lab16, or CMYK16 formats.
The out-of-bounds stores could show up later as a crash in `cmsCloseProfile`.
Size these fixtures from the format and four-pixel count with native word
alignment. A C `cmsCIExyYTRIPLE` also requires all nine doubles, including
the three Y values.

When reusing the stamped C archive, the build script must still report
the selected `LCMS_CREF_MATH` mode to Cargo. Dropping `math_sys` on that
path silently changes a stock-C benchmark to shared-math mode.

- Issue 3 exposed fused transform loops that bypassed formatter behavior.
  RGBA float CLUT writes must preserve the fourth lane after the extra-channel
  pass, including when alpha copy is disabled. CMYK float CLUTs use ink
  percentages at the pixel boundary. Gray16 curve fusion requires plain Gray16
  output, and Lab v2 CLUT output needs the Lab v2 packer.
- `c_parity_xform_matrix` compares these routes with the C oracle. Its float
  fixture checks the stock pipeline before supplying the same optimized CLUT
  explicitly because the stock optimizer does not resample float formats.

## Habits

- Report what you ran, not what you believe.
- A gate that never saw a divergence is worth less than one that went red once.
- When wrong, correct it in place — doc, comment, commit message.


## Oracle harness bugs fixed after the SpecExact audit

- `c_parity_io1e` passed a 12-byte ICC date record to a C API that copies a
  native `struct tm`. The test shim now keeps native storage on the C side.
- `c_parity_pack` passed an 8-byte buffer to a four-plane transform with
  two pixels and a four-byte plane stride. The fixture now allocates every
  plane and compares transformed bytes and padding.
