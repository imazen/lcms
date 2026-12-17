//! `cmsxform.c` — `_cmsTRANSFORM`: links profiles into one pipeline via
//! `cnvrt`, binds pack formatters, and drives the eval loops.
//! `xform` selects the eval loop; cache/adaptation state live on the struct.

use crate::cnvrt;
use crate::context::Context;
use crate::lut::Pipeline;
use crate::pack::{
    CMS_PACK_FLAGS_16BITS, CMS_PACK_FLAGS_FLOAT, Formatter, FormatterDir, PackInfo,
    get_formatter_ctx, t_channels,
};
use crate::profile::IccProfile;
use crate::types::{CieXyz, INTENT_PERCEPTUAL};

pub const FLAGS_NOOPTIMIZE: u32 = 0x0100;
pub const FLAGS_NOCACHE: u32 = 0x0040;
pub const FLAGS_HIGHRESPRECALC: u32 = 0x0400;
pub const FLAGS_LOWRESPRECALC: u32 = 0x0800;
pub const FLAGS_NULLTRANSFORM: u32 = 0x0200;
pub const FLAGS_GAMUTCHECK: u32 = 0x1000;
pub const FLAGS_COPY_ALPHA: u32 = 0x04000000;
pub const FLAGS_CAN_CHANGE_FORMATTER: u32 = 0x02000000;

pub const MAX_CHANNELS: usize = 16;

/// `cmsStride`
#[derive(Clone, Copy, Default)]
pub struct Stride {
    pub bytes_per_line_in: u32,
    pub bytes_per_line_out: u32,
    pub bytes_per_plane_in: u32,
    pub bytes_per_plane_out: u32,
}

/// Per-pixel input/output formatters for a live transform.
#[derive(Clone, Copy)]
enum Fmt {
    F16 {
        unroll: crate::pack::Unpack16Fn,
        pack: crate::pack::Pack16Fn,
    },
    F32 {
        unroll: crate::pack::UnpackF32Fn,
        pack: crate::pack::PackF32Fn,
    },
    /// `UnrollNothing`/`PackNothing` — both formats 0, used by linkicc
    Noop,
}

/// Which eval loop `xform` dispatches to — the C `xform` fn pointer.
#[derive(Clone, Copy, PartialEq)]
pub enum Worker {
    Precalculated,
    PrecalculatedGamutCheck,
    Cached,
    CachedGamutCheck,
    Null,
    Float,
    NullFloat,
    Noop,
    /// A C `cmsPluginTransform`-supplied `_cmsTransformFn` — dispatched
    /// through `XFORM_HOOKS` with a C-ABI `_cmstransform_struct` view.
    Foreign,
}

/// `_cmsTRANSFORM::OldXform` + plugin user data — raw C fn ptrs/addresses.
#[derive(Clone, Copy)]
pub struct ForeignXform {
    /// The C `_cmsTransformFn` returned by the factory.
    pub old_xform: usize,
    /// `UserData` out-param from the factory.
    pub user_data: usize,
    /// `FreePrivateDataFn` out-param (0 = none).
    pub free_fn: usize,
}

/// `_cmsTRANSFORM`
/// `_cmsCACHE` — the only mutable state during `do_transform`: the
/// 16-bit in/out pixel cache (seeded by the zero eval at link).
/// Per-request scratch — ~64 bytes, cloneable for parallel chunks.
#[derive(Clone)]
pub struct TransformScratch {
    pub cache_in: [u16; MAX_CHANNELS],
    pub cache_out: [u16; MAX_CHANNELS],
}

/// The immutable transform plan — pipelines, flattened interp tables,
/// format descriptors. `Sync`: build once, `Arc`-share, evaluate from
/// many threads (each with its own `TransformScratch`).
pub struct TransformPlan {
    pub input_format: u32,
    pub output_format: u32,
    pub lut: Option<Pipeline>,
    pub gamut_check: Option<Pipeline>,
    pub alarm_codes: [u16; MAX_CHANNELS],
    pub ctx: Option<Context>,
    pub stride: Stride,
    fmt: Fmt,
    pub worker: Worker,
    /// Seed for a fresh `TransformScratch` (post-zero-eval cache state)
    pub scratch_seed: TransformScratch,
    /// entry/exit color-space signatures
    pub entry_color_space: u32,
    pub exit_color_space: u32,
    pub rendering_intent: u32,
    pub dw_flags: u32,
    pub entry_white_point: CieXyz,
    pub exit_white_point: CieXyz,
    /// transform-plugin user data
    pub user_data: Option<Box<dyn std::any::Any + Send + Sync>>,
    /// C plugin transform (`cmsPluginTransform` factory result)
    pub foreign: Option<ForeignXform>,
    /// `_cmsTRANSFORM::InputColorant` — dup of the input profile's colorant table
    pub input_colorants: Option<crate::named::NamedColorList>,
    /// `_cmsTRANSFORM::OutputColorant` — dup of the output profile's colorant table
    pub output_colorants: Option<crate::named::NamedColorList>,
    /// `Sequence` — the linked profiles' descriptions, kept under
    /// `cmsFLAGS_KEEP_SEQUENCE` for `cmsTransform2DeviceLink`.
    pub sequence: Option<crate::named::ProfileSeqDesc>,
    // Only the high-level Plan freezes the prepared lookup tables.
    mat_shaper8: Option<PackedMatShaper8>,
    packed_gray8: Option<PackedGray8>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    packed_rgb_clut: Option<Box<crate::packed_rgb_clut::PackedRgbClut>>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    packed_cmyk_clut: Option<Box<crate::packed_rgb_clut::PackedCmykClut>>,
    float_matrix_shaper: Option<Box<crate::float_lut::FloatMatrixShaper>>,
}

/// `cmsTRANSFORM` — plan + per-run scratch. Field access resolves to
/// the plan via `Deref`; `do_transform` mutates only `scratch`.
pub struct Transform {
    pub plan: TransformPlan,
    pub scratch: TransformScratch,
}

impl std::ops::Deref for Transform {
    type Target = TransformPlan;
    fn deref(&self) -> &TransformPlan {
        &self.plan
    }
}
impl std::ops::DerefMut for Transform {
    fn deref_mut(&mut self) -> &mut TransformPlan {
        &mut self.plan
    }
}

fn pixel_size(fmt: u32) -> u32 {
    let b = crate::pack::t_bytes(fmt);
    if b == 0 { 8 } else { b }
}

type MatShaper8Columns = [[[i32; 4]; 256]; 3];
type ByteShaper = [u8; 16385];

enum PackedMatShaper8Output {
    Shared(Box<[u8]>),
    Separate(Box<[u8]>),
}

impl PackedMatShaper8Output {
    fn channels(&self) -> [&ByteShaper; 3] {
        match self {
            Self::Shared(table) => [table.as_ref().try_into().unwrap(); 3],
            Self::Separate(tables) => {
                let (channels, _) = tables.as_chunks::<16385>();
                [&channels[0], &channels[1], &channels[2]]
            }
        }
    }
}

struct PackedMatShaper8 {
    columns: Box<MatShaper8Columns>,
    output: PackedMatShaper8Output,
    offset: [i32; 3],
}

enum PackedGray8Table {
    One(Box<[u8; 256]>),
    // Power-of-two lookup stride. Never write the padding byte to output alpha.
    Rgb(Box<[[u8; 4]; 256]>),
    Inks16(Box<[[u8; 8]; 256]>),
}

struct PackedGray8 {
    table: PackedGray8Table,
    out_stride: usize,
}

#[inline(always)]
fn mat_shaper_same_fmt_kernel<
    T: magetypes::simd::backends::I32x4Backend,
    const PIXEL: usize,
    const REVERSE: bool,
    const COPY_ALPHA: bool,
>(
    token: T,
    prepared: &PackedMatShaper8,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    use magetypes::simd::generic::i32x4;
    let [r, g, b] = prepared.columns.as_ref();
    let [sr, sg, sb] = prepared.output.channels();
    let [ro, go, bo] = prepared.offset;
    let offset = i32x4::from_array_t(token, [ro, go, bo, 0]);
    let zero = i32x4::splat_t(token, 0);
    let max = i32x4::splat_t(token, 16384);
    let (ri, bi) = if REVERSE { (2, 0) } else { (0, 2) };
    let row_bytes = ppl as usize * PIXEL;
    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let (src, _) = input[i..i + row_bytes].as_chunks::<PIXEL>();
        let (dst, _) = output[o..o + row_bytes].as_chunks_mut::<PIXEL>();
        for (s, d) in src.iter().zip(dst) {
            let red = i32x4::load_t(token, &r[s[ri] as usize]);
            let green = i32x4::load_t(token, &g[s[1] as usize]);
            let blue = i32x4::load_t(token, &b[s[bi] as usize]);
            let [ro, go, bo, _] = (red + green + blue + offset)
                .shr_arithmetic::<14>()
                .max(zero)
                .min(max)
                .to_array();
            let c0 = sr[ro as usize];
            let c1 = sg[go as usize];
            let c2 = sb[bo as usize];
            d[ri] = c0;
            d[1] = c1;
            d[bi] = c2;
            if PIXEL == 4 && COPY_ALPHA {
                d[3] = s[3];
            }
        }
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn mat_shaper_cross_fmt_kernel<T: magetypes::simd::backends::I32x4Backend>(
    token: T,
    prepared: &PackedMatShaper8,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    in_px: usize,
    out_px: usize,
    in_rev: bool,
    out_rev: bool,
    copy_alpha: bool,
) {
    use magetypes::simd::generic::i32x4;
    let [r, g, b] = prepared.columns.as_ref();
    let [sr, sg, sb] = prepared.output.channels();
    let [ro, go, bo] = prepared.offset;
    let offset = i32x4::from_array_t(token, [ro, go, bo, 0]);
    let zero = i32x4::splat_t(token, 0);
    let max = i32x4::splat_t(token, 16384);
    let in_row = ppl as usize * in_px;
    let out_row = ppl as usize * out_px;
    let do_alpha = in_px == 4 && out_px == 4 && copy_alpha;
    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let iline = &input[i..i + in_row];
        let oline = &mut output[o..o + out_row];
        for (s, d) in iline
            .chunks_exact(in_px)
            .zip(oline.chunks_exact_mut(out_px))
        {
            let (sr_b, sg_b, sb_b) = if in_rev {
                (s[2], s[1], s[0])
            } else {
                (s[0], s[1], s[2])
            };
            let red = i32x4::load_t(token, &r[sr_b as usize]);
            let green = i32x4::load_t(token, &g[sg_b as usize]);
            let blue = i32x4::load_t(token, &b[sb_b as usize]);
            let [ro, go, bo, _] = (red + green + blue + offset)
                .shr_arithmetic::<14>()
                .max(zero)
                .min(max)
                .to_array();
            let c0 = sr[ro as usize];
            let c1 = sg[go as usize];
            let c2 = sb[bo as usize];
            if out_rev {
                d[2] = c0;
                d[1] = c1;
                d[0] = c2;
            } else {
                d[0] = c0;
                d[1] = c1;
                d[2] = c2;
            }
            if do_alpha {
                d[3] = s[3];
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[archmage::attune(_v3_t, _neon_t, _wasm128_t, _scalar_t)]
fn packed_mat_shaper8_run(
    token: Token,
    prepared: &PackedMatShaper8,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    in_fmt: u32,
    out_fmt: u32,
    copy_alpha: bool,
) {
    match (in_fmt, out_fmt, copy_alpha) {
        (RGB8, RGB8, _) => {
            mat_shaper_same_fmt_kernel::<_, 3, false, false>(
                token, prepared, input, output, ppl, lines, stride,
            );
        }
        (RGBA8, RGBA8, true) => {
            mat_shaper_same_fmt_kernel::<_, 4, false, true>(
                token, prepared, input, output, ppl, lines, stride,
            );
        }
        (RGBA8, RGBA8, false) => {
            mat_shaper_same_fmt_kernel::<_, 4, false, false>(
                token, prepared, input, output, ppl, lines, stride,
            );
        }
        (BGR8, BGR8, _) => {
            mat_shaper_same_fmt_kernel::<_, 3, true, false>(
                token, prepared, input, output, ppl, lines, stride,
            );
        }
        (BGRA8, BGRA8, true) => {
            mat_shaper_same_fmt_kernel::<_, 4, true, true>(
                token, prepared, input, output, ppl, lines, stride,
            );
        }
        (BGRA8, BGRA8, false) => {
            mat_shaper_same_fmt_kernel::<_, 4, true, false>(
                token, prepared, input, output, ppl, lines, stride,
            );
        }
        _ => {
            let in_px = if matches!(in_fmt, RGBA8 | BGRA8) {
                4
            } else {
                3
            };
            let out_px = if matches!(out_fmt, RGBA8 | BGRA8) {
                4
            } else {
                3
            };
            let in_rev = matches!(in_fmt, BGR8 | BGRA8);
            let out_rev = matches!(out_fmt, BGR8 | BGRA8);
            mat_shaper_cross_fmt_kernel(
                token, prepared, input, output, ppl, lines, stride, in_px, out_px, in_rev, out_rev,
                copy_alpha,
            );
        }
    }
}

fn apply_packed_gray8(
    prepared: &PackedGray8,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    cache_update: Option<(&crate::lut::Pipeline, &mut TransformScratch)>,
) {
    let n = ppl as usize;
    let out_row = n * prepared.out_stride;
    match (&prepared.table, prepared.out_stride) {
        (PackedGray8Table::One(tab), 1) => {
            for row in 0..lines as usize {
                let i = row * stride.bytes_per_line_in as usize;
                let o = row * stride.bytes_per_line_out as usize;
                let src = &input[i..i + n];
                let dst = &mut output[o..o + n];
                for (&s, d) in src.iter().zip(dst) {
                    *d = tab[s as usize];
                }
            }
        }
        (PackedGray8Table::Rgb(tab), 3) => {
            for row in 0..lines as usize {
                let i = row * stride.bytes_per_line_in as usize;
                let o = row * stride.bytes_per_line_out as usize;
                let src = &input[i..i + n];
                let (dst, _) = output[o..o + out_row].as_chunks_mut::<3>();
                for (&s, d) in src.iter().zip(dst) {
                    d.copy_from_slice(&tab[s as usize][..3]);
                }
            }
        }
        (PackedGray8Table::Rgb(tab), 4) => {
            for row in 0..lines as usize {
                let i = row * stride.bytes_per_line_in as usize;
                let o = row * stride.bytes_per_line_out as usize;
                let src = &input[i..i + n];
                let (dst, _) = output[o..o + out_row].as_chunks_mut::<4>();
                for (&s, d) in src.iter().zip(dst) {
                    let [c0, c1, c2, _] = tab[s as usize];
                    d[0] = c0;
                    d[1] = c1;
                    d[2] = c2;
                }
            }
        }
        (PackedGray8Table::Inks16(tab), 6) => {
            for row in 0..lines as usize {
                let i = row * stride.bytes_per_line_in as usize;
                let o = row * stride.bytes_per_line_out as usize;
                let src = &input[i..i + n];
                let (dst, _) = output[o..o + out_row].as_chunks_mut::<6>();
                for (&s, d) in src.iter().zip(dst) {
                    d.copy_from_slice(&tab[s as usize][..6]);
                }
            }
        }
        (PackedGray8Table::Inks16(tab), 8) => {
            for row in 0..lines as usize {
                let i = row * stride.bytes_per_line_in as usize;
                let o = row * stride.bytes_per_line_out as usize;
                let src = &input[i..i + n];
                let (dst, _) = output[o..o + out_row].as_chunks_mut::<8>();
                for (&s, d) in src.iter().zip(dst) {
                    *d = tab[s as usize];
                }
            }
        }
        _ => {}
    }
    if let Some((lut, scratch)) = cache_update
        && n > 0
        && lines > 0
    {
        let last_i = (lines as usize - 1) * stride.bytes_per_line_in as usize + (n - 1);
        let w = crate::pack::f8to16(input[last_i]);
        scratch.cache_in.fill(0);
        scratch.cache_in[0] = w;
        scratch.cache_out.fill(0);
        lut.eval16(&scratch.cache_in[..1], &mut scratch.cache_out);
    }
}

#[inline]
fn mat_shaper8_loop<const PIXEL: usize, const REVERSE: bool>(
    p: &crate::opt::MatShaper8Data,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    let shaper2: &[u16; 3 * 16385] = p.shaper2[..3 * 16385].try_into().unwrap();
    let row_bytes = ppl as usize * PIXEL;
    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let (src, _) = input[i..i + row_bytes].as_chunks::<PIXEL>();
        let (dst, _) = output[o..o + row_bytes].as_chunks_mut::<PIXEL>();
        for (src, dst) in src.iter().zip(dst) {
            let [r, g, b] = if REVERSE {
                [src[2], src[1], src[0]]
            } else {
                [src[0], src[1], src[2]]
            };
            let r = p.shaper1[0][r as usize];
            let g = p.shaper1[1][g as usize];
            let b = p.shaper1[2][b as usize];
            let out = |ch: usize| {
                let [mr, mg, mb] = p.mat[ch];
                let v = mr
                    .wrapping_mul(r)
                    .wrapping_add(mg.wrapping_mul(g))
                    .wrapping_add(mb.wrapping_mul(b))
                    .wrapping_add(p.off[ch])
                    .wrapping_add(0x2000)
                    >> 14;
                crate::pack::f16to8(shaper2[ch * 16385 + v.clamp(0, 16384) as usize])
            };
            let rgb = if REVERSE {
                [out(2), out(1), out(0)]
            } else {
                [out(0), out(1), out(2)]
            };
            dst[..3].copy_from_slice(&rgb);
        }
    }
}

/// Generic `Precalculated`/`Cached` (!gamut) pixel loop with the eval
/// monomorphized — each `OptData` arm instantiates this with its eval
/// Fused `unroll3_words[_skip1]`→`tetra3_i32x4`→`pack3_words[_and_skip1]`
/// — `#[arcane]` marks the AVX2 codegen; `X64V3Token::summon()` at the
/// dispatch site resolves once per `cmsDoTransform`, scalar twin below.
#[archmage::arcane]
#[allow(clippy::too_many_arguments)]
fn clut16_tetra_loop_v3(
    token: archmage::X64V3Token,
    p: &crate::intrp::InterpParams,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    ipx: usize,
    opx: usize,
) {
    let ppli = ppl as usize * ipx;
    let pplo = ppl as usize * opx;
    let mut i_off = 0usize;
    let mut o_off = 0usize;
    for _ in 0..lines {
        let iline = &input[i_off..i_off + ppli];
        let oline = &mut output[o_off..o_off + pplo];
        for i in 0..ppl as usize {
            let px = i * ipx;
            let vin = [
                u16::from_le_bytes(iline[px..px + 2].try_into().unwrap()),
                u16::from_le_bytes(iline[px + 2..px + 4].try_into().unwrap()),
                u16::from_le_bytes(iline[px + 4..px + 6].try_into().unwrap()),
            ];
            let [r, g, b] = crate::intrp::tetra3_i32x4(token, vin, p);
            let po = i * opx;
            let px64 = (r as u64) | ((g as u64) << 16) | ((b as u64) << 32);
            oline[po..po + 6].copy_from_slice(&px64.to_le_bytes()[..6]);
        }
        i_off += stride.bytes_per_line_in as usize;
        o_off += stride.bytes_per_line_out as usize;
    }
}

// Match the float formatters' conversions between ink percentages and
// normalized floats, including the intermediate rounding to f32.
#[inline]
fn cmyk_float_to_word(value: f32) -> u16 {
    let normalized = (value as f64 / 100.0) as f32;
    crate::fixed::quick_saturate_word(normalized as f64 * 65535.0)
}

#[inline]
fn cmyk_word_to_float(value: u16) -> f32 {
    let normalized = value as f32 / 65535.0;
    (normalized as f64 * 100.0) as f32
}

/// Packed float I/O around an exact u16 CLUT. RGBA routes leave the
/// extra channel to the caller's alpha handling.
#[inline]
fn packed_float_clut<const IN: usize, const OUT: usize, const INK: bool>(
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    eval: impl Fn([u16; 4]) -> [u16; 4],
) {
    let input_bytes = ppl as usize * IN * 4;
    let output_bytes = ppl as usize * OUT * 4;
    let channels_in = if INK { 4 } else { 3 };
    let channels_out = if INK { OUT } else { 3 };
    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let src = input[i..i + input_bytes].chunks_exact(IN * 4);
        let dst = output[o..o + output_bytes].chunks_exact_mut(OUT * 4);
        for (src, dst) in src.zip(dst) {
            let (src, _) = src.as_chunks::<4>();
            let mut values = [0u16; 4];
            for (value, &bytes) in values.iter_mut().zip(&src[..channels_in]) {
                let float = f32::from_le_bytes(bytes);
                *value = if INK {
                    cmyk_float_to_word(float)
                } else {
                    crate::fixed::quick_saturate_word(float as f64 * 65535.0)
                };
            }
            let (dst, _) = dst[..channels_out * 4].as_chunks_mut::<4>();
            for (bytes, word) in dst.iter_mut().zip(eval(values)) {
                let float = if INK && OUT == 4 {
                    cmyk_word_to_float(word)
                } else {
                    word as f32 / 65535.0
                };
                *bytes = float.to_le_bytes();
            }
        }
    }
}

#[archmage::arcane]
fn clutflt_tetra_loop_v3<const PIXEL: usize>(
    token: archmage::X64V3Token,
    p: &crate::intrp::InterpParams,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    packed_float_clut::<PIXEL, PIXEL, false>(input, output, ppl, lines, stride, |[r, g, b, _]| {
        let [r, g, b] = crate::intrp::tetra3_i32x4(token, [r, g, b], p);
        [r, g, b, 0]
    })
}

#[archmage::arcane]
fn clutflt_eval4_loop_v3<const OUT: usize>(
    token: archmage::X64V3Token,
    p: &crate::intrp::InterpParams,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
) {
    packed_float_clut::<4, OUT, true>(input, output, ppl, lines, stride, |values| {
        crate::intrp::eval4_i32x4(token, values, OUT, p)
    })
}

/// Fused 4D CLUT for packed CMYK input and packed RGB(A) or CMYK output.
/// The caller has already handled extras, so write only the color samples.
#[inline]
fn clut_eval4_packed<const BYTES: usize>(
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    pixels_out: usize,
    channels_out: usize,
    cache: Option<&mut TransformScratch>,
    eval: impl Fn([u16; 4]) -> [u16; 4],
) {
    let mut previous = None;
    let mut result = [0; 4];
    if let Some(scratch) = cache.as_ref()
        && scratch.cache_in[4..].iter().all(|&x| x == 0)
    {
        let [c, m, y, k, ..] = scratch.cache_in;
        previous = Some([c, m, y, k]);
        result.copy_from_slice(&scratch.cache_out[..4]);
    }
    let input_bytes = ppl as usize * 4 * BYTES;
    let output_bytes = ppl as usize * pixels_out * BYTES;
    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let src = input[i..i + input_bytes].chunks_exact(4 * BYTES);
        let dst = output[o..o + output_bytes].chunks_exact_mut(pixels_out * BYTES);
        for (src, dst) in src.zip(dst) {
            let ink = [0, 1, 2, 3].map(|ch| {
                if BYTES == 1 {
                    crate::pack::f8to16(src[ch])
                } else {
                    u16::from_le_bytes([src[ch * 2], src[ch * 2 + 1]])
                }
            });
            if cache.is_none() || previous != Some(ink) {
                result = eval(ink);
                previous = Some(ink);
            }
            if BYTES == 1 {
                let [r, g, b, fourth] = result.map(crate::pack::f16to8);
                dst[..3].copy_from_slice(&[r, g, b]);
                if channels_out == 4 {
                    dst[3] = fourth;
                }
            } else {
                let [r, g, b, fourth] = result.map(u16::to_le_bytes);
                dst[..6].copy_from_slice(&[r[0], r[1], g[0], g[1], b[0], b[1]]);
                if channels_out == 4 {
                    dst[6..8].copy_from_slice(&fourth);
                }
            }
        }
    }
    if let (Some(scratch), Some(previous)) = (cache, previous) {
        scratch.cache_in[..4].copy_from_slice(&previous);
        scratch.cache_in[4..].fill(0);
        scratch.cache_out[..channels_out].copy_from_slice(&result[..channels_out]);
        scratch.cache_out[channels_out..].fill(0);
    }
}

#[archmage::arcane]
fn clut_eval4_packed_v3<const BYTES: usize>(
    token: archmage::X64V3Token,
    p: &crate::intrp::InterpParams,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    pixels_out: usize,
    channels_out: usize,
    cache: Option<&mut TransformScratch>,
) {
    clut_eval4_packed::<BYTES>(
        input,
        output,
        ppl,
        lines,
        stride,
        pixels_out,
        channels_out,
        cache,
        |ink| crate::intrp::eval4_i32x4(token, ink, channels_out, p),
    );
}

fn dispatch_clut_eval4_packed<const BYTES: usize>(
    p: &crate::intrp::InterpParams,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    pixels_out: usize,
    channels_out: usize,
    cache: Option<&mut TransformScratch>,
) {
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = crate::intrp::x64v3_cached() {
        return clut_eval4_packed_v3::<BYTES>(
            token,
            p,
            input,
            output,
            ppl,
            lines,
            stride,
            pixels_out,
            channels_out,
            cache,
        );
    }
    clut_eval4_packed::<BYTES>(
        input,
        output,
        ppl,
        lines,
        stride,
        pixels_out,
        channels_out,
        cache,
        |ink| {
            let mut result = [0; 4];
            crate::intrp::eval4_inputs(&ink, &mut result[..channels_out], p);
            result
        },
    );
}

#[inline]
fn packed_rgb8_eval_loop(
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    cache: Option<&mut TransformScratch>,
    eval: impl Fn([u8; 3]) -> ([u16; 3], [u8; 3]),
) {
    // The fourth byte distinguishes the unseeded state from all RGB keys.
    let invalid = 1 << 24;
    let mut previous = invalid;
    let mut result = [0; 3];
    if let Some(scratch) = cache.as_ref()
        && scratch.cache_in[3..].iter().all(|&x| x == 0)
    {
        let [r, g, b, ..] = scratch.cache_in;
        let words = [r, g, b];
        let bytes = words.map(|word| word as u8);
        if bytes.map(crate::pack::f8to16) == words {
            previous = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]);
            result.copy_from_slice(&scratch.cache_out[..3]);
        }
    }
    let mut packed = result.map(crate::pack::f16to8);
    let row_bytes = ppl as usize * 3;
    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let (src, _) = input[i..i + row_bytes].as_chunks::<3>();
        let (dst, _) = output[o..o + row_bytes].as_chunks_mut::<3>();
        for (&[r, g, b], dst) in src.iter().zip(dst) {
            let key = u32::from_le_bytes([r, g, b, 0]);
            if cache.is_none() || key != previous {
                (result, packed) = eval([r, g, b]);
                previous = key;
            }
            *dst = packed;
        }
    }
    if let Some(scratch) = cache
        && previous != invalid
    {
        let [r, g, b, _] = previous.to_le_bytes();
        scratch.cache_in[..3].copy_from_slice(&[r, g, b].map(crate::pack::f8to16));
        scratch.cache_in[3..].fill(0);
        scratch.cache_out[..3].copy_from_slice(&result);
        scratch.cache_out[3..].fill(0);
    }
}

#[inline]
fn encode_rgb8(rgb: [u16; 3]) -> ([u16; 3], [u8; 3]) {
    (rgb, rgb.map(crate::pack::f16to8))
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn read_rgb8_px<const IN_STRIDE: usize, const IN_REV: bool>(px: &[u8; IN_STRIDE]) -> [u8; 3] {
    if IN_REV {
        [px[2], px[1], px[0]]
    } else {
        [px[0], px[1], px[2]]
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn write_rgb8_px<
    const IN_STRIDE: usize,
    const OUT_STRIDE: usize,
    const OUT_CH: usize,
    const OUT_REV: bool,
>(
    dst_px: &mut [u8; OUT_STRIDE],
    src_px: &[u8; IN_STRIDE],
    b0: u8,
    b1: u8,
    b2: u8,
    b3: u8,
    copy_alpha: bool,
) {
    if OUT_CH == 1 {
        dst_px[0] = b0;
    } else if OUT_CH == 4 {
        dst_px[0] = b0;
        dst_px[1] = b1;
        dst_px[2] = b2;
        dst_px[3] = b3;
    } else {
        if OUT_REV {
            dst_px[0] = b2;
            dst_px[1] = b1;
            dst_px[2] = b0;
        } else {
            dst_px[0] = b0;
            dst_px[1] = b1;
            dst_px[2] = b2;
        }
        if IN_STRIDE == 4 && OUT_STRIDE == 4 && copy_alpha {
            dst_px[3] = src_px[3];
        }
    }
}

/// Direct 8-bit source codes index the prepared axes. The ink result
/// keeps the full interpolation precision, with no intermediate pixel buffer.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn packed_ink8_loop<const IN_STRIDE: usize, const CHANNELS: usize, const OUT_STRIDE: usize>(
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    cache: Option<&mut TransformScratch>,
    mut eval: impl FnMut([u8; CHANNELS]) -> [u16; 4],
) {
    let in_row = ppl as usize * IN_STRIDE;
    let out_row = ppl as usize * OUT_STRIDE;
    let mut last = None;
    let mut result = [0u16; 4];
    if let Some(scratch) = &cache {
        let codes: [u8; CHANNELS] = std::array::from_fn(|i| scratch.cache_in[i] as u8);
        if scratch.cache_in[CHANNELS..].iter().all(|&v| v == 0)
            && codes.map(crate::pack::f8to16) == scratch.cache_in[..CHANNELS]
        {
            last = Some(codes);
            result.copy_from_slice(&scratch.cache_out[..4]);
        }
    }
    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let (src, _) = input[i..i + in_row].as_chunks::<IN_STRIDE>();
        let (dst, _) = output[o..o + out_row].as_chunks_mut::<OUT_STRIDE>();
        if cache.is_some() {
            for (px, out) in src.iter().zip(dst) {
                let codes = std::array::from_fn(|ch| px[ch]);
                if last != Some(codes) {
                    result = eval(codes);
                    last = Some(codes);
                }
                out.copy_from_slice(&bytemuck::bytes_of(&result)[..OUT_STRIDE]);
            }
        } else {
            for (px, out) in src.iter().zip(dst) {
                let words = eval(std::array::from_fn(|ch| px[ch]));
                out.copy_from_slice(&bytemuck::bytes_of(&words)[..OUT_STRIDE]);
            }
        }
    }
    if let (Some(scratch), Some(codes)) = (cache, last) {
        scratch.cache_in[..CHANNELS].copy_from_slice(&codes.map(crate::pack::f8to16));
        scratch.cache_in[CHANNELS..].fill(0);
        let n = OUT_STRIDE / 2;
        scratch.cache_out[..n].copy_from_slice(&result[..n]);
        scratch.cache_out[n..].fill(0);
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[cfg_attr(target_arch = "x86_64", archmage::attune(v3))]
#[cfg_attr(target_arch = "aarch64", archmage::attune(neon))]
#[allow(clippy::too_many_arguments)]
fn packed_rgb8_loop<
    const IN_STRIDE: usize,
    const OUT_STRIDE: usize,
    const OUT_CH: usize,
    const IN_REV: bool,
    const OUT_REV: bool,
>(
    token: crate::packed_rgb_clut::PackedToken,
    clut: &crate::packed_rgb_clut::PackedRgbClut,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    copy_alpha: bool,
    cache: Option<&mut TransformScratch>,
) {
    use magetypes::simd::generic::i32x4;
    let tab = clut.table();
    let padded = tab.len();
    if padded == 0 || !padded.is_power_of_two() {
        return;
    }
    let mask = padded - 1;
    #[cfg(target_arch = "aarch64")]
    if OUT_STRIDE >= 6 {
        return packed_ink8_loop::<IN_STRIDE, 3, OUT_STRIDE>(
            input,
            output,
            ppl,
            lines,
            stride,
            cache,
            #[inline(always)]
            |rgb| {
                clut.eval8_vec(token, tab, mask, rgb)
                    .to_array()
                    .map(|v| v as u16)
            },
        );
    }
    let mul_v = i32x4::splat_t(token, 65281);
    let bias_v = i32x4::splat_t(token, 8388608);
    let in_row = ppl as usize * IN_STRIDE;
    let out_row = ppl as usize * OUT_STRIDE;

    let Some(scratch) = cache else {
        for row in 0..lines as usize {
            let i = row * stride.bytes_per_line_in as usize;
            let o = row * stride.bytes_per_line_out as usize;
            let (src, _) = input[i..i + in_row].as_chunks::<IN_STRIDE>();
            let (dst, _) = output[o..o + out_row].as_chunks_mut::<OUT_STRIDE>();
            for (src_px, dst_px) in src.iter().zip(dst) {
                let p0 = read_rgb8_px::<IN_STRIDE, IN_REV>(src_px);
                let words = clut.eval8_vec(token, tab, mask, p0);
                let ba = (words * mul_v + bias_v).shr_logical::<24>().to_array();
                write_rgb8_px::<IN_STRIDE, OUT_STRIDE, OUT_CH, OUT_REV>(
                    dst_px,
                    src_px,
                    ba[0] as u8,
                    ba[1] as u8,
                    ba[2] as u8,
                    ba[3] as u8,
                    copy_alpha,
                );
            }
        }
        return;
    };

    // Sentinel u32::MAX means "no previous key" (keys are 24-bit RGB).
    let mut prev_key = u32::MAX;
    let mut last_words = i32x4::zero_t(token);
    let mut last_from_eval = false;
    let mut result = [0u16; 4];
    let mut packed = [0u8; 4];
    if scratch.cache_in[3..].iter().all(|&x| x == 0) {
        let [r, g, b, ..] = scratch.cache_in;
        let words = [r, g, b];
        let bytes = words.map(|w| w as u8);
        if bytes.map(crate::pack::f8to16) == words {
            prev_key =
                u32::from(bytes[0]) | (u32::from(bytes[1]) << 8) | (u32::from(bytes[2]) << 16);
            result.copy_from_slice(&scratch.cache_out[..4]);
            packed = result.map(crate::pack::f16to8);
        }
    }
    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let (src, _) = input[i..i + in_row].as_chunks::<IN_STRIDE>();
        let (dst, _) = output[o..o + out_row].as_chunks_mut::<OUT_STRIDE>();
        for (src_px, dst_px) in src.iter().zip(dst) {
            let rgb = read_rgb8_px::<IN_STRIDE, IN_REV>(src_px);
            let key = u32::from(rgb[0]) | (u32::from(rgb[1]) << 8) | (u32::from(rgb[2]) << 16);
            if key != prev_key {
                let words = clut.eval8_vec(token, tab, mask, rgb);
                last_words = words;
                last_from_eval = true;
                let ba = (words * mul_v + bias_v).shr_logical::<24>().to_array();
                packed = [ba[0] as u8, ba[1] as u8, ba[2] as u8, ba[3] as u8];
                prev_key = key;
            }
            write_rgb8_px::<IN_STRIDE, OUT_STRIDE, OUT_CH, OUT_REV>(
                dst_px, src_px, packed[0], packed[1], packed[2], packed[3], copy_alpha,
            );
        }
    }
    if prev_key != u32::MAX {
        if last_from_eval {
            let wa = last_words.to_array();
            result = [wa[0] as u16, wa[1] as u16, wa[2] as u16, wa[3] as u16];
        }
        let rgb = [
            prev_key as u8,
            (prev_key >> 8) as u8,
            (prev_key >> 16) as u8,
        ];
        scratch.cache_in[..3].copy_from_slice(&rgb.map(crate::pack::f8to16));
        scratch.cache_in[3..].fill(0);
        scratch.cache_out[..OUT_CH].copy_from_slice(&result[..OUT_CH]);
        scratch.cache_out[OUT_CH..].fill(0);
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn read_rgb16_px<const IN_STRIDE_B: usize, const IN_REV: bool>(px: &[u8; IN_STRIDE_B]) -> [u16; 3] {
    let w0 = u16::from_le_bytes([px[0], px[1]]);
    let w1 = u16::from_le_bytes([px[2], px[3]]);
    let w2 = u16::from_le_bytes([px[4], px[5]]);
    if IN_REV { [w2, w1, w0] } else { [w0, w1, w2] }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn write_rgb16_px<
    const IN_STRIDE_B: usize,
    const OUT_STRIDE_B: usize,
    const OUT_CH: usize,
    const OUT_REV: bool,
>(
    dst_px: &mut [u8; OUT_STRIDE_B],
    src_px: &[u8; IN_STRIDE_B],
    w0: u16,
    w1: u16,
    w2: u16,
    w3: u16,
    copy_alpha: bool,
) {
    if OUT_STRIDE_B < 2 * OUT_CH {
        write_clut16_result::<OUT_STRIDE_B, OUT_CH>(dst_px, [w0, w1, w2, w3]);
    } else if OUT_CH == 1 {
        dst_px[..2].copy_from_slice(&w0.to_le_bytes());
    } else if OUT_CH == 4 {
        let bytes: [u8; 8] = bytemuck::cast([w0, w1, w2, w3]);
        dst_px[..8].copy_from_slice(&bytes);
    } else {
        let words = if OUT_REV {
            [w2, w1, w0, 0]
        } else {
            [w0, w1, w2, 0]
        };
        let bytes: [u8; 8] = bytemuck::cast(words);
        dst_px[..6].copy_from_slice(&bytes[..6]);
        if IN_STRIDE_B == 8 && OUT_STRIDE_B == 8 && copy_alpha {
            dst_px[6] = src_px[6];
            dst_px[7] = src_px[7];
        }
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[cfg_attr(target_arch = "x86_64", archmage::attune(v3))]
#[cfg_attr(target_arch = "aarch64", archmage::attune(neon))]
#[allow(clippy::too_many_arguments)]
fn packed_rgb16_loop<
    const IN_STRIDE_B: usize,
    const OUT_STRIDE_B: usize,
    const OUT_CH: usize,
    const IN_REV: bool,
    const OUT_REV: bool,
>(
    token: crate::packed_rgb_clut::PackedToken,
    clut: &crate::packed_rgb_clut::PackedRgbClut,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    copy_alpha: bool,
    cache: Option<&mut TransformScratch>,
) {
    let tab = clut.table();
    let padded = tab.len();
    if padded == 0 || !padded.is_power_of_two() {
        return;
    }
    let mask = padded - 1;
    let in_row = ppl as usize * IN_STRIDE_B;
    let out_row = ppl as usize * OUT_STRIDE_B;

    let Some(scratch) = cache else {
        for row in 0..lines as usize {
            let i = row * stride.bytes_per_line_in as usize;
            let o = row * stride.bytes_per_line_out as usize;
            let (src, _) = input[i..i + in_row].as_chunks::<IN_STRIDE_B>();
            let (dst, _) = output[o..o + out_row].as_chunks_mut::<OUT_STRIDE_B>();
            for (src_px, dst_px) in src.iter().zip(dst) {
                let p0 = read_rgb16_px::<IN_STRIDE_B, IN_REV>(src_px);
                let out = clut.eval16_vec(token, tab, mask, p0);
                let packed_u16 = out.narrow_saturating_u16(out).to_array();
                write_rgb16_px::<IN_STRIDE_B, OUT_STRIDE_B, OUT_CH, OUT_REV>(
                    dst_px,
                    src_px,
                    packed_u16[0],
                    packed_u16[1],
                    packed_u16[2],
                    packed_u16[3],
                    copy_alpha,
                );
            }
        }
        return;
    };

    // Sentinel u64::MAX means "no previous key" (keys are 48-bit RGB16).
    let mut prev_key = u64::MAX;
    let mut packed_bytes = [0u8; 8];
    if scratch.cache_in[3..].iter().all(|&x| x == 0) {
        let [r, g, b, ..] = scratch.cache_in;
        prev_key = u64::from(r) | (u64::from(g) << 16) | (u64::from(b) << 32);
        let out_w = if OUT_CH == 3 && OUT_REV {
            [
                scratch.cache_out[2],
                scratch.cache_out[1],
                scratch.cache_out[0],
                0,
            ]
        } else {
            [
                scratch.cache_out[0],
                scratch.cache_out[1],
                scratch.cache_out[2],
                scratch.cache_out[3],
            ]
        };
        packed_bytes = bytemuck::cast(out_w);
    }
    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let (src, _) = input[i..i + in_row].as_chunks::<IN_STRIDE_B>();
        let (dst, _) = output[o..o + out_row].as_chunks_mut::<OUT_STRIDE_B>();
        for (src_px, dst_px) in src.iter().zip(dst) {
            let p0 = read_rgb16_px::<IN_STRIDE_B, IN_REV>(src_px);
            let key = u64::from(p0[0]) | (u64::from(p0[1]) << 16) | (u64::from(p0[2]) << 32);
            if key != prev_key {
                let out = clut.eval16_vec(token, tab, mask, p0);
                let packed_u16 = out.narrow_saturating_u16(out).to_array();
                let words = if OUT_CH == 3 && OUT_REV {
                    [packed_u16[2], packed_u16[1], packed_u16[0], 0]
                } else {
                    [packed_u16[0], packed_u16[1], packed_u16[2], packed_u16[3]]
                };
                packed_bytes = bytemuck::cast(words);
                prev_key = key;
            }
            if OUT_STRIDE_B < 2 * OUT_CH {
                write_clut16_result::<OUT_STRIDE_B, OUT_CH>(dst_px, bytemuck::cast(packed_bytes));
            } else if OUT_CH == 1 {
                dst_px[..2].copy_from_slice(&packed_bytes[..2]);
            } else if OUT_CH == 4 {
                dst_px[..8].copy_from_slice(&packed_bytes);
            } else {
                dst_px[..6].copy_from_slice(&packed_bytes[..6]);
                if IN_STRIDE_B == 8 && OUT_STRIDE_B == 8 && copy_alpha {
                    dst_px[6] = src_px[6];
                    dst_px[7] = src_px[7];
                }
            }
        }
    }
    if prev_key != u64::MAX {
        let mut result: [u16; 4] = bytemuck::cast(packed_bytes);
        if OUT_CH == 3 && OUT_REV {
            result.swap(0, 2);
        }
        scratch.cache_in[0] = prev_key as u16;
        scratch.cache_in[1] = (prev_key >> 16) as u16;
        scratch.cache_in[2] = (prev_key >> 32) as u16;
        scratch.cache_in[3..].fill(0);
        scratch.cache_out[..OUT_CH].copy_from_slice(&result[..OUT_CH]);
        scratch.cache_out[OUT_CH..].fill(0);
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[archmage::attune(_v3_t, _neon_t)]
#[allow(clippy::too_many_arguments)]
fn apply_packed_rgb_clut(
    token: Token,
    clut: &crate::packed_rgb_clut::PackedRgbClut,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    byte_input: bool,
    samples_in: usize,
    pixel_bytes_out: usize,
    channels_out: usize,
    in_rev: bool,
    out_rev: bool,
    copy_alpha: bool,
    cache: Option<&mut TransformScratch>,
) {
    match (
        byte_input,
        samples_in,
        pixel_bytes_out,
        channels_out,
        in_rev,
        out_rev,
    ) {
        #[cfg(target_arch = "aarch64")]
        (true, 3, 6, 3, false, false) => packed_rgb8_loop::<3, 6, 3, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        #[cfg(target_arch = "aarch64")]
        (true, 4, 6, 3, false, false) => packed_rgb8_loop::<4, 6, 3, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        #[cfg(target_arch = "aarch64")]
        (false, 3, 3, 3, false, false) => packed_rgb16_loop::<6, 3, 3, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        #[cfg(target_arch = "aarch64")]
        (false, 3, 4, 3, false, false) => packed_rgb16_loop::<6, 4, 3, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        #[cfg(target_arch = "aarch64")]
        (true, 3, 8, 4, false, false) => packed_rgb8_loop::<3, 8, 4, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        #[cfg(target_arch = "aarch64")]
        (true, 4, 8, 4, false, false) => packed_rgb8_loop::<4, 8, 4, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (true, 3, 1, 1, false, false) => packed_rgb8_loop::<3, 1, 1, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (true, 3, 1, 1, true, false) => packed_rgb8_loop::<3, 1, 1, true, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (true, 4, 1, 1, false, false) => packed_rgb8_loop::<4, 1, 1, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (true, 4, 1, 1, true, false) => packed_rgb8_loop::<4, 1, 1, true, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (true, 3, 3, 3, false, false) => packed_rgb8_loop::<3, 3, 3, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (true, 3, 3, 3, true, true) => packed_rgb8_loop::<3, 3, 3, true, true>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (true, 3, 4, 3, false, false) => packed_rgb8_loop::<3, 4, 3, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (true, 3, 4, 4, false, false) => packed_rgb8_loop::<3, 4, 4, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (true, 4, 3, 3, false, false) => packed_rgb8_loop::<4, 3, 3, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (true, 4, 4, 3, false, false) => packed_rgb8_loop::<4, 4, 3, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (true, 4, 4, 3, true, true) => packed_rgb8_loop::<4, 4, 3, true, true>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (true, 4, 4, 4, false, false) => packed_rgb8_loop::<4, 4, 4, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (false, 3, 2, 1, false, false) => packed_rgb16_loop::<6, 2, 1, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (false, 3, 2, 1, true, false) => packed_rgb16_loop::<6, 2, 1, true, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (false, 4, 2, 1, false, false) => packed_rgb16_loop::<8, 2, 1, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (false, 4, 2, 1, true, false) => packed_rgb16_loop::<8, 2, 1, true, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (false, 3, 6, 3, false, false) => packed_rgb16_loop::<6, 6, 3, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (false, 3, 6, 3, true, true) => packed_rgb16_loop::<6, 6, 3, true, true>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (false, 3, 8, 3, false, false) => packed_rgb16_loop::<6, 8, 3, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (false, 3, 8, 4, false, false) => packed_rgb16_loop::<6, 8, 4, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (false, 4, 6, 3, false, false) => packed_rgb16_loop::<8, 6, 3, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (false, 4, 8, 3, false, false) => packed_rgb16_loop::<8, 8, 3, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (false, 4, 8, 3, true, true) => packed_rgb16_loop::<8, 8, 3, true, true>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        (false, 4, 8, 4, false, false) => packed_rgb16_loop::<8, 8, 4, false, false>(
            token, clut, input, output, ppl, lines, stride, copy_alpha, cache,
        ),
        _ => {}
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[cfg_attr(target_arch = "x86_64", archmage::attune(v3))]
#[cfg_attr(target_arch = "aarch64", archmage::attune(neon))]
#[allow(clippy::too_many_arguments)]
fn packed_cmyk8_loop<const OUT_STRIDE: usize, const OUT_CH: usize>(
    token: crate::packed_rgb_clut::PackedToken,
    clut: &crate::packed_rgb_clut::PackedCmykClut,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    cache: Option<&mut TransformScratch>,
) {
    use magetypes::simd::generic::i32x4;
    let (tab, padded) = clut.table_and_padded();
    if padded == 0 || !padded.is_power_of_two() || tab.len() <= padded {
        return;
    }
    let tab0 = &tab[..padded];
    let tab1 = &tab[1..=padded];
    let mask = padded - 1;
    #[cfg(target_arch = "aarch64")]
    if OUT_STRIDE >= 6 {
        return packed_ink8_loop::<4, 4, OUT_STRIDE>(
            input,
            output,
            ppl,
            lines,
            stride,
            cache,
            #[inline(always)]
            |cmyk| {
                clut.eval8_vec(token, tab0, tab1, mask, cmyk)
                    .to_array()
                    .map(|v| v as u16)
            },
        );
    }
    let mul_v = i32x4::splat_t(token, 65281);
    let bias_v = i32x4::splat_t(token, 8388608);
    let in_row = ppl as usize * 4;
    let out_row = ppl as usize * OUT_STRIDE;

    let Some(scratch) = cache else {
        for row in 0..lines as usize {
            let i = row * stride.bytes_per_line_in as usize;
            let o = row * stride.bytes_per_line_out as usize;
            let (src, _) = input[i..i + in_row].as_chunks::<4>();
            let (dst, _) = output[o..o + out_row].as_chunks_mut::<OUT_STRIDE>();
            for (&cmyk, dst) in src.iter().zip(dst) {
                let words = clut.eval8_vec(token, tab0, tab1, mask, cmyk);
                let bytes = (words * mul_v + bias_v).shr_logical::<24>().to_array();
                dst[0] = bytes[0] as u8;
                dst[1] = bytes[1] as u8;
                dst[2] = bytes[2] as u8;
                if OUT_CH == 4 {
                    dst[3] = bytes[3] as u8;
                }
            }
        }
        return;
    };

    // Sentinel u64::MAX means "no previous key" so the hot loop checks a single compare.
    let mut prev_key = u64::MAX;
    let mut last_words = i32x4::zero_t(token);
    let mut last_from_eval = false;
    let mut result = [0u16; 4];
    let mut packed = [0u8; 4];
    if scratch.cache_in[4..].iter().all(|&x| x == 0) {
        let [c, m, y, k, ..] = scratch.cache_in;
        let words = [c, m, y, k];
        let bytes = words.map(|w| w as u8);
        if bytes.map(crate::pack::f8to16) == words {
            prev_key = u64::from(u32::from_le_bytes(bytes));
            result.copy_from_slice(&scratch.cache_out[..4]);
            packed = result.map(crate::pack::f16to8);
        }
    }
    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let (src, _) = input[i..i + in_row].as_chunks::<4>();
        let (dst, _) = output[o..o + out_row].as_chunks_mut::<OUT_STRIDE>();
        for (&cmyk, dst) in src.iter().zip(dst) {
            let key = u64::from(u32::from_le_bytes(cmyk));
            if key != prev_key {
                let words = clut.eval8_vec(token, tab0, tab1, mask, cmyk);
                last_words = words;
                last_from_eval = true;
                let ba = (words * mul_v + bias_v).shr_logical::<24>().to_array();
                packed = [ba[0] as u8, ba[1] as u8, ba[2] as u8, ba[3] as u8];
                prev_key = key;
            }
            dst[0] = packed[0];
            dst[1] = packed[1];
            dst[2] = packed[2];
            if OUT_CH == 4 {
                dst[3] = packed[3];
            }
        }
    }
    if prev_key != u64::MAX {
        if last_from_eval {
            let wa = last_words.to_array();
            result = [wa[0] as u16, wa[1] as u16, wa[2] as u16, wa[3] as u16];
        }
        let bytes = (prev_key as u32).to_le_bytes();
        scratch.cache_in[..4].copy_from_slice(&bytes.map(crate::pack::f8to16));
        scratch.cache_in[4..].fill(0);
        scratch.cache_out[..OUT_CH].copy_from_slice(&result[..OUT_CH]);
        scratch.cache_out[OUT_CH..].fill(0);
    }
}

// A one-dimensional gray CLUT has at most 256 nodes here. Interpolate
// directly on that grid instead of building a table for all 65,536 codes.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
fn packed_gray16_loop<const N: usize, const BYTES: usize>(
    grid: &[u16],
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    cache: Option<&mut TransformScratch>,
) {
    let (nodes, _) = grid.as_chunks::<N>();
    let domain = (nodes.len() - 1) as u32;
    let n = ppl as usize;
    let evaluate = |code| {
        let fixed = crate::packed_rgb_clut::to_fixed_domain_fast(code, domain);
        let lo = fixed >> 16;
        let hi = (lo + 1).min(domain);
        let a = nodes[lo as usize];
        let b = nodes[hi as usize];
        let mut result = [0u16; 4];
        for ch in 0..N {
            result[ch] = crate::intrp::linear_interp(
                (fixed & 0xffff) as i32,
                i32::from(a[ch]),
                i32::from(b[ch]),
            );
        }
        result
    };
    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let (src, _) = input[i..i + n * 2].as_chunks::<2>();
        let (dst, _) = output[o..o + n * BYTES].as_chunks_mut::<BYTES>();
        for (&word, out) in src.iter().zip(dst) {
            write_clut16_result::<BYTES, N>(out, evaluate(u16::from_le_bytes(word)));
        }
    }
    if let Some(scratch) = cache
        && n > 0
        && lines > 0
    {
        let i = (lines as usize - 1) * stride.bytes_per_line_in as usize + 2 * (n - 1);
        let last = u16::from_le_bytes([input[i], input[i + 1]]);
        scratch.cache_in.fill(0);
        scratch.cache_in[0] = last;
        scratch.cache_out.fill(0);
        scratch.cache_out[..N].copy_from_slice(&evaluate(last)[..N]);
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn write_clut16_result<const STRIDE: usize, const CHANNELS: usize>(
    dst: &mut [u8; STRIDE],
    result: [u16; 4],
) {
    // Round only at output. The single-pixel cache must retain all 16 bits.
    if STRIDE < 2 * CHANNELS {
        dst[..CHANNELS].copy_from_slice(&result.map(crate::pack::f16to8)[..CHANNELS]);
    } else {
        dst[..2 * CHANNELS].copy_from_slice(&bytemuck::bytes_of(&result)[..2 * CHANNELS]);
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[cfg_attr(target_arch = "x86_64", archmage::attune(v3))]
#[cfg_attr(target_arch = "aarch64", archmage::attune(neon))]
#[allow(clippy::too_many_arguments)]
fn packed_cmyk16_loop<const OUT_STRIDE_B: usize, const OUT_CH: usize>(
    token: crate::packed_rgb_clut::PackedToken,
    clut: &crate::packed_rgb_clut::PackedCmykClut,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    cache: Option<&mut TransformScratch>,
) {
    let (tab, padded) = clut.table_and_padded();
    if padded == 0 || !padded.is_power_of_two() || tab.len() <= padded {
        return;
    }
    let tab0 = &tab[..padded];
    let tab1 = &tab[1..=padded];
    let mask = padded - 1;
    let in_row = ppl as usize * 8;
    let out_row = ppl as usize * OUT_STRIDE_B;

    let Some(scratch) = cache else {
        for row in 0..lines as usize {
            let i = row * stride.bytes_per_line_in as usize;
            let o = row * stride.bytes_per_line_out as usize;
            let (src, _) = input[i..i + in_row].as_chunks::<8>();
            let (dst, _) = output[o..o + out_row].as_chunks_mut::<OUT_STRIDE_B>();
            for (&cmyk_b, dst) in src.iter().zip(dst) {
                let words: [u16; 4] = bytemuck::cast(cmyk_b);
                let out = clut.eval16_vec(token, tab0, tab1, mask, words);
                let packed_u16 = out.narrow_saturating_u16(out).to_array();
                let result = [packed_u16[0], packed_u16[1], packed_u16[2], packed_u16[3]];
                write_clut16_result::<OUT_STRIDE_B, OUT_CH>(dst, result);
            }
        }
        return;
    };

    let mut has_prev = false;
    let mut prev_key = 0u64;
    let mut result = [0u16; 4];
    if scratch.cache_in[4..].iter().all(|&x| x == 0) {
        let prev_w = [
            scratch.cache_in[0],
            scratch.cache_in[1],
            scratch.cache_in[2],
            scratch.cache_in[3],
        ];
        prev_key = bytemuck::cast(prev_w);
        result = [
            scratch.cache_out[0],
            scratch.cache_out[1],
            scratch.cache_out[2],
            scratch.cache_out[3],
        ];
        has_prev = true;
    }
    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let (src, _) = input[i..i + in_row].as_chunks::<8>();
        let (dst, _) = output[o..o + out_row].as_chunks_mut::<OUT_STRIDE_B>();
        for (&cmyk_b, dst) in src.iter().zip(dst) {
            let key: u64 = u64::from_le_bytes(cmyk_b);
            if !has_prev || key != prev_key {
                let words: [u16; 4] = bytemuck::cast(cmyk_b);
                let out = clut.eval16_vec(token, tab0, tab1, mask, words);
                let packed_u16 = out.narrow_saturating_u16(out).to_array();
                result = [packed_u16[0], packed_u16[1], packed_u16[2], packed_u16[3]];
                prev_key = key;
                has_prev = true;
            }
            write_clut16_result::<OUT_STRIDE_B, OUT_CH>(dst, result);
        }
    }
    if has_prev {
        let prev_w: [u16; 4] = bytemuck::cast(prev_key);
        scratch.cache_in[..4].copy_from_slice(&prev_w);
        scratch.cache_in[4..].fill(0);
        scratch.cache_out[..OUT_CH].copy_from_slice(&result[..OUT_CH]);
        scratch.cache_out[OUT_CH..].fill(0);
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[archmage::attune(_v3_t, _neon_t)]
#[allow(clippy::too_many_arguments)]
fn apply_packed_cmyk_clut(
    token: Token,
    clut: &crate::packed_rgb_clut::PackedCmykClut,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    byte_input: bool,
    pixel_bytes_out: usize,
    channels_out: usize,
    cache: Option<&mut TransformScratch>,
) {
    match (byte_input, pixel_bytes_out, channels_out) {
        (true, 3, 3) => {
            packed_cmyk8_loop::<3, 3>(token, clut, input, output, ppl, lines, stride, cache)
        }
        (true, 4, 3) => {
            packed_cmyk8_loop::<4, 3>(token, clut, input, output, ppl, lines, stride, cache)
        }
        (true, 4, 4) => {
            packed_cmyk8_loop::<4, 4>(token, clut, input, output, ppl, lines, stride, cache)
        }
        #[cfg(target_arch = "aarch64")]
        (true, 6, 3) => {
            packed_cmyk8_loop::<6, 3>(token, clut, input, output, ppl, lines, stride, cache)
        }
        #[cfg(target_arch = "aarch64")]
        (false, 2, 1) => {
            packed_cmyk16_loop::<2, 1>(token, clut, input, output, ppl, lines, stride, cache)
        }
        #[cfg(target_arch = "aarch64")]
        (true, 8, 4) => {
            packed_cmyk8_loop::<8, 4>(token, clut, input, output, ppl, lines, stride, cache)
        }
        #[cfg(target_arch = "aarch64")]
        (false, 3, 3) => {
            packed_cmyk16_loop::<3, 3>(token, clut, input, output, ppl, lines, stride, cache)
        }
        #[cfg(target_arch = "aarch64")]
        (false, 4, 3) => {
            packed_cmyk16_loop::<4, 3>(token, clut, input, output, ppl, lines, stride, cache)
        }
        (false, 6, 3) => {
            packed_cmyk16_loop::<6, 3>(token, clut, input, output, ppl, lines, stride, cache)
        }
        (false, 8, 3) => {
            packed_cmyk16_loop::<8, 3>(token, clut, input, output, ppl, lines, stride, cache)
        }
        (false, 8, 4) => {
            packed_cmyk16_loop::<8, 4>(token, clut, input, output, ppl, lines, stride, cache)
        }
        _ => {}
    }
}

/// `Prelin8` tetrahedral eval fused for `TYPE_RGB_8` — the input bytes are
/// the grid indices directly (f8to16 >> 8 round-trips to the same byte),
/// corners read as u64 windows → i32x4 lanes over the outputs.
#[archmage::arcane]
fn prelin8_rgb8_loop_v3(
    token: archmage::X64V3Token,
    p8: &crate::opt::Prelin8Data,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    cache: Option<&mut TransformScratch>,
) {
    let tab = p8.clut.tab16.as_deref().unwrap_or(&[]);
    let [sz, sy, sx, ..] = p8.clut.opta;
    packed_rgb8_eval_loop(input, output, ppl, lines, stride, cache, |[r, g, b]| {
        let (r, g, b) = (r as usize, g as usize, b as usize);
        let base = p8.x0[r] as usize + p8.y0[g] as usize + p8.z0[b] as usize;
        let fractions = [p8.rx[r] as i32, p8.ry[g] as i32, p8.rz[b] as i32];
        let steps = [sx, sy, sz].map(|x| x as usize);
        let steps = std::array::from_fn(|i| if fractions[i] == 0 { 0 } else { steps[i] });
        let weights = crate::intrp::Tetra16Weights::new(steps, fractions);
        let [r, g, b, _] = weights.interpolate(token, tab, base).to_array();
        encode_rgb8([r as u16, g as u16, b as u16])
    });
}

/// `clut16_tetra_loop_v3` for `TYPE_RGB_8` — f8to16 the three bytes,
/// tetra3_i32x4 on the u16 table, f16to8 back.
#[archmage::arcane]
#[allow(clippy::too_many_arguments)]
fn clut8_tetra_loop_v3(
    token: archmage::X64V3Token,
    p: &crate::intrp::InterpParams,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    cache: Option<&mut TransformScratch>,
) {
    packed_rgb8_eval_loop(input, output, ppl, lines, stride, cache, |rgb| {
        encode_rgb8(crate::intrp::tetra3_i32x4(
            token,
            rgb.map(crate::pack::f8to16),
            p,
        ))
    });
}

/// Cached variant of `clut16_tetra_loop_v3` — C's `CachedXFORM` u64
/// compare (w_in[3..16] is always zero), misses eval tetra3_i32x4.
/// `cv`/`co` seed from `scratch.cache_in`/`cache_out` — C pre-fills
/// CacheOut with `Eval16(zeros)` so a leading black pixel isn't a
/// stale zero hit (was: zero-init — returned black for first-pixel-0).
#[archmage::arcane]
#[allow(clippy::too_many_arguments)]
fn clut16_tetra_cached_v3(
    token: archmage::X64V3Token,
    p: &crate::intrp::InterpParams,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    ipx: usize,
    opx: usize,
    cache_in: &[u16; MAX_CHANNELS],
    cache_out: &[u16; MAX_CHANNELS],
) {
    let ppli = ppl as usize * ipx;
    let pplo = ppl as usize * opx;
    // Seed from the transform cache — C pre-fills CacheOut with
    // Eval16(zeros) so a leading black pixel isn't a stale hit.
    let mut cv = cache_in[0] as u64 | (cache_in[1] as u64) << 16 | (cache_in[2] as u64) << 32;
    let mut co = cache_out[0] as u64 | (cache_out[1] as u64) << 16 | (cache_out[2] as u64) << 32;
    let mut i_off = 0usize;
    let mut o_off = 0usize;
    for _ in 0..lines {
        let iline = &input[i_off..i_off + ppli];
        let oline = &mut output[o_off..o_off + pplo];
        for i in 0..ppl as usize {
            let px = i * ipx;
            let v64 = (u16::from_le_bytes(iline[px..px + 2].try_into().unwrap()) as u64)
                | ((u16::from_le_bytes(iline[px + 2..px + 4].try_into().unwrap()) as u64) << 16)
                | ((u16::from_le_bytes(iline[px + 4..px + 6].try_into().unwrap()) as u64) << 32);
            let px64 = if v64 == cv {
                co
            } else {
                let vin = [v64 as u16, (v64 >> 16) as u16, (v64 >> 32) as u16];
                let [r, g, b] = crate::intrp::tetra3_i32x4(token, vin, p);
                let o64 = (r as u64) | ((g as u64) << 16) | ((b as u64) << 32);
                cv = v64;
                co = o64;
                o64
            };
            let po = i * opx;
            oline[po..po + 6].copy_from_slice(&px64.to_le_bytes()[..6]);
        }
        i_off += stride.bytes_per_line_in as usize;
        o_off += stride.bytes_per_line_out as usize;
    }
}

/// Scalar fallback for `clut16_tetra_loop_v3` (non-AVX2 hosts).
#[allow(clippy::too_many_arguments)]
fn clut16_tetra_loop_scalar(
    p: &crate::intrp::InterpParams,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    ipx: usize,
    opx: usize,
) {
    let ppli = ppl as usize * ipx;
    let pplo = ppl as usize * opx;
    let mut i_off = 0usize;
    let mut o_off = 0usize;
    for _ in 0..lines {
        let iline = &input[i_off..i_off + ppli];
        let oline = &mut output[o_off..o_off + pplo];
        for i in 0..ppl as usize {
            let px = i * ipx;
            let vin = [
                u16::from_le_bytes(iline[px..px + 2].try_into().unwrap()),
                u16::from_le_bytes(iline[px + 2..px + 4].try_into().unwrap()),
                u16::from_le_bytes(iline[px + 4..px + 6].try_into().unwrap()),
            ];
            let [r, g, b] = crate::intrp::tetra3_interp16(vin, p);
            let po = i * opx;
            let px64 = (r as u64) | ((g as u64) << 16) | ((b as u64) << 32);
            oline[po..po + 6].copy_from_slice(&px64.to_le_bytes()[..6]);
        }
        i_off += stride.bytes_per_line_in as usize;
        o_off += stride.bytes_per_line_out as usize;
    }
}

/// Keep the evaluator and the selected formatter pair in the loop's type
/// so the compiler can inline them. The shared path uses formatter pointers.
#[allow(clippy::too_many_arguments)]
#[archmage::attune(dispatch)]
fn xform16_eval_loop<E, U, P>(
    unroll: U,
    pack: P,
    info: &PackInfo,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    cache: bool,
    cache_in: &mut [u16; MAX_CHANNELS],
    cache_out: &mut [u16; MAX_CHANNELS],
    eval: E,
) where
    E: Fn(&[u16], &mut [u16]),
    U: Fn(&PackInfo, &mut [u16; MAX_CHANNELS], &[u8], u32) -> usize,
    P: Fn(&PackInfo, &[u16; MAX_CHANNELS], &mut [u8], u32) -> usize,
{
    let mut w_in = [0u16; MAX_CHANNELS];
    let mut w_out = [0u16; MAX_CHANNELS];
    let mut i_off = 0usize;
    let mut o_off = 0usize;
    for _ in 0..lines {
        let mut accum = i_off;
        let mut out_pos = o_off;
        for _ in 0..ppl {
            accum += unroll(info, &mut w_in, &input[accum..], stride.bytes_per_plane_in);
            // Fixed-size array compare/copy — LLVM vectorizes to a few
            // SIMD ops (matching C's `memcmp(&wIn, &Cache, sizeof(wIn))`
            // constant-size fold). Channels the unroll/eval don't write
            // stay zero in both, so comparing all MAX_CHANNELS is safe.
            if cache && w_in == *cache_in {
                w_out = *cache_out;
            } else {
                eval(&w_in, &mut w_out);
                if cache {
                    *cache_in = w_in;
                    *cache_out = w_out;
                }
            }
            out_pos += pack(
                info,
                &w_out,
                &mut output[out_pos..],
                stride.bytes_per_plane_out,
            );
        }
        i_off += stride.bytes_per_line_in as usize;
        o_off += stride.bytes_per_line_out as usize;
    }
}

/// Specialize the packed RGB8, RGBA8, and CMYK8-to-RGB8 formatter
/// pairs. Share one loop per evaluator and CPU tier for the other
/// formatters, including callbacks supplied by plugins.
#[allow(clippy::too_many_arguments)]
fn xform16_run<E: Fn(&[u16], &mut [u16])>(
    unroll: crate::pack::Unpack16Fn,
    pack: crate::pack::Pack16Fn,
    info: &PackInfo,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    cache: bool,
    ci: &mut [u16; MAX_CHANNELS],
    co: &mut [u16; MAX_CHANNELS],
    eval: E,
) {
    use crate::pack as pk;
    #[cfg(not(target_arch = "wasm32"))]
    {
        if std::ptr::fn_addr_eq(unroll, pk::unroll3_bytes as pk::Unpack16Fn)
            && std::ptr::fn_addr_eq(pack, pk::pack3_bytes as pk::Pack16Fn)
        {
            return xform16_eval_loop(
                pk::unroll3_bytes,
                pk::pack3_bytes,
                info,
                input,
                output,
                ppl,
                lines,
                stride,
                cache,
                ci,
                co,
                eval,
            );
        }
        let rgba_shape = |format| {
            pk::t_channels(format) == 3
                && pk::t_extra(format) == 1
                && pk::t_bytes(format) == 1
                && pk::t_doswap(format) == 0
                && pk::t_flavor(format) == 0
                && pk::t_swapfirst(format) == 0
                && pk::t_endian16(format) == 0
                && pk::t_premul(format) == 0
                && pk::t_planar(format) == 0
        };
        if std::ptr::fn_addr_eq(unroll, pk::unroll_chunky_bytes as pk::Unpack16Fn)
            && rgba_shape(info.input_format)
            && (std::ptr::fn_addr_eq(pack, pk::pack3_bytes_and_skip1 as pk::Pack16Fn)
                || (std::ptr::fn_addr_eq(pack, pk::pack_chunky_bytes as pk::Pack16Fn)
                    && rgba_shape(info.output_format)))
        {
            return xform16_eval_loop(
                pk::unroll3_bytes_skip1,
                pk::pack3_bytes_and_skip1,
                info,
                input,
                output,
                ppl,
                lines,
                stride,
                cache,
                ci,
                co,
                eval,
            );
        }
        if std::ptr::fn_addr_eq(unroll, pk::unroll4_bytes as pk::Unpack16Fn)
            && std::ptr::fn_addr_eq(pack, pk::pack3_bytes as pk::Pack16Fn)
        {
            return xform16_eval_loop(
                pk::unroll4_bytes,
                pk::pack3_bytes,
                info,
                input,
                output,
                ppl,
                lines,
                stride,
                cache,
                ci,
                co,
                eval,
            );
        }
    }
    #[cfg(target_arch = "wasm32")]
    let _ = pk::t_channels;
    xform16_eval_loop(
        unroll, pack, info, input, output, ppl, lines, stride, cache, ci, co, eval,
    )
}

/// Float twin of `xform16_eval_loop` — `OptData` arm evals monomorphized.
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(target_arch = "wasm32"), archmage::autoversion)]
fn xform_f32_eval_loop<E, U, P>(
    unroll: U,
    pack: P,
    info: &PackInfo,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    eval: E,
) where
    E: Fn(&[f32], &mut [f32]),
    U: Fn(&PackInfo, &mut [f32; MAX_CHANNELS], &[u8], u32) -> usize,
    P: Fn(&PackInfo, &[f32; MAX_CHANNELS], &mut [u8], u32) -> usize,
{
    let mut f_in = [0f32; MAX_CHANNELS];
    let mut f_out = [0f32; MAX_CHANNELS];
    let mut i_off = 0usize;
    let mut o_off = 0usize;
    for _ in 0..lines {
        let mut accum = i_off;
        let mut out_pos = o_off;
        for _ in 0..ppl {
            accum += unroll(info, &mut f_in, &input[accum..], stride.bytes_per_plane_in);
            eval(&f_in, &mut f_out);
            out_pos += pack(
                info,
                &f_out,
                &mut output[out_pos..],
                stride.bytes_per_plane_out,
            );
        }
        i_off += stride.bytes_per_line_in as usize;
        o_off += stride.bytes_per_line_out as usize;
    }
}

/// Float twin of `xform16_run` — fn-item dispatch for the hot float
/// formatters (interleaved floats, 16-bit↔float, 8-bit↔float).
#[allow(clippy::too_many_arguments)]
fn xform_f32_run<E: Fn(&[f32], &mut [f32])>(
    unroll: crate::pack::UnpackF32Fn,
    pack: crate::pack::PackF32Fn,
    info: &PackInfo,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    eval: E,
) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use crate::pack as pk;
        type UF = crate::pack::UnpackF32Fn;
        type PF = crate::pack::PackF32Fn;
        macro_rules! go {
            ($u:expr, $p:expr) => {
                return xform_f32_eval_loop($u, $p, info, input, output, ppl, lines, stride, eval)
            };
        }
        macro_rules! with_pack {
            ($u:expr) => {{
                if std::ptr::fn_addr_eq(pack, pk::pack_floats_from_float as PF) {
                    go!($u, pk::pack_floats_from_float);
                }
                if std::ptr::fn_addr_eq(pack, pk::pack_words_from_float as PF) {
                    go!($u, pk::pack_words_from_float);
                }
                if std::ptr::fn_addr_eq(pack, pk::pack_bytes_from_float as PF) {
                    go!($u, pk::pack_bytes_from_float);
                }
                go!($u, pack);
            }};
        }
        if std::ptr::fn_addr_eq(unroll, pk::unroll_floats_to_float as UF) {
            with_pack!(pk::unroll_floats_to_float);
        }
        if std::ptr::fn_addr_eq(unroll, pk::unroll16_to_float as UF) {
            with_pack!(pk::unroll16_to_float);
        }
        if std::ptr::fn_addr_eq(unroll, pk::unroll8_to_float as UF) {
            with_pack!(pk::unroll8_to_float);
        }
        with_pack!(unroll);
    }
    #[cfg(target_arch = "wasm32")]
    xform_f32_eval_loop(unroll, pack, info, input, output, ppl, lines, stride, eval)
}

/// Packed float I/O with the original pipeline evaluator and ink scaling.
fn packed_float_to_rgb<const IN: usize, const OUT: usize>(
    pipeline: &Pipeline,
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    evaluate: impl Fn(&Pipeline, [f32; 4]) -> [f32; 4],
) {
    let ink = IN == 4 && OUT == 3;
    let input_bytes = ppl as usize * IN * 4;
    let output_bytes = ppl as usize * OUT * 4;
    for row in 0..lines as usize {
        let i = row * stride.bytes_per_line_in as usize;
        let o = row * stride.bytes_per_line_out as usize;
        let src = input[i..i + input_bytes].chunks_exact(IN * 4);
        let dst = output[o..o + output_bytes].chunks_exact_mut(OUT * 4);
        for (src, dst) in src.zip(dst) {
            let mut pixel = [0.0; 4];
            let input_channels = if ink { 4 } else { 3 };
            let (src, _) = src.as_chunks::<4>();
            for (val, bytes) in pixel[..input_channels].iter_mut().zip(src) {
                let v = f64::from(f32::from_le_bytes(*bytes));
                *val = (v / if ink { 100.0 } else { 1.0 }) as f32;
            }
            let rgb = evaluate(pipeline, pixel);
            let (dst, _) = dst[..12].as_chunks_mut::<4>();
            for (ch, val) in dst.iter_mut().zip(rgb) {
                let v = (f64::from(val) * 1.0) as f32;
                *ch = v.to_le_bytes();
            }
        }
    }
}

fn eval_compact_float(pipeline: &Pipeline, pixel: [f32; 4]) -> [f32; 4] {
    let mut output = [0.0; 4];
    pipeline.eval_float_compact(&pixel, &mut output);
    output
}

/// `IsProperColorSpace` — format's PT_* vs the profile-chain space
fn is_proper_color_space(check: u32, dw_format: u32) -> bool {
    let space1 = crate::pack::t_colorspace(dw_format) as i32;
    let space2 = crate::pcs::lcms_color_space(check);
    if dw_format == 0 {
        return true;
    }
    if space1 == crate::types::PT_ANY as i32 {
        return t_channels(dw_format) as i32 == crate::pcs::channels_of_color_space(check);
    }
    if space1 == space2 {
        return true;
    }
    if space1 == crate::types::PT_LABV2 as i32 && space2 == crate::types::PT_LAB as i32 {
        return true;
    }
    if space1 == crate::types::PT_LAB as i32 && space2 == crate::types::PT_LABV2 as i32 {
        return true;
    }
    false
}

/// `GetXFormColorSpaces` — chain entry/exit spaces, named-color special-cased
fn get_xform_color_spaces(profiles: &[Box<IccProfile>]) -> Option<(u32, u32)> {
    use crate::signatures::{colorspace as cs, profileclass as pc};
    let n = profiles.len();
    if n == 0 {
        return None;
    }
    let mut post_color_space = profiles[0].color_space;
    let mut input = post_color_space;
    for (i, prof) in profiles.iter().enumerate() {
        let is_input = post_color_space != cs::SigXYZData && post_color_space != cs::SigLabData;
        let cls = prof.device_class;
        let (cs_in, cs_out) = if cls == pc::SigNamedColorClass {
            (
                cs::Sig1colorData,
                if n > 1 { prof.pcs } else { prof.color_space },
            )
        } else if is_input || cls == pc::SigLinkClass {
            (prof.color_space, prof.pcs)
        } else {
            (prof.pcs, prof.color_space)
        };
        if i == 0 {
            input = cs_in;
        }
        post_color_space = cs_out;
    }
    Some((input, post_color_space))
}

/// `NormalizeXYZ` — bring white points below 2.0
fn normalize_xyz(d: &mut CieXyz) {
    while d.X > 2.0 && d.Y > 2.0 && d.Z > 2.0 {
        d.X /= 10.0;
        d.Y /= 10.0;
        d.Z /= 10.0;
    }
}

/// `SetWhitePoint` — D50 fallback then normalize
fn set_white_point(src: Option<&CieXyz>) -> CieXyz {
    match src {
        None => CieXyz {
            X: crate::types::D50X,
            Y: crate::types::D50Y,
            Z: crate::types::D50Z,
        },
        Some(s) => {
            let mut w = *s;
            normalize_xyz(&mut w);
            w
        }
    }
}

/// `_cmsHandleExtraChannels` — delegates to alpha.rs's converter-matrix impl
fn handle_extra_channels(
    input: &[u8],
    output: &mut [u8],
    ppl: u32,
    lines: u32,
    stride: &Stride,
    in_fmt: u32,
    out_fmt: u32,
    dw_flags: u32,
    ctx: Option<&Context>,
) {
    crate::alpha::handle_extra_channels(
        ctx, input, output, ppl, lines, stride, in_fmt, out_fmt, dw_flags,
    );
}

/// `cmsTRANSFORM` parity entry points — delegate to the plan with the
/// transform's own scratch.
impl Transform {
    /// `cmsDoTransform`
    pub fn do_transform(&mut self, input: &[u8], output: &mut [u8], n: u32) {
        self.plan.apply(&mut self.scratch, input, output, n);
    }

    /// `cmsDoTransformStride`
    pub fn do_transform_stride(&mut self, input: &[u8], output: &mut [u8], n: u32, stride_b: u32) {
        self.plan
            .apply_stride(&mut self.scratch, input, output, n, stride_b);
    }

    /// `cmsDoTransformLineStride`
    pub fn do_transform_line_stride(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        ppl: u32,
        lines: u32,
        bytes_per_line_in: u32,
        bytes_per_line_out: u32,
        bytes_per_plane_in: u32,
        bytes_per_plane_out: u32,
    ) {
        self.plan.apply_line_stride(
            &mut self.scratch,
            input,
            output,
            ppl,
            lines,
            bytes_per_line_in,
            bytes_per_line_out,
            bytes_per_plane_in,
            bytes_per_plane_out,
        );
    }

    /// Parallel `cmsDoTransform` — each chunk gets a fresh 64B scratch
    /// instead of the old deep pipeline clone.
    pub fn do_transform_par(&mut self, input: &[u8], output: &mut [u8], n: u32, threads: usize) {
        self.plan.apply_par(input, output, n, threads);
    }
}

#[cfg(target_arch = "aarch64")]
use self::{
    apply_packed_cmyk_clut_neon_t as apply_packed_cmyk_clut,
    apply_packed_rgb_clut_neon_t as apply_packed_rgb_clut,
};
#[cfg(target_arch = "x86_64")]
use self::{
    apply_packed_cmyk_clut_v3_t as apply_packed_cmyk_clut,
    apply_packed_rgb_clut_v3_t as apply_packed_rgb_clut,
};

const CMYK8: u32 = 6 << 16 | 4 << 3 | 1;
const CMYK16: u32 = CMYK8 + 1;
const CMY16: u32 = 5 << 16 | 3 << 3 | 2;
const GRAY8_FMT: u32 = 3 << 16 | 1 << 3 | 1;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const GRAY16_FMT: u32 = 3 << 16 | 1 << 3 | 2;
const RGB8: u32 = 4 << 16 | 3 << 3 | 1;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const RGB16: u32 = 4 << 16 | 3 << 3 | 2;
const RGBA8: u32 = RGB8 | 1 << 7;
const BGR8: u32 = RGB8 | 1 << 10;
const BGRA8: u32 = RGBA8 | 1 << 10 | 1 << 14;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const BGR16: u32 = BGR8 + 1;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const BGRA16: u32 = BGRA8 + 1;
const RGB_FLT: u32 = 1 << 22 | 4 << 16 | 3 << 3 | 4;
const RGBA_FLT: u32 = RGB_FLT | 1 << 7;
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
const LAB_FLT: u32 = 1 << 22 | 10 << 16 | 3 << 3 | 4;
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
const LABA_FLT: u32 = LAB_FLT | 1 << 7;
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
const XYZ_FLT: u32 = 1 << 22 | 9 << 16 | 3 << 3 | 4;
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
const XYZA_FLT: u32 = XYZ_FLT | 1 << 7;
const CMYK_FLT: u32 = 1 << 22 | 6 << 16 | 4 << 3 | 4;

impl TransformPlan {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub(crate) fn prepare_packed_rgb_clut(&mut self) {
        const RGBA16: u32 = RGBA8 + 1;
        if crate::packed_rgb_clut::token().is_none() {
            return;
        }
        use crate::packed_rgb_clut::PackedRgbClut;
        #[cfg(target_arch = "x86_64")]
        if self.worker == Worker::Float {
            if matches!(
                (self.input_format, self.output_format),
                (RGB_FLT | RGBA_FLT, RGB_FLT | RGBA_FLT)
            ) && self.dw_flags & FLAGS_GAMUTCHECK == 0
                && let Some(clut) = self
                    .lut
                    .as_ref()
                    .and_then(|p| p.single_clut16_float_stage(3, 3))
            {
                self.packed_rgb_clut = PackedRgbClut::from_stage_clut(clut).map(Box::new);
            }
            return;
        }
        let pair = (self.input_format, self.output_format);
        let supported = matches!(
            pair,
            (RGB8 | RGBA8, RGB8 | RGBA8 | CMYK8 | GRAY8_FMT)
                | (BGR8, BGR8 | GRAY8_FMT)
                | (BGRA8, BGRA8 | GRAY8_FMT)
                | (RGB16 | RGBA16, RGB16 | RGBA16 | CMYK16 | GRAY16_FMT)
                | (BGR16, BGR16 | GRAY16_FMT)
                | (BGRA16, BGRA16 | GRAY16_FMT)
        ) || (cfg!(target_arch = "aarch64")
            && matches!(
                pair,
                (RGB8 | RGBA8, CMY16 | CMYK16)
                    | (RGB16 | RGBA16, CMY16)
                    | (RGB16 | CMY16, RGB8 | RGBA8)
            ));
        if !supported
            || !matches!(self.worker, Worker::Cached | Worker::Precalculated)
            || !self.uses_stock_16_formatters()
        {
            return;
        }
        let byte_input = matches!(self.input_format, RGB8 | RGBA8 | BGR8 | BGRA8);
        let channels_out = crate::pack::t_channels(self.output_format);
        let Some(opt) = self.lut.as_mut().and_then(|p| p.opt_data.as_mut()) else {
            return;
        };
        self.packed_rgb_clut = match opt {
            crate::opt::OptData::ClutOnly(c) if c.params16.n_outputs == channels_out => {
                PackedRgbClut::direct(c, byte_input)
            }
            crate::opt::OptData::Prelin8(p) if byte_input && p.clut.n_outputs == channels_out => {
                PackedRgbClut::prelinearized(p)
            }
            _ => None,
        }
        .map(Box::new);
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub(crate) fn prepare_packed_cmyk_clut(&mut self) {
        const RGBA16: u32 = RGBA8 + 1;
        if crate::packed_rgb_clut::token().is_none() {
            return;
        }
        #[cfg(target_arch = "x86_64")]
        if self.worker == Worker::Float {
            if matches!(
                (self.input_format, self.output_format),
                (CMYK_FLT, RGB_FLT | RGBA_FLT)
            ) && self.dw_flags & FLAGS_GAMUTCHECK == 0
                && let Some(clut) = self
                    .lut
                    .as_ref()
                    .and_then(|p| p.single_clut16_float_stage(4, 3))
            {
                self.packed_cmyk_clut =
                    crate::packed_rgb_clut::PackedCmykClut::from_stage_clut(clut).map(Box::new);
            }
            return;
        }
        let pair = (self.input_format, self.output_format);
        let supported = matches!(
            pair,
            (CMYK8, RGB8 | RGBA8 | CMYK8) | (CMYK16, RGB16 | RGBA16 | CMYK16)
        ) || (cfg!(target_arch = "aarch64")
            && matches!(
                pair,
                (CMYK16, RGB8 | RGBA8 | CMY16 | GRAY16_FMT) | (CMYK8, CMY16 | CMYK16)
            ));
        if !supported
            || !matches!(self.worker, Worker::Cached | Worker::Precalculated)
            || !self.uses_stock_16_formatters()
        {
            return;
        }
        let byte_input = self.input_format == CMYK8;
        let Some(crate::opt::OptData::ClutOnly(c)) =
            self.lut.as_mut().and_then(|p| p.opt_data.as_mut())
        else {
            return;
        };
        let channels_out = crate::pack::t_channels(self.output_format);
        if c.params16.n_outputs != channels_out {
            return;
        }
        self.packed_cmyk_clut =
            crate::packed_rgb_clut::PackedCmykClut::direct(c, byte_input).map(Box::new);
    }

    pub(crate) fn prepare_float_matrix_shaper(&mut self, mode: crate::api::FloatCurveMode) {
        if self.worker == Worker::Float
            && self.dw_flags & (FLAGS_NOOPTIMIZE | FLAGS_GAMUTCHECK) == 0
            && self.input_format == self.output_format
            && matches!(self.input_format, RGB_FLT | RGBA_FLT)
            && !crate::spec::enabled(self.ctx.as_ref())
            && let Some(pipeline) = &self.lut
        {
            self.float_matrix_shaper = match mode {
                crate::api::FloatCurveMode::Exact => None,
                crate::api::FloatCurveMode::SampledSdr => {
                    crate::float_lut::FloatMatrixShaper::new(pipeline)
                }
                crate::api::FloatCurveMode::SampledHdr => {
                    crate::float_lut::FloatMatrixShaper::new_hdr(pipeline)
                }
            };
        }
    }

    fn packed_mat_shaper8(&self) -> Option<&crate::opt::MatShaper8Data> {
        // The optimizer adds a hint bit to the output format.
        let out_fmt = self.output_format & !(1 << 21);
        if matches!(self.input_format, RGB8 | RGBA8 | BGR8 | BGRA8)
            && matches!(out_fmt, RGB8 | RGBA8 | BGR8 | BGRA8)
            && self.uses_stock_16_formatters()
            && let Some(crate::opt::OptData::MatShaper(p)) =
                self.lut.as_ref().and_then(|l| l.opt_data.as_ref())
            && p.shaper2.len() >= 3 * 16385
        {
            Some(p)
        } else {
            None
        }
    }

    pub(crate) fn prepare_packed_gray8(&mut self) {
        if self.input_format != GRAY8_FMT
            || !matches!(self.worker, Worker::Precalculated | Worker::Cached)
            || !self.uses_stock_16_formatters()
        {
            return;
        }
        let out_fmt = self.output_format & !(1 << 21);
        let Some(lut) = &self.lut else {
            return;
        };
        match out_fmt {
            GRAY8_FMT => {
                let mut tab = Box::new([0u8; 256]);
                let mut out_w = [0u16; MAX_CHANNELS];
                for code in 0..=255u8 {
                    let in_w = [crate::pack::f8to16(code)];
                    lut.eval16(&in_w, &mut out_w);
                    tab[code as usize] = crate::pack::f16to8(out_w[0]);
                }
                self.packed_gray8 = Some(PackedGray8 {
                    table: PackedGray8Table::One(tab),
                    out_stride: 1,
                });
            }
            RGB8 | RGBA8 | BGR8 | BGRA8 => {
                let rev = matches!(out_fmt, BGR8 | BGRA8);
                let out_stride = if matches!(out_fmt, RGBA8 | BGRA8) {
                    4
                } else {
                    3
                };
                let mut tab = Box::new([[0u8; 4]; 256]);
                let mut out_w = [0u16; MAX_CHANNELS];
                for code in 0..=255u8 {
                    let in_w = [crate::pack::f8to16(code)];
                    lut.eval16(&in_w, &mut out_w);
                    let r = crate::pack::f16to8(out_w[0]);
                    let g = crate::pack::f16to8(out_w[1]);
                    let b = crate::pack::f16to8(out_w[2]);
                    tab[code as usize] = if rev { [b, g, r, 0] } else { [r, g, b, 0] };
                }
                self.packed_gray8 = Some(PackedGray8 {
                    table: PackedGray8Table::Rgb(tab),
                    out_stride,
                });
            }
            CMY16 | CMYK16 => {
                let mut tab = Box::new([[0u8; 8]; 256]);
                let mut out_w = [0u16; MAX_CHANNELS];
                for code in 0..=255u8 {
                    lut.eval16(&[crate::pack::f8to16(code)], &mut out_w);
                    // Store native-endian bytes so padded rows need no u16 alignment.
                    tab[code as usize].copy_from_slice(bytemuck::cast_slice(&out_w[..4]));
                }
                self.packed_gray8 = Some(PackedGray8 {
                    table: PackedGray8Table::Inks16(tab),
                    out_stride: if out_fmt == CMY16 { 6 } else { 8 },
                });
            }
            _ => {}
        }
    }

    pub(crate) fn prepare_packed_fast_paths(&mut self) {
        self.prepare_packed_mat_shaper8();
        self.prepare_packed_gray8();
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            self.prepare_packed_rgb_clut();
            self.prepare_packed_cmyk_clut();
        }
    }

    pub(crate) fn prepare_packed_mat_shaper8(&mut self) {
        if self.worker != Worker::Precalculated {
            return;
        }
        let Some(p) = self.packed_mat_shaper8() else {
            return;
        };
        let Ok(mut columns) = bytemuck::try_zeroed_box::<MatShaper8Columns>() else {
            return;
        };
        let (words, _) = p.shaper2[..3 * 16385].as_chunks::<16385>();
        let fill = |source: &[u16], target: &mut [u8]| {
            for (&word, byte) in source.iter().zip(target) {
                *byte = crate::pack::f16to8(word);
            }
        };
        // The usual shared output TRC needs a single 16 KiB table.
        let output = if words[0] == words[1] && words[0] == words[2] {
            let Ok(mut table) = bytemuck::try_zeroed_vec::<u8>(16385) else {
                return;
            };
            fill(&words[0], &mut table);
            PackedMatShaper8Output::Shared(table.into_boxed_slice())
        } else {
            let Ok(mut tables) = bytemuck::try_zeroed_vec::<u8>(3 * 16385) else {
                return;
            };
            fill(&p.shaper2[..3 * 16385], &mut tables);
            PackedMatShaper8Output::Separate(tables.into_boxed_slice())
        };
        // Bake the existing wrapping products for each input byte. Four
        // consecutive lanes let the compiler sum the three output channels
        // together. Keep the original output table for other plan consumers.
        for (ch, table) in columns.iter_mut().enumerate() {
            for (code, cell) in table.iter_mut().enumerate() {
                for (out, lane) in cell[..3].iter_mut().enumerate() {
                    *lane = p.shaper1[ch][code].wrapping_mul(p.mat[out][ch]);
                }
            }
        }
        self.mat_shaper8 = Some(PackedMatShaper8 {
            columns,
            output,
            offset: p.off.map(|o| o.wrapping_add(0x2000)),
        });
    }
    /// `cmsDoTransform` — n pixels, default stride
    /// Fresh per-run scratch — clones the seeded cache state.
    pub fn scratch(&self) -> TransformScratch {
        self.scratch_seed.clone()
    }

    /// `cmsDoTransform` on the shared plan — `scratch` is the only
    /// mutable state; `&self` is `Sync`.
    pub fn apply(&self, scratch: &mut TransformScratch, input: &[u8], output: &mut [u8], n: u32) {
        self.apply_strided(
            scratch,
            input,
            output,
            n,
            1,
            &Stride {
                bytes_per_line_in: 0,
                bytes_per_line_out: 0,
                bytes_per_plane_in: n * pixel_size(self.input_format),
                bytes_per_plane_out: n * pixel_size(self.output_format),
            },
        );
    }

    /// `cmsDoTransformStride`-shaped: ppl x lines with caller strides.
    pub fn apply_strided(
        &self,
        scratch: &mut TransformScratch,
        input: &[u8],
        output: &mut [u8],
        ppl: u32,
        lines: u32,
        stride: &Stride,
    ) {
        self.xform(scratch, input, output, ppl, lines, stride);
    }

    /// `cmsDoTransformStride` — n pixels, byte-stride
    pub fn apply_stride(
        &self,
        scratch: &mut TransformScratch,
        input: &[u8],
        output: &mut [u8],
        n: u32,
        stride_b: u32,
    ) {
        let stride = Stride {
            bytes_per_line_in: 0,
            bytes_per_line_out: 0,
            bytes_per_plane_in: stride_b,
            bytes_per_plane_out: stride_b,
        };
        self.xform(scratch, input, output, n, 1, &stride);
    }

    /// `cmsDoTransformLineStride` — ppl × lines with per-plane line strides
    pub fn apply_line_stride(
        &self,
        scratch: &mut TransformScratch,
        input: &[u8],
        output: &mut [u8],
        ppl: u32,
        lines: u32,
        bpl_in: u32,
        bpl_out: u32,
        bpp_in: u32,
        bpp_out: u32,
    ) {
        let stride = Stride {
            bytes_per_line_in: bpl_in,
            bytes_per_line_out: bpl_out,
            bytes_per_plane_in: bpp_in,
            bytes_per_plane_out: bpp_out,
        };
        self.xform(scratch, input, output, ppl, lines, &stride);
    }

    /// Clone the eval state for a parallel worker — everything the eval
    /// loop reads (`lut`/`opt_data`/`fmt`/`worker`/colorants) minus the
    /// non-Cloneable `user_data` and a fresh per-thread pixel cache.
    /// Multithreaded apply — splits the contiguous pixel range into
    /// `threads` chunks, each on its own thread with `self.scratch()`
    /// (64B, not the old deep clone). `&self` is `Sync`.
    /// `threads <= 1` or `n < threads` falls back to the serial path.
    pub fn apply_par(&self, input: &[u8], output: &mut [u8], n: u32, threads: usize) {
        let px_in = (crate::pack::t_channels(self.input_format)
            + crate::pack::t_extra(self.input_format)) as usize
            * pixel_size(self.input_format) as usize;
        let px_out = (crate::pack::t_channels(self.output_format)
            + crate::pack::t_extra(self.output_format)) as usize
            * pixel_size(self.output_format) as usize;
        if px_in == 0 || px_out == 0 {
            return;
        }
        let total = n as usize;
        let threads = threads.clamp(1, total.max(1));
        if threads <= 1 || total < 2 {
            let mut scratch = self.scratch();
            self.apply(&mut scratch, input, output, n);
            return;
        }
        let chunk = total.div_ceil(threads);
        let mut rest_in = input;
        let mut rest_out = output;
        std::thread::scope(|s| {
            let mut off = 0usize;
            while off < total {
                let take = chunk.min(total - off);
                let (ic, ri) = rest_in.split_at((take * px_in).min(rest_in.len()));
                let (oc, ro) = rest_out.split_at_mut((take * px_out).min(rest_out.len()));
                rest_in = ri;
                rest_out = ro;
                let npix = (ic.len() / px_in).min(oc.len() / px_out) as u32;
                let mut scratch = self.scratch();
                s.spawn(move || self.apply(&mut scratch, ic, oc, npix));
                off += take;
            }
        });
    }

    /// `xform` dispatch — worker chosen at create time.
    /// All mutable state lives in `scratch`; `&self` is read-only.
    fn xform(
        &self,
        scratch: &mut TransformScratch,
        input: &[u8],
        output: &mut [u8],
        ppl: u32,
        lines: u32,
        stride: &Stride,
    ) {
        if let Some(p) = &self.packed_gray8 {
            let cache_update = if self.worker == Worker::Cached {
                self.lut.as_ref().map(|lut| (lut, scratch))
            } else {
                None
            };
            apply_packed_gray8(p, input, output, ppl, lines, stride, cache_update);
            return;
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        if matches!(self.worker, Worker::Cached | Worker::Precalculated)
            && let Some(clut) = &self.packed_rgb_clut
            && let Some(token) = crate::packed_rgb_clut::token()
        {
            let byte_input = matches!(self.input_format, RGB8 | RGBA8 | BGR8 | BGRA8);
            let samples_in = (crate::pack::t_channels(self.input_format)
                + crate::pack::t_extra(self.input_format)) as usize;
            let channels_out = crate::pack::t_channels(self.output_format) as usize;
            let pixel_bytes_out = crate::pack::pack_factor(self.output_format) as usize;
            let in_rev = matches!(self.input_format, BGR8 | BGRA8 | BGR16 | BGRA16);
            let out_rev = matches!(
                self.output_format & !(1 << 21),
                BGR8 | BGRA8 | BGR16 | BGRA16
            );
            let copy_alpha = self.dw_flags & FLAGS_COPY_ALPHA != 0;
            return apply_packed_rgb_clut(
                token,
                clut,
                input,
                output,
                ppl,
                lines,
                stride,
                byte_input,
                samples_in,
                pixel_bytes_out,
                channels_out,
                in_rev,
                out_rev,
                copy_alpha,
                (self.worker == Worker::Cached).then_some(scratch),
            );
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        if matches!(self.worker, Worker::Cached | Worker::Precalculated)
            && let Some(clut) = &self.packed_cmyk_clut
            && let Some(token) = crate::packed_rgb_clut::token()
        {
            let channels_out = crate::pack::t_channels(self.output_format);
            let pixel_bytes_out = crate::pack::pack_factor(self.output_format);
            return apply_packed_cmyk_clut(
                token,
                clut,
                input,
                output,
                ppl,
                lines,
                stride,
                self.input_format == CMYK8,
                pixel_bytes_out as usize,
                channels_out as usize,
                (self.worker == Worker::Cached).then_some(scratch),
            );
        }
        if let Some(p) = &self.mat_shaper8 {
            let alpha = self.dw_flags & FLAGS_COPY_ALPHA != 0;
            let out_fmt = self.output_format & !(1 << 21);
            archmage::attuned!(packed_mat_shaper8_run(
                p,
                input,
                output,
                ppl,
                lines,
                stride,
                self.input_format,
                out_fmt,
                alpha,
            ));
            return;
        }
        handle_extra_channels(
            input,
            output,
            ppl,
            lines,
            stride,
            self.input_format,
            self.output_format,
            self.dw_flags,
            self.ctx.as_ref(),
        );
        match self.worker {
            Worker::Null => self.null_xform(input, output, ppl, lines, stride),
            Worker::NullFloat => self.null_float_xform(input, output, ppl, lines, stride),
            Worker::Precalculated => {
                self.xform16(scratch, input, output, ppl, lines, stride, false, false)
            }
            Worker::PrecalculatedGamutCheck => {
                self.xform16(scratch, input, output, ppl, lines, stride, true, false)
            }
            Worker::Cached => self.xform16(scratch, input, output, ppl, lines, stride, false, true),
            Worker::CachedGamutCheck => {
                self.xform16(scratch, input, output, ppl, lines, stride, true, true)
            }
            Worker::Float => self.xform_f32(input, output, ppl, lines, stride, false),
            Worker::Noop => {}
            Worker::Foreign => {
                if let Some(invoke) = *crate::context::XFORM_HOOKS
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                {
                    invoke(
                        self as *const TransformPlan as usize,
                        input.as_ptr(),
                        output.as_mut_ptr(),
                        ppl,
                        lines,
                        stride.bytes_per_line_in,
                        stride.bytes_per_line_out,
                        stride.bytes_per_plane_in,
                        stride.bytes_per_plane_out,
                    );
                }
            }
        }
    }

    fn null_xform(&self, input: &[u8], output: &mut [u8], ppl: u32, lines: u32, stride: &Stride) {
        let info = PackInfo {
            input_format: self.input_format,
            output_format: self.output_format,
            stride: 0,
        };
        let (unroll, pack) = match self.fmt {
            Fmt::F16 { unroll, pack } => (unroll, pack),
            _ => return,
        };
        let mut w_in = [0u16; MAX_CHANNELS];
        let mut i_off = 0usize;
        let mut o_off = 0usize;
        for _ in 0..lines {
            let mut accum = i_off;
            let mut out_pos = o_off;
            for _ in 0..ppl {
                accum += unroll(&info, &mut w_in, &input[accum..], stride.bytes_per_plane_in);
                out_pos += pack(
                    &info,
                    &w_in,
                    &mut output[out_pos..],
                    stride.bytes_per_plane_out,
                );
            }
            i_off += stride.bytes_per_line_in as usize;
            o_off += stride.bytes_per_line_out as usize;
        }
    }

    fn null_float_xform(
        &self,
        input: &[u8],
        output: &mut [u8],
        ppl: u32,
        lines: u32,
        stride: &Stride,
    ) {
        let info = PackInfo {
            input_format: self.input_format,
            output_format: self.output_format,
            stride: 0,
        };
        let (unroll, pack) = match self.fmt {
            Fmt::F32 { unroll, pack } => (unroll, pack),
            _ => return,
        };
        let mut f_in = [0f32; MAX_CHANNELS];
        let mut i_off = 0usize;
        let mut o_off = 0usize;
        for _ in 0..lines {
            let mut accum = i_off;
            let mut out_pos = o_off;
            for _ in 0..ppl {
                accum += unroll(&info, &mut f_in, &input[accum..], stride.bytes_per_plane_in);
                out_pos += pack(
                    &info,
                    &f_in,
                    &mut output[out_pos..],
                    stride.bytes_per_plane_out,
                );
            }
            i_off += stride.bytes_per_line_in as usize;
            o_off += stride.bytes_per_line_out as usize;
        }
    }

    fn uses_stock_16_formatters(&self) -> bool {
        use crate::pack::{Pack16Fn, Unpack16Fn, foreign_pack16, foreign_unpack16};
        match self.fmt {
            Fmt::F16 { unroll, pack } => {
                !std::ptr::fn_addr_eq(unroll, foreign_unpack16 as Unpack16Fn)
                    && !std::ptr::fn_addr_eq(pack, foreign_pack16 as Pack16Fn)
            }
            _ => false,
        }
    }

    /// `PrecalculatedXFORM`/`CachedXFORM` (+ gamut variants)
    fn xform16(
        &self,
        scratch: &mut TransformScratch,
        input: &[u8],
        output: &mut [u8],
        ppl: u32,
        lines: u32,
        stride: &Stride,
        gamut: bool,
        cache: bool,
    ) {
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        if !gamut
            && self.input_format == GRAY16_FMT
            && self.uses_stock_16_formatters()
            && let Some(crate::opt::OptData::ClutOnly(c)) =
                self.lut.as_ref().and_then(|l| l.opt_data.as_ref())
        {
            let p = &c.params16;
            if p.kernel == crate::intrp::KernelKind::Eval1
                && p.foreign.is_none()
                && p.n_inputs == 1
                && p.opta[0] == p.n_outputs
                && p.domain[0] <= 255
                && let crate::intrp::InterpTable::U16Rc(grid) = &p.table
                && grid.len() == ((p.domain[0] + 1) * p.n_outputs) as usize
            {
                type GrayLoop =
                    fn(&[u16], &[u8], &mut [u8], u32, u32, &Stride, Option<&mut TransformScratch>);
                let run: Option<GrayLoop> = match (p.n_outputs, self.output_format) {
                    (3, RGB8) => Some(packed_gray16_loop::<3, 3>),
                    (3, RGBA8) => Some(packed_gray16_loop::<3, 4>),
                    (3, RGB16 | CMY16) => Some(packed_gray16_loop::<3, 6>),
                    (4, CMYK16) => Some(packed_gray16_loop::<4, 8>),
                    _ => None,
                };
                if let Some(run) = run {
                    return run(
                        grid,
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                        cache.then_some(scratch),
                    );
                }
            }
        }
        // Fused fast paths — same math as the generic unroll→eval→pack
        // chain but with the whole pixel transform inlined.
        if !cache
            && !gamut
            && self.input_format == (self.output_format & !(1 << 21))
            && let Some(p) = self.packed_mat_shaper8()
        {
            match self.input_format {
                RGB8 => mat_shaper8_loop::<3, false>(p, input, output, ppl, lines, stride),
                RGBA8 => mat_shaper8_loop::<4, false>(p, input, output, ppl, lines, stride),
                BGR8 => mat_shaper8_loop::<3, true>(p, input, output, ppl, lines, stride),
                _ => mat_shaper8_loop::<4, true>(p, input, output, ppl, lines, stride),
            }
            return;
        }
        const RGB16: u32 = RGB8 + 1;
        const RGBA16: u32 = RGBA8 + 1;
        if !gamut
            && matches!(
                (self.input_format, self.output_format),
                (CMYK8, RGB8 | RGBA8 | CMYK8) | (CMYK16, RGB16 | RGBA16 | CMYK16)
            )
            && self.uses_stock_16_formatters()
            && let Some(crate::opt::OptData::ClutOnly(c)) =
                self.lut.as_ref().and_then(|l| l.opt_data.as_ref())
        {
            let p = &c.params16;
            let channels_out = crate::pack::t_channels(self.output_format);
            if p.n_inputs == 4
                && p.n_outputs == channels_out
                && p.foreign.is_none()
                && matches!(
                    p.interpolation,
                    crate::intrp::Interpolation::Lerp16(f)
                        if std::ptr::fn_addr_eq(f, crate::intrp::eval4_inputs as crate::intrp::InterpFn16)
                )
            {
                let samples_out = channels_out + crate::pack::t_extra(self.output_format);
                let cache = cache.then_some(scratch);
                let run = if self.input_format == CMYK8 {
                    dispatch_clut_eval4_packed::<1>
                } else {
                    dispatch_clut_eval4_packed::<2>
                };
                return run(
                    p,
                    input,
                    output,
                    ppl,
                    lines,
                    stride,
                    samples_out as usize,
                    channels_out as usize,
                    cache,
                );
            }
        }
        if !gamut
            && self.input_format == RGB8
            && self.output_format == RGB8
            && self.uses_stock_16_formatters()
            && let Some(opt) = self.lut.as_ref().and_then(|l| l.opt_data.as_ref())
        {
            match opt {
                crate::opt::OptData::Prelin8(p8)
                    if p8.clut.n_outputs == 3 && p8.clut.tab16.is_some() =>
                {
                    #[cfg(target_arch = "x86_64")]
                    if let Some(token) = crate::intrp::x64v3_cached() {
                        return prelin8_rgb8_loop_v3(
                            token,
                            p8,
                            input,
                            output,
                            ppl,
                            lines,
                            stride,
                            cache.then_some(scratch),
                        );
                    }
                }
                crate::opt::OptData::ClutOnly(c)
                    if c.params16.n_inputs == 3
                        && c.params16.n_outputs == 3
                        && c.params16.foreign.is_none()
                        && matches!(
                            c.params16.interpolation,
                            crate::intrp::Interpolation::Lerp16(f)
                                if std::ptr::fn_addr_eq(f, crate::intrp::tetrahedral_interp16 as crate::intrp::InterpFn16)
                        ) =>
                {
                    let p = &c.params16;
                    let cache = cache.then_some(scratch);
                    #[cfg(target_arch = "x86_64")]
                    if let Some(token) = crate::intrp::x64v3_cached() {
                        return clut8_tetra_loop_v3(
                            token, p, input, output, ppl, lines, stride, cache,
                        );
                    }
                    return packed_rgb8_eval_loop(
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                        cache,
                        |rgb| {
                            encode_rgb8(crate::intrp::tetra3_interp16(
                                rgb.map(crate::pack::f8to16),
                                p,
                            ))
                        },
                    );
                }
                _ => {}
            }
        }
        if !cache && !gamut {
            // Identity + identical non-planar formats: unroll→copy→pack is a
            // byte-exact round trip, so the whole transform is a line copy.
            // whole-pixel memcpy is only valid when no extra channel exists —
            // C's unroll/pack leaves extra bytes untouched unless COPY_ALPHA.
            if self.input_format == self.output_format
                && crate::pack::t_planar(self.input_format) == 0
                && crate::pack::t_extra(self.input_format) == 0
                && let Some(l) = self.lut.as_ref()
                && let Some(crate::opt::OptData::Identity) = l.opt_data.as_ref()
            {
                let pplb = ppl as usize
                    * (crate::pack::t_channels(self.input_format)
                        + crate::pack::t_extra(self.input_format)) as usize
                    * pixel_size(self.input_format) as usize;
                let mut i_off = 0usize;
                let mut o_off = 0usize;
                for _ in 0..lines {
                    output[o_off..o_off + pplb].copy_from_slice(&input[i_off..i_off + pplb]);
                    i_off += stride.bytes_per_line_in as usize;
                    o_off += stride.bytes_per_line_out as usize;
                }
                return;
            }
            if self.input_format == RGB16
                && self.output_format == RGB16
                && let Some(l) = self.lut.as_ref()
            {
                if let Some(crate::opt::OptData::MatShaper(p)) = l.opt_data.as_ref() {
                    let ppl6 = ppl as usize * 6;
                    let mut i_off = 0usize;
                    let mut o_off = 0usize;
                    for _ in 0..lines {
                        let iline = &input[i_off..i_off + ppl6];
                        let oline = &mut output[o_off..o_off + ppl6];
                        for i in 0..ppl as usize {
                            let px = i * 6;
                            let r = p.shaper1[0][(u16::from_le_bytes(
                                iline[px..px + 2].try_into().unwrap(),
                            ) & 0xff) as usize];
                            let g = p.shaper1[1][(u16::from_le_bytes(
                                iline[px + 2..px + 4].try_into().unwrap(),
                            ) & 0xff) as usize];
                            let b = p.shaper1[2][(u16::from_le_bytes(
                                iline[px + 4..px + 6].try_into().unwrap(),
                            ) & 0xff) as usize];
                            let l1 = (p.mat[0][0]
                                .wrapping_mul(r)
                                .wrapping_add(p.mat[0][1].wrapping_mul(g))
                                .wrapping_add(p.mat[0][2].wrapping_mul(b))
                                .wrapping_add(p.off[0])
                                .wrapping_add(0x2000))
                                >> 14;
                            let l2 = (p.mat[1][0]
                                .wrapping_mul(r)
                                .wrapping_add(p.mat[1][1].wrapping_mul(g))
                                .wrapping_add(p.mat[1][2].wrapping_mul(b))
                                .wrapping_add(p.off[1])
                                .wrapping_add(0x2000))
                                >> 14;
                            let l3 = (p.mat[2][0]
                                .wrapping_mul(r)
                                .wrapping_add(p.mat[2][1].wrapping_mul(g))
                                .wrapping_add(p.mat[2][2].wrapping_mul(b))
                                .wrapping_add(p.off[2])
                                .wrapping_add(0x2000))
                                >> 14;
                            oline[px..px + 2].copy_from_slice(
                                &p.shaper2[l1.clamp(0, 16384) as usize].to_le_bytes(),
                            );
                            oline[px + 2..px + 4].copy_from_slice(
                                &p.shaper2[16385 + l2.clamp(0, 16384) as usize].to_le_bytes(),
                            );
                            oline[px + 4..px + 6].copy_from_slice(
                                &p.shaper2[2 * 16385 + l3.clamp(0, 16384) as usize].to_le_bytes(),
                            );
                        }
                        i_off += stride.bytes_per_line_in as usize;
                        o_off += stride.bytes_per_line_out as usize;
                    }
                    return;
                }
                if let Some(crate::opt::OptData::ClutOnly(c)) = l.opt_data.as_ref() {
                    // Fused `unroll3_words`→3-in/3-out tetrahedral→`pack3_words`.
                    if c.params16.n_outputs == 3
                        && matches!(
                            c.params16.interpolation,
                            crate::intrp::Interpolation::Lerp16(f)
                                if std::ptr::fn_addr_eq(
                                    f,
                                    crate::intrp::tetrahedral_interp16
                                        as crate::intrp::InterpFn16,
                                )
                        )
                    {
                        #[cfg(target_arch = "x86_64")]
                        if let Some(token) = crate::intrp::x64v3_cached() {
                            return clut16_tetra_loop_v3(
                                token,
                                &c.params16,
                                input,
                                output,
                                ppl,
                                lines,
                                stride,
                                6,
                                6,
                            );
                        }
                        return clut16_tetra_loop_scalar(
                            &c.params16,
                            input,
                            output,
                            ppl,
                            lines,
                            stride,
                            6,
                            6,
                        );
                    }
                }
                if let Some(crate::opt::OptData::Curves16(c)) = l.opt_data.as_ref() {
                    // Fused `unroll3_words`→`Curves16`→`pack3_words` —
                    // 3 full-width tables indexed straight from registers,
                    // no `w_in`/`w_out` stack round-trip.
                    if c.curves.len() == 3 && c.curves.iter().all(|t| t.len() == 0x10000) {
                        let t0: &[u16; 0x10000] = c.curves[0].as_slice().try_into().unwrap();
                        let t1: &[u16; 0x10000] = c.curves[1].as_slice().try_into().unwrap();
                        let t2: &[u16; 0x10000] = c.curves[2].as_slice().try_into().unwrap();
                        let ppl6 = ppl as usize * 6;
                        let mut i_off = 0usize;
                        let mut o_off = 0usize;
                        for _ in 0..lines {
                            let iline = &input[i_off..i_off + ppl6];
                            let oline = &mut output[o_off..o_off + ppl6];
                            for i in 0..ppl as usize {
                                let px = i * 6;
                                let r = t0[u16::from_le_bytes(iline[px..px + 2].try_into().unwrap())
                                    as usize];
                                let g = t1[u16::from_le_bytes(
                                    iline[px + 2..px + 4].try_into().unwrap(),
                                ) as usize];
                                let b = t2[u16::from_le_bytes(
                                    iline[px + 4..px + 6].try_into().unwrap(),
                                ) as usize];
                                let px64 = (r as u64) | ((g as u64) << 16) | ((b as u64) << 32);
                                oline[px..px + 6].copy_from_slice(&px64.to_le_bytes()[..6]);
                            }
                            i_off += stride.bytes_per_line_in as usize;
                            o_off += stride.bytes_per_line_out as usize;
                        }
                        return;
                    }
                }
            }
            if self.input_format == RGBA16
                && self.output_format == RGBA16
                && let Some(l) = self.lut.as_ref()
            {
                if let Some(crate::opt::OptData::ClutOnly(c)) = l.opt_data.as_ref() {
                    // `unroll3_words_skip1`→tetra3→`pack3_words_and_skip1`
                    if c.params16.n_outputs == 3
                        && matches!(
                            c.params16.interpolation,
                            crate::intrp::Interpolation::Lerp16(f)
                                if std::ptr::fn_addr_eq(
                                    f,
                                    crate::intrp::tetrahedral_interp16
                                        as crate::intrp::InterpFn16,
                                )
                        )
                    {
                        #[cfg(target_arch = "x86_64")]
                        if let Some(token) = crate::intrp::x64v3_cached() {
                            return clut16_tetra_loop_v3(
                                token,
                                &c.params16,
                                input,
                                output,
                                ppl,
                                lines,
                                stride,
                                8,
                                8,
                            );
                        }
                        return clut16_tetra_loop_scalar(
                            &c.params16,
                            input,
                            output,
                            ppl,
                            lines,
                            stride,
                            8,
                            8,
                        );
                    }
                }
                if let Some(crate::opt::OptData::Curves16(c)) = l.opt_data.as_ref() {
                    // `unroll3_words_skip1`→Curves16→`pack3_words_and_skip1`
                    if c.curves.len() == 3 && c.curves.iter().all(|t| t.len() == 0x10000) {
                        let t0: &[u16; 0x10000] = c.curves[0].as_slice().try_into().unwrap();
                        let t1: &[u16; 0x10000] = c.curves[1].as_slice().try_into().unwrap();
                        let t2: &[u16; 0x10000] = c.curves[2].as_slice().try_into().unwrap();
                        let ppl8 = ppl as usize * 8;
                        let mut i_off = 0usize;
                        let mut o_off = 0usize;
                        for _ in 0..lines {
                            let iline = &input[i_off..i_off + ppl8];
                            let oline = &mut output[o_off..o_off + ppl8];
                            for i in 0..ppl as usize {
                                let px = i * 8;
                                let r = t0[u16::from_le_bytes(iline[px..px + 2].try_into().unwrap())
                                    as usize];
                                let g = t1[u16::from_le_bytes(
                                    iline[px + 2..px + 4].try_into().unwrap(),
                                ) as usize];
                                let b = t2[u16::from_le_bytes(
                                    iline[px + 4..px + 6].try_into().unwrap(),
                                ) as usize];
                                let px64 = (r as u64) | ((g as u64) << 16) | ((b as u64) << 32);
                                oline[px..px + 6].copy_from_slice(&px64.to_le_bytes()[..6]);
                            }
                            i_off += stride.bytes_per_line_in as usize;
                            o_off += stride.bytes_per_line_out as usize;
                        }
                        return;
                    }
                }
            }
            if self.input_format == RGB8
                && self.output_format == RGB8
                && let Some(l) = self.lut.as_ref()
                && let Some(crate::opt::OptData::Curves16(c)) = l.opt_data.as_ref()
            {
                // `unroll3_bytes`→Curves8 (256-pt)→`pack3_bytes`
                if c.curves.len() == 3 && c.curves.iter().all(|t| t.len() == 256) {
                    let t0: &[u16; 256] = c.curves[0].as_slice().try_into().unwrap();
                    let t1: &[u16; 256] = c.curves[1].as_slice().try_into().unwrap();
                    let t2: &[u16; 256] = c.curves[2].as_slice().try_into().unwrap();
                    let ppl3 = ppl as usize * 3;
                    let mut i_off = 0usize;
                    let mut o_off = 0usize;
                    for _ in 0..lines {
                        let iline = &input[i_off..i_off + ppl3];
                        let oline = &mut output[o_off..o_off + ppl3];
                        for i in 0..ppl as usize {
                            let px = i * 3;
                            oline[px] = crate::pack::f16to8(t0[iline[px] as usize]);
                            oline[px + 1] = crate::pack::f16to8(t1[iline[px + 1] as usize]);
                            oline[px + 2] = crate::pack::f16to8(t2[iline[px + 2] as usize]);
                        }
                        i_off += stride.bytes_per_line_in as usize;
                        o_off += stride.bytes_per_line_out as usize;
                    }
                    return;
                }
            }
            const GRAY8: u32 = 3 << 16 | 1 << 3 | 1;
            const GRAY16: u32 = 3 << 16 | 1 << 3 | 2;
            // Fused `unroll1_byte`→eval→`pack1_byte`…N bytes — 8-bit
            // variants of the 1-input gray shapes.
            if self.input_format == GRAY8
                && let Some(l) = self.lut.as_ref()
            {
                let of = self.output_format;
                let plain8 = crate::pack::t_bytes(of) == 1
                    && crate::pack::t_colorspace(of) != crate::types::PT_LABV2
                    && crate::pack::t_extra(of) == 0
                    && crate::pack::t_doswap(of) == 0
                    && crate::pack::t_flavor(of) == 0
                    && crate::pack::t_swapfirst(of) == 0
                    && crate::pack::t_endian16(of) == 0
                    && crate::pack::t_premul(of) == 0
                    && crate::pack::t_planar(of) == 0;
                if plain8 {
                    if let Some(crate::opt::OptData::Curves16(c)) = l.opt_data.as_ref() {
                        // 256-pt tables, eval index = input byte.
                        if crate::pack::t_channels(of) as usize == c.curves.len()
                            && c.curves.iter().all(|t| t.len() == 256)
                        {
                            let n_out = c.curves.len();
                            let pplo = ppl as usize * n_out;
                            let mut i_off = 0usize;
                            let mut o_off = 0usize;
                            for _ in 0..lines {
                                let iline = &input[i_off..i_off + ppl as usize];
                                let oline = &mut output[o_off..o_off + pplo];
                                for i in 0..ppl as usize {
                                    let v = iline[i] as usize;
                                    let po = i * n_out;
                                    for (cch, t) in c.curves.iter().enumerate() {
                                        oline[po + cch] = crate::pack::f16to8(t[v]);
                                    }
                                }
                                i_off += stride.bytes_per_line_in as usize;
                                o_off += stride.bytes_per_line_out as usize;
                            }
                            return;
                        }
                    }
                    if let Some(crate::opt::OptData::ClutOnly(c)) = l.opt_data.as_ref() {
                        let n_out = c.params16.n_outputs as usize;
                        let interp1d = match c.params16.interpolation {
                            crate::intrp::Interpolation::Lerp16(f)
                                if std::ptr::fn_addr_eq(
                                    f,
                                    crate::intrp::eval1_input as crate::intrp::InterpFn16,
                                ) =>
                            {
                                Some(crate::intrp::eval1_input as crate::intrp::InterpFn16)
                            }
                            crate::intrp::Interpolation::Lerp16(f)
                                if std::ptr::fn_addr_eq(
                                    f,
                                    crate::intrp::lin_lerp_1d as crate::intrp::InterpFn16,
                                ) =>
                            {
                                Some(crate::intrp::lin_lerp_1d as crate::intrp::InterpFn16)
                            }
                            _ => None,
                        };
                        if let Some(eval1d) = interp1d.filter(|_| {
                            (1..=4).contains(&n_out) && crate::pack::t_channels(of) == n_out as u32
                        }) {
                            let p = &c.params16;
                            let pplo = ppl as usize * n_out;
                            let mut i_off = 0usize;
                            let mut o_off = 0usize;
                            for _ in 0..lines {
                                let iline = &input[i_off..i_off + ppl as usize];
                                let oline = &mut output[o_off..o_off + pplo];
                                let mut w_out = [0u16; 4];
                                for i in 0..ppl as usize {
                                    let v = crate::pack::f8to16(iline[i]);
                                    eval1d(&[v], &mut w_out, p);
                                    let po = i * n_out;
                                    for cch in 0..n_out {
                                        oline[po + cch] = crate::pack::f16to8(w_out[cch]);
                                    }
                                }
                                i_off += stride.bytes_per_line_in as usize;
                                o_off += stride.bytes_per_line_out as usize;
                            }
                            return;
                        }
                    }
                }
            }
            // Fused `unroll1_word`→`eval1_input`→N-word pack — resampled
            // 1-input CLUTs (gray→gray, gray→Lab, gray→RGB).
            if self.input_format == GRAY16
                && let Some(l) = self.lut.as_ref()
                && let Some(crate::opt::OptData::ClutOnly(c)) = l.opt_data.as_ref()
            {
                let of = self.output_format;
                let plain16 = crate::pack::t_bytes(of) == 2
                    && crate::pack::t_colorspace(of) != crate::types::PT_LABV2
                    && crate::pack::t_extra(of) == 0
                    && crate::pack::t_doswap(of) == 0
                    && crate::pack::t_flavor(of) == 0
                    && crate::pack::t_swapfirst(of) == 0
                    && crate::pack::t_endian16(of) == 0
                    && crate::pack::t_premul(of) == 0
                    && crate::pack::t_planar(of) == 0;
                let n_out = c.params16.n_outputs as usize;
                let interp1d = match c.params16.interpolation {
                    crate::intrp::Interpolation::Lerp16(f)
                        if std::ptr::fn_addr_eq(
                            f,
                            crate::intrp::eval1_input as crate::intrp::InterpFn16,
                        ) =>
                    {
                        Some(crate::intrp::eval1_input as crate::intrp::InterpFn16)
                    }
                    crate::intrp::Interpolation::Lerp16(f)
                        if std::ptr::fn_addr_eq(
                            f,
                            crate::intrp::lin_lerp_1d as crate::intrp::InterpFn16,
                        ) =>
                    {
                        Some(crate::intrp::lin_lerp_1d as crate::intrp::InterpFn16)
                    }
                    _ => None,
                };
                if let Some(eval1d) = interp1d.filter(|_| {
                    plain16
                        && (1..=4).contains(&n_out)
                        && crate::pack::t_channels(of) == n_out as u32
                }) {
                    let p = &c.params16;
                    let obpp = n_out * 2;
                    let ppl2 = ppl as usize * 2;
                    let pplo = ppl as usize * obpp;
                    let mut i_off = 0usize;
                    let mut o_off = 0usize;
                    for _ in 0..lines {
                        let iline = &input[i_off..i_off + ppl2];
                        let oline = &mut output[o_off..o_off + pplo];
                        let mut w_out = [0u16; 4];
                        for i in 0..ppl as usize {
                            let px = i * 2;
                            let v = u16::from_le_bytes(iline[px..px + 2].try_into().unwrap());
                            eval1d(&[v], &mut w_out, p);
                            let po = i * obpp;
                            for cch in 0..n_out {
                                oline[po + cch * 2..po + cch * 2 + 2]
                                    .copy_from_slice(&w_out[cch].to_le_bytes());
                            }
                        }
                        i_off += stride.bytes_per_line_in as usize;
                        o_off += stride.bytes_per_line_out as usize;
                    }
                    return;
                }
            }
            if self.input_format == GRAY16
                && self.output_format == GRAY16
                && let Some(l) = self.lut.as_ref()
                && let Some(crate::opt::OptData::Curves16(c)) = l.opt_data.as_ref()
            {
                // Fused `unroll1_word`→1-curve `Curves16`→`pack1_word`.
                if c.curves.first().map(|t| t.len()) == Some(0x10000) {
                    let t: &[u16; 0x10000] = c.curves[0].as_slice().try_into().unwrap();
                    let ppl2 = ppl as usize * 2;
                    let mut i_off = 0usize;
                    let mut o_off = 0usize;
                    for _ in 0..lines {
                        let iline = &input[i_off..i_off + ppl2];
                        let oline = &mut output[o_off..o_off + ppl2];
                        for i in 0..ppl as usize {
                            let px = i * 2;
                            let v = t[u16::from_le_bytes(iline[px..px + 2].try_into().unwrap())
                                as usize];
                            oline[px..px + 2].copy_from_slice(&v.to_le_bytes());
                        }
                        i_off += stride.bytes_per_line_in as usize;
                        o_off += stride.bytes_per_line_out as usize;
                    }
                    return;
                }
            }
        }
        // Cached fused path — C's `CachedXFORM` memcmp's `wIn` against
        // `CacheIn` (32B); w_in[3..16] is always zero so the 6 channel
        // bytes as one u64 are an equivalent compare. The cache arrays
        // start zeroed (C `_cmsMallocZero`), mirrored by `cv = 0, co = 0`.
        if cache && !gamut {
            const RGB16: u32 = 4 << 16 | 3 << 3 | 2;
            const RGBA16: u32 = 4 << 16 | 1 << 7 | 3 << 3 | 2;
            let ipx = if self.input_format == RGB16 {
                6
            } else if self.input_format == RGBA16 {
                8
            } else {
                0
            };
            let opx = if self.output_format == RGB16 {
                6
            } else if self.output_format == RGBA16 {
                8
            } else {
                0
            };
            if ipx != 0
                && opx != 0
                && let Some(l) = self.lut.as_ref()
            {
                if let Some(crate::opt::OptData::Curves16(c)) = l.opt_data.as_ref()
                    && c.curves.len() == 3
                    && c.curves.iter().all(|t| t.len() == 0x10000)
                {
                    let t0: &[u16; 0x10000] = c.curves[0].as_slice().try_into().unwrap();
                    let t1: &[u16; 0x10000] = c.curves[1].as_slice().try_into().unwrap();
                    let t2: &[u16; 0x10000] = c.curves[2].as_slice().try_into().unwrap();
                    let ppli = ppl as usize * ipx;
                    let pplo = ppl as usize * opx;
                    let mut cv = scratch.cache_in[0] as u64
                        | (scratch.cache_in[1] as u64) << 16
                        | (scratch.cache_in[2] as u64) << 32;
                    let mut co = scratch.cache_out[0] as u64
                        | (scratch.cache_out[1] as u64) << 16
                        | (scratch.cache_out[2] as u64) << 32;
                    let mut i_off = 0usize;
                    let mut o_off = 0usize;
                    for _ in 0..lines {
                        let iline = &input[i_off..i_off + ppli];
                        let oline = &mut output[o_off..o_off + pplo];
                        for i in 0..ppl as usize {
                            let px = i * ipx;
                            let v64 = (u16::from_le_bytes(iline[px..px + 2].try_into().unwrap())
                                as u64)
                                | ((u16::from_le_bytes(iline[px + 2..px + 4].try_into().unwrap())
                                    as u64)
                                    << 16)
                                | ((u16::from_le_bytes(iline[px + 4..px + 6].try_into().unwrap())
                                    as u64)
                                    << 32);
                            let px64 = if v64 == cv {
                                co
                            } else {
                                let o64 = (t0[v64 as u16 as usize] as u64)
                                    | ((t1[(v64 >> 16) as u16 as usize] as u64) << 16)
                                    | ((t2[(v64 >> 32) as u16 as usize] as u64) << 32);
                                cv = v64;
                                co = o64;
                                o64
                            };
                            let po = i * opx;
                            oline[po..po + 6].copy_from_slice(&px64.to_le_bytes()[..6]);
                        }
                        i_off += stride.bytes_per_line_in as usize;
                        o_off += stride.bytes_per_line_out as usize;
                    }
                    return;
                }
                if let Some(crate::opt::OptData::ClutOnly(c)) = l.opt_data.as_ref()
                    && c.params16.n_outputs == 3
                    && matches!(
                        c.params16.interpolation,
                        crate::intrp::Interpolation::Lerp16(f)
                            if std::ptr::fn_addr_eq(
                                f,
                                crate::intrp::tetrahedral_interp16
                                    as crate::intrp::InterpFn16,
                            )
                    )
                {
                    #[cfg(target_arch = "x86_64")]
                    if let Some(token) = crate::intrp::x64v3_cached() {
                        return clut16_tetra_cached_v3(
                            token,
                            &c.params16,
                            input,
                            output,
                            ppl,
                            lines,
                            stride,
                            ipx,
                            opx,
                            &scratch.cache_in,
                            &scratch.cache_out,
                        );
                    }
                    let p = &c.params16;
                    let ppli = ppl as usize * ipx;
                    let pplo = ppl as usize * opx;
                    let mut cv = scratch.cache_in[0] as u64
                        | (scratch.cache_in[1] as u64) << 16
                        | (scratch.cache_in[2] as u64) << 32;
                    let mut co = scratch.cache_out[0] as u64
                        | (scratch.cache_out[1] as u64) << 16
                        | (scratch.cache_out[2] as u64) << 32;
                    let mut i_off = 0usize;
                    let mut o_off = 0usize;
                    for _ in 0..lines {
                        let iline = &input[i_off..i_off + ppli];
                        let oline = &mut output[o_off..o_off + pplo];
                        for i in 0..ppl as usize {
                            let px = i * ipx;
                            let v64 = (u16::from_le_bytes(iline[px..px + 2].try_into().unwrap())
                                as u64)
                                | ((u16::from_le_bytes(iline[px + 2..px + 4].try_into().unwrap())
                                    as u64)
                                    << 16)
                                | ((u16::from_le_bytes(iline[px + 4..px + 6].try_into().unwrap())
                                    as u64)
                                    << 32);
                            let px64 = if v64 == cv {
                                co
                            } else {
                                let vin = [v64 as u16, (v64 >> 16) as u16, (v64 >> 32) as u16];
                                let [r, g, b] = crate::intrp::tetra3_interp16(vin, p);
                                let o64 = (r as u64) | ((g as u64) << 16) | ((b as u64) << 32);
                                cv = v64;
                                co = o64;
                                o64
                            };
                            let po = i * opx;
                            oline[po..po + 6].copy_from_slice(&px64.to_le_bytes()[..6]);
                        }
                        i_off += stride.bytes_per_line_in as usize;
                        o_off += stride.bytes_per_line_out as usize;
                    }
                    return;
                }
            }
        }
        let info = PackInfo {
            input_format: self.input_format,
            output_format: self.output_format,
            stride: 0,
        };
        let (unroll, pack) = match self.fmt {
            Fmt::F16 { unroll, pack } => (unroll, pack),
            _ => return,
        };
        if !gamut
            && let Some(l) = self.lut.as_ref()
            && let Some(od) = l.opt_data.as_ref()
        {
            let ci = &mut scratch.cache_in;
            let co = &mut scratch.cache_out;
            match od {
                crate::opt::OptData::ClutOnly(c) => {
                    use crate::intrp::{self as ip, InterpFn16};
                    let f = match c.params16.interpolation {
                        ip::Interpolation::Lerp16(f) => f,
                        _ => unreachable!("clut16 on float params"),
                    };
                    macro_rules! run {
                        ($k:expr) => {
                            return xform16_run(
                                unroll,
                                pack,
                                &info,
                                input,
                                output,
                                ppl,
                                lines,
                                stride,
                                cache,
                                ci,
                                co,
                                |i, o| $k(i, o, &c.params16),
                            )
                        };
                    }
                    // Concrete-kernel dispatch — the fn ptr resolves
                    // once so the per-pixel call inlines fully.
                    if std::ptr::fn_addr_eq(f, ip::eval4_inputs as InterpFn16) {
                        run!(ip::eval4_inputs)
                    } else if std::ptr::fn_addr_eq(f, ip::tetrahedral_interp16 as InterpFn16) {
                        run!(ip::tetrahedral_interp16)
                    } else if std::ptr::fn_addr_eq(f, ip::trilinear_interp16 as InterpFn16) {
                        run!(ip::trilinear_interp16)
                    } else if std::ptr::fn_addr_eq(f, ip::bilinear_interp16 as InterpFn16) {
                        run!(ip::bilinear_interp16)
                    } else if std::ptr::fn_addr_eq(f, ip::lin_lerp_1d as InterpFn16) {
                        run!(ip::lin_lerp_1d)
                    } else if std::ptr::fn_addr_eq(f, ip::eval1_input as InterpFn16) {
                        run!(ip::eval1_input)
                    } else {
                        return xform16_run(
                            unroll,
                            pack,
                            &info,
                            input,
                            output,
                            ppl,
                            lines,
                            stride,
                            cache,
                            ci,
                            co,
                            |i, o| f(i, o, &c.params16),
                        );
                    }
                }
                crate::opt::OptData::MatShaper(_) => {
                    return xform16_run(
                        unroll,
                        pack,
                        &info,
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                        cache,
                        ci,
                        co,
                        |i, o| {
                            crate::opt::mat_shaper_eval16(i, o, od);
                        },
                    );
                }
                crate::opt::OptData::Curves16(_) => {
                    return xform16_run(
                        unroll,
                        pack,
                        &info,
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                        cache,
                        ci,
                        co,
                        |i, o| {
                            crate::opt::fast_eval_curves16(i, o, od);
                        },
                    );
                }
                crate::opt::OptData::Prelin16(_) => {
                    return xform16_run(
                        unroll,
                        pack,
                        &info,
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                        cache,
                        ci,
                        co,
                        |i, o| {
                            crate::opt::prelin_eval16(i, o, od);
                        },
                    );
                }
                crate::opt::OptData::Prelin8(_) => {
                    return xform16_run(
                        unroll,
                        pack,
                        &info,
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                        cache,
                        ci,
                        co,
                        |i, o| {
                            crate::opt::prelin_eval8(i, o, od);
                        },
                    );
                }
                crate::opt::OptData::Identity => {
                    return xform16_run(
                        unroll,
                        pack,
                        &info,
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                        cache,
                        ci,
                        co,
                        |i, o| {
                            crate::opt::fast_identity16(i, o, od);
                        },
                    );
                }
            }
        }
        let mut w_in = [0u16; MAX_CHANNELS];
        let mut w_out = [0u16; MAX_CHANNELS];
        let mut cache_in = scratch.cache_in;
        let mut cache_out = scratch.cache_out;
        let mut i_off = 0usize;
        let mut o_off = 0usize;
        for _ in 0..lines {
            let mut accum = i_off;
            let mut out_pos = o_off;
            for _ in 0..ppl {
                accum += unroll(&info, &mut w_in, &input[accum..], stride.bytes_per_plane_in);
                if cache && w_in[..MAX_CHANNELS] == cache_in[..MAX_CHANNELS] {
                    w_out[..MAX_CHANNELS].copy_from_slice(&cache_out[..MAX_CHANNELS]);
                } else {
                    if gamut {
                        if let Some(g) = &self.gamut_check {
                            let mut g_out = [0u16; MAX_CHANNELS];
                            g.eval16(&w_in, &mut g_out);
                            if g_out[0] > 0 {
                                w_out[..MAX_CHANNELS].copy_from_slice(&self.alarm_codes);
                            } else if let Some(l) = &self.lut {
                                l.eval16(&w_in, &mut w_out);
                            }
                        }
                    } else if let Some(l) = &self.lut {
                        l.eval16(&w_in, &mut w_out);
                    }
                    if cache {
                        cache_in[..MAX_CHANNELS].copy_from_slice(&w_in[..MAX_CHANNELS]);
                        cache_out[..MAX_CHANNELS].copy_from_slice(&w_out[..MAX_CHANNELS]);
                    }
                }
                out_pos += pack(
                    &info,
                    &w_out,
                    &mut output[out_pos..],
                    stride.bytes_per_plane_out,
                );
            }
            i_off += stride.bytes_per_line_in as usize;
            o_off += stride.bytes_per_line_out as usize;
        }
    }

    /// `FloatXFORM` — the 32-bit float eval loop (+ gamut)
    fn xform_f32(
        &self,
        input: &[u8],
        output: &mut [u8],
        ppl: u32,
        lines: u32,
        stride: &Stride,
        gamut: bool,
    ) {
        let info = PackInfo {
            input_format: self.input_format,
            output_format: self.output_format,
            stride: 0,
        };
        let (unroll, pack) = match self.fmt {
            Fmt::F32 { unroll, pack } => (unroll, pack),
            _ => return,
        };
        if !gamut && let Some(l) = self.lut.as_ref() {
            let direct_clut = match l.opt_data.as_ref() {
                Some(crate::opt::OptData::ClutOnly(c)) if c.params_f.is_none() => Some(&c.params16),
                None => l.single_float_u16_clut(),
                _ => None,
            };
            if let Some(p) = direct_clut
                && p.foreign.is_none()
                && std::ptr::fn_addr_eq(
                    unroll,
                    crate::pack::unroll_floats_to_float as crate::pack::UnpackF32Fn,
                )
                && std::ptr::fn_addr_eq(
                    pack,
                    crate::pack::pack_floats_from_float as crate::pack::PackF32Fn,
                )
            {
                use crate::intrp::{self as ip, InterpFn16, Interpolation};
                let Interpolation::Lerp16(kernel) = p.interpolation else {
                    unreachable!("u16 CLUT on float params");
                };
                macro_rules! tetra {
                    ($pixel:literal) => {{
                        #[cfg(target_arch = "x86_64")]
                        if let Some(token) = ip::x64v3_cached() {
                            return clutflt_tetra_loop_v3::<$pixel>(
                                token, p, input, output, ppl, lines, stride,
                            );
                        }
                        return packed_float_clut::<$pixel, $pixel, false>(
                            input,
                            output,
                            ppl,
                            lines,
                            stride,
                            |[r, g, b, _]| {
                                let [r, g, b] = ip::tetra3_interp16([r, g, b], p);
                                [r, g, b, 0]
                            },
                        );
                    }};
                }
                macro_rules! eval4 {
                    ($out:literal) => {{
                        #[cfg(target_arch = "x86_64")]
                        if let Some(token) = ip::x64v3_cached() {
                            return clutflt_eval4_loop_v3::<$out>(
                                token, p, input, output, ppl, lines, stride,
                            );
                        }
                        return packed_float_clut::<4, $out, true>(
                            input,
                            output,
                            ppl,
                            lines,
                            stride,
                            |values| {
                                let mut result = [0; 4];
                                ip::eval4_inputs(&values, &mut result[..$out], p);
                                result
                            },
                        );
                    }};
                }
                match (
                    self.input_format,
                    self.output_format,
                    p.n_inputs,
                    p.n_outputs,
                ) {
                    (src @ (RGB_FLT | RGBA_FLT), dst, 3, 3)
                        if src == dst
                            && std::ptr::fn_addr_eq(
                                kernel,
                                ip::tetrahedral_interp16 as InterpFn16,
                            ) =>
                    {
                        if src == RGB_FLT {
                            tetra!(3);
                        } else {
                            tetra!(4);
                        }
                    }
                    (CMYK_FLT, RGB_FLT, 4, 3)
                        if std::ptr::fn_addr_eq(kernel, ip::eval4_inputs as InterpFn16) =>
                    {
                        eval4!(3);
                    }
                    (CMYK_FLT, CMYK_FLT, 4, 4)
                        if std::ptr::fn_addr_eq(kernel, ip::eval4_inputs as InterpFn16) =>
                    {
                        eval4!(4);
                    }
                    _ => {}
                }
            }
            if let Some(crate::opt::OptData::ClutOnly(c)) = l.opt_data.as_ref() {
                if let Some(pf) = c.params_f.as_ref() {
                    use crate::intrp::{self as ip, InterpFnFloat};
                    let f = match pf.interpolation {
                        ip::Interpolation::LerpFloat(f) => f,
                        _ => unreachable!("clut_f32 on u16 params"),
                    };
                    macro_rules! run {
                        ($k:expr) => {
                            return xform_f32_run(
                                unroll,
                                pack,
                                &info,
                                input,
                                output,
                                ppl,
                                lines,
                                stride,
                                |i, o| $k(i, o, pf),
                            )
                        };
                    }
                    if std::ptr::fn_addr_eq(f, ip::eval4_inputs_float as InterpFnFloat) {
                        run!(ip::eval4_inputs_float)
                    } else if std::ptr::fn_addr_eq(f, ip::tetrahedral_interp_float as InterpFnFloat)
                    {
                        run!(ip::tetrahedral_interp_float)
                    } else if std::ptr::fn_addr_eq(f, ip::trilinear_interp_float as InterpFnFloat) {
                        run!(ip::trilinear_interp_float)
                    } else {
                        run!(f)
                    }
                } else {
                    // u16 CLUT — `EvaluateCLUTfloatIn16`: f32→u16
                    // convert, 16-bit kernel, convert back — fused
                    // into the loop, no per-pixel params rebuild.
                    let pf16 = &c.params16;
                    let n_in = pf16.n_inputs as usize;
                    let n_out = pf16.n_outputs as usize;
                    use crate::intrp::{self as ip, InterpFn16};
                    let f = match pf16.interpolation {
                        ip::Interpolation::Lerp16(f) => f,
                        _ => unreachable!("clut16 on float params"),
                    };
                    macro_rules! run16 {
                        ($k:expr) => {
                            return xform_f32_run(
                                unroll,
                                pack,
                                &info,
                                input,
                                output,
                                ppl,
                                lines,
                                stride,
                                |i, o| {
                                    let mut i16 = [0u16; MAX_CHANNELS];
                                    let mut o16 = [0u16; MAX_CHANNELS];
                                    crate::lut::from_float_to16(i, &mut i16, n_in);
                                    $k(&i16, &mut o16[..n_out], pf16);
                                    crate::lut::from_16_to_float(&o16, o, n_out);
                                },
                            )
                        };
                    }
                    if std::ptr::fn_addr_eq(f, ip::eval4_inputs as InterpFn16) {
                        run16!(ip::eval4_inputs)
                    } else if std::ptr::fn_addr_eq(f, ip::tetrahedral_interp16 as InterpFn16) {
                        run16!(ip::tetrahedral_interp16)
                    } else if std::ptr::fn_addr_eq(f, ip::trilinear_interp16 as InterpFn16) {
                        run16!(ip::trilinear_interp16)
                    } else {
                        run16!(f)
                    }
                }
            }
        }
        if !gamut
            && std::ptr::fn_addr_eq(
                unroll,
                crate::pack::unroll_floats_to_float as crate::pack::UnpackF32Fn,
            )
            && std::ptr::fn_addr_eq(
                pack,
                crate::pack::pack_floats_from_float as crate::pack::PackF32Fn,
            )
            && let Some(l) = self.lut.as_ref()
            && l.output_channels() == 3
            && l.input_channels() == crate::pack::t_channels(self.input_format)
            && l.uses_compact_float_eval()
        {
            if let Some(sampled) = &self.float_matrix_shaper {
                match (self.input_format, self.output_format) {
                    (RGB_FLT, RGB_FLT) => {
                        sampled.eval_rows::<3>(l, input, output, ppl, lines, stride);
                        return;
                    }
                    (RGBA_FLT, RGBA_FLT) => {
                        sampled.eval_rows::<4>(l, input, output, ppl, lines, stride);
                        return;
                    }
                    _ => {}
                }
            }
            match (self.input_format, self.output_format) {
                (RGB_FLT, RGB_FLT) => {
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
                    if crate::math_zen_simd::try_packed_float_matrix_shaper::<3>(
                        l, input, output, ppl, lines, stride,
                    ) || crate::math_zen_simd::try_packed_float_stage_chain(
                        l,
                        crate::math_zen_simd::FloatStageCluts {
                            #[cfg(target_arch = "x86_64")]
                            rgb: self.packed_rgb_clut.as_deref(),
                            #[cfg(target_arch = "x86_64")]
                            cmyk: None,
                            #[cfg(not(target_arch = "x86_64"))]
                            _marker: core::marker::PhantomData,
                        },
                        crate::math_zen_simd::FloatUnpack::Rgb3,
                        crate::math_zen_simd::FloatPack::Rgb3,
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                    ) {
                        return;
                    }
                    return packed_float_to_rgb::<3, 3>(
                        l,
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                        eval_compact_float,
                    );
                }
                (RGBA_FLT, RGBA_FLT) => {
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
                    if crate::math_zen_simd::try_packed_float_matrix_shaper::<4>(
                        l, input, output, ppl, lines, stride,
                    ) || crate::math_zen_simd::try_packed_float_stage_chain(
                        l,
                        crate::math_zen_simd::FloatStageCluts {
                            #[cfg(target_arch = "x86_64")]
                            rgb: self.packed_rgb_clut.as_deref(),
                            #[cfg(target_arch = "x86_64")]
                            cmyk: None,
                            #[cfg(not(target_arch = "x86_64"))]
                            _marker: core::marker::PhantomData,
                        },
                        crate::math_zen_simd::FloatUnpack::Rgba4,
                        crate::math_zen_simd::FloatPack::Rgba4,
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                    ) {
                        return;
                    }
                    return packed_float_to_rgb::<4, 4>(
                        l,
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                        eval_compact_float,
                    );
                }
                (CMYK_FLT, RGB_FLT) => {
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
                    if crate::math_zen_simd::try_packed_float_stage_chain(
                        l,
                        crate::math_zen_simd::FloatStageCluts {
                            #[cfg(target_arch = "x86_64")]
                            rgb: None,
                            #[cfg(target_arch = "x86_64")]
                            cmyk: self.packed_cmyk_clut.as_deref(),
                            #[cfg(not(target_arch = "x86_64"))]
                            _marker: core::marker::PhantomData,
                        },
                        crate::math_zen_simd::FloatUnpack::Cmyk4,
                        crate::math_zen_simd::FloatPack::Rgb3,
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                    ) {
                        return;
                    }
                    return packed_float_to_rgb::<4, 3>(
                        l,
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                        eval_compact_float,
                    );
                }
                (CMYK_FLT, RGBA_FLT) => {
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
                    #[allow(clippy::collapsible_match)]
                    if crate::math_zen_simd::try_packed_float_stage_chain(
                        l,
                        crate::math_zen_simd::FloatStageCluts {
                            #[cfg(target_arch = "x86_64")]
                            rgb: None,
                            #[cfg(target_arch = "x86_64")]
                            cmyk: self.packed_cmyk_clut.as_deref(),
                            #[cfg(not(target_arch = "x86_64"))]
                            _marker: core::marker::PhantomData,
                        },
                        crate::math_zen_simd::FloatUnpack::Cmyk4,
                        crate::math_zen_simd::FloatPack::Rgba4,
                        input,
                        output,
                        ppl,
                        lines,
                        stride,
                    ) {
                        return;
                    }
                }
                _ => {}
            }
        }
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
        if !gamut
            && self.float_matrix_shaper.is_none()
            && let Some(l) = self.lut.as_ref()
            && l.input_channels() == 3
            && (l.output_channels() == 3
                || (cfg!(all(target_arch = "aarch64", target_endian = "little"))
                    && matches!(
                        (l.output_channels(), self.output_format),
                        (4, CMYK16) | (1, GRAY16_FMT)
                    )))
            && l.uses_compact_float_eval()
        {
            use crate::math_zen_simd::{FloatPack, FloatUnpack};
            const LAB_DBL: u32 = crate::api::Format::LAB_DBL.code();
            const XYZ_DBL: u32 = crate::api::Format::XYZ_DBL.code();
            let cie_words = cfg!(all(target_arch = "aarch64", target_endian = "little"))
                && matches!(self.input_format, LAB_DBL | XYZ_DBL)
                && matches!(
                    (l.output_channels(), self.output_format),
                    (4, CMYK16) | (3, CMY16 | RGB16) | (1, GRAY16_FMT)
                );
            let unpack_kind = match self.input_format {
                LAB_DBL
                    if cie_words
                        && std::ptr::fn_addr_eq(
                            unroll,
                            crate::pack::unroll_lab_double_to_float as crate::pack::UnpackF32Fn,
                        ) =>
                {
                    Some(FloatUnpack::LabDouble)
                }
                XYZ_DBL
                    if cie_words
                        && std::ptr::fn_addr_eq(
                            unroll,
                            crate::pack::unroll_xyz_double_to_float as crate::pack::UnpackF32Fn,
                        ) =>
                {
                    Some(FloatUnpack::XyzDouble)
                }
                RGB_FLT
                    if std::ptr::fn_addr_eq(
                        unroll,
                        crate::pack::unroll_floats_to_float as crate::pack::UnpackF32Fn,
                    ) =>
                {
                    Some(FloatUnpack::Rgb3)
                }
                RGBA_FLT
                    if std::ptr::fn_addr_eq(
                        unroll,
                        crate::pack::unroll_floats_to_float as crate::pack::UnpackF32Fn,
                    ) =>
                {
                    Some(FloatUnpack::Rgba4)
                }
                LAB_FLT
                    if std::ptr::fn_addr_eq(
                        unroll,
                        crate::pack::unroll_lab_float_to_float as crate::pack::UnpackF32Fn,
                    ) =>
                {
                    Some(FloatUnpack::Lab3)
                }
                LABA_FLT
                    if std::ptr::fn_addr_eq(
                        unroll,
                        crate::pack::unroll_lab_float_to_float as crate::pack::UnpackF32Fn,
                    ) =>
                {
                    Some(FloatUnpack::Laba4)
                }
                XYZ_FLT
                    if std::ptr::fn_addr_eq(
                        unroll,
                        crate::pack::unroll_xyz_float_to_float as crate::pack::UnpackF32Fn,
                    ) =>
                {
                    Some(FloatUnpack::Xyz3)
                }
                XYZA_FLT
                    if std::ptr::fn_addr_eq(
                        unroll,
                        crate::pack::unroll_xyz_float_to_float as crate::pack::UnpackF32Fn,
                    ) =>
                {
                    Some(FloatUnpack::Xyza4)
                }
                _ => None,
            };
            let pack_kind = match self.output_format {
                CMYK16 | CMY16 | RGB16 | GRAY16_FMT
                    if cie_words
                        && std::ptr::fn_addr_eq(
                            pack,
                            crate::pack::pack_words_from_float as crate::pack::PackF32Fn,
                        ) =>
                {
                    Some(FloatPack::Words(l.output_channels() as usize))
                }
                RGB_FLT
                    if std::ptr::fn_addr_eq(
                        pack,
                        crate::pack::pack_floats_from_float as crate::pack::PackF32Fn,
                    ) =>
                {
                    Some(FloatPack::Rgb3)
                }
                RGBA_FLT
                    if std::ptr::fn_addr_eq(
                        pack,
                        crate::pack::pack_floats_from_float as crate::pack::PackF32Fn,
                    ) =>
                {
                    Some(FloatPack::Rgba4)
                }
                LAB_FLT
                    if std::ptr::fn_addr_eq(
                        pack,
                        crate::pack::pack_lab_float_from_float as crate::pack::PackF32Fn,
                    ) =>
                {
                    Some(FloatPack::Lab3)
                }
                LABA_FLT
                    if std::ptr::fn_addr_eq(
                        pack,
                        crate::pack::pack_lab_float_from_float as crate::pack::PackF32Fn,
                    ) =>
                {
                    Some(FloatPack::Laba4)
                }
                XYZ_FLT
                    if std::ptr::fn_addr_eq(
                        pack,
                        crate::pack::pack_xyz_float_from_float as crate::pack::PackF32Fn,
                    ) =>
                {
                    Some(FloatPack::Xyz3)
                }
                XYZA_FLT
                    if std::ptr::fn_addr_eq(
                        pack,
                        crate::pack::pack_xyz_float_from_float as crate::pack::PackF32Fn,
                    ) =>
                {
                    Some(FloatPack::Xyza4)
                }
                _ => None,
            };
            if let (Some(u), Some(p)) = (unpack_kind, pack_kind)
                && crate::math_zen_simd::try_packed_float_stage_chain(
                    l,
                    crate::math_zen_simd::FloatStageCluts::default(),
                    u,
                    p,
                    input,
                    output,
                    ppl,
                    lines,
                    stride,
                )
            {
                return;
            }
        }
        let mut f_in = [0f32; MAX_CHANNELS];
        let mut f_out = [0f32; MAX_CHANNELS];
        let mut i_off = 0usize;
        let mut o_off = 0usize;
        for _ in 0..lines {
            let mut accum = i_off;
            let mut out_pos = o_off;
            for _ in 0..ppl {
                accum += unroll(&info, &mut f_in, &input[accum..], stride.bytes_per_plane_in);
                if gamut {
                    if let Some(g) = &self.gamut_check {
                        let mut g_out = [0f32; 1];
                        g.eval_float(&f_in, &mut g_out);
                        if g_out[0] > 0.0 {
                            for c in 0..MAX_CHANNELS {
                                f_out[c] = self.alarm_codes[c] as f32 / 65535.0;
                            }
                        } else if let Some(l) = &self.lut {
                            l.eval_float(&f_in, &mut f_out);
                        }
                    }
                } else if let Some(l) = &self.lut {
                    l.eval_float(&f_in, &mut f_out);
                }
                out_pos += pack(
                    &info,
                    &f_out,
                    &mut output[out_pos..],
                    stride.bytes_per_plane_out,
                );
            }
            i_off += stride.bytes_per_line_in as usize;
            o_off += stride.bytes_per_line_out as usize;
        }
    }

    /// `cmsChangeBuffersFormat` — swap input/output formatters in place
    pub fn change_buffers_format(&mut self, input_format: u32, output_format: u32) -> bool {
        // C cmsxform.c:1477 — requires CAN_CHANGE_FORMATTER in the original
        // flags (auto-set at create only for >=2-byte inputs or 0/0 formats).
        if self.dw_flags & FLAGS_CAN_CHANGE_FORMATTER == 0 {
            crate::err::signal_error(
                self.ctx.as_ref(),
                crate::types::ERROR_NOT_SUITABLE,
                "cmsChangeBuffersFormat works only on transforms created originally with 16 bits of precision",
            );
            return false;
        }
        // C cmsxform.c:1482-1494 — always the 16-bit formatter table,
        // even for FLOAT-bit formats (UnrollFloatTo16/PackFloatFrom16
        // are only reachable this way); the xform worker is untouched.
        let dir_in = get_formatter_ctx(
            self.ctx.as_ref(),
            input_format,
            FormatterDir::Input,
            CMS_PACK_FLAGS_16BITS,
        );
        let dir_out = get_formatter_ctx(
            self.ctx.as_ref(),
            output_format,
            FormatterDir::Output,
            CMS_PACK_FLAGS_16BITS,
        );
        let fmt = match (dir_in, dir_out) {
            (Formatter::Unpack16(u), Formatter::Pack16(p)) => Fmt::F16 { unroll: u, pack: p },
            _ => {
                crate::err::signal_error(
                    self.ctx.as_ref(),
                    crate::types::ERROR_UNKNOWN_EXTENSION,
                    "Unsupported raster format",
                );
                return false;
            }
        };
        self.input_format = input_format;
        self.output_format = output_format;
        self.mat_shaper8 = None;
        self.packed_gray8 = None;
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            self.packed_rgb_clut = None;
            self.packed_cmyk_clut = None;
        }
        self.float_matrix_shaper = None;
        // C writes only the 16-bit FromInput/ToOutput slots — on a float
        // transform (FloatXFORM uses FromInputFloat) the swap is stored
        // but never read by the worker, so keep the F32 pair here.
        if !matches!(self.fmt, Fmt::F32 { .. }) {
            self.fmt = fmt;
        }
        true
    }
}

/// `cmsSetAdaptationState` — stored per-context; affects absolute-intent math.
/// C treats `d < 0` as a read (`cmsplugin.c`: `if (d >= 0) *ptr = d`).
pub fn set_adaptation_state(ctx: Option<&Context>, d: f64) -> f64 {
    let c = crate::context::or_global(ctx);
    if d >= 0.0 {
        f64::from_bits(
            c.adaptation_state
                .swap(d.to_bits(), std::sync::atomic::Ordering::Relaxed),
        )
    } else {
        get_adaptation_state(ctx)
    }
}

/// `cmsGetAdaptationState`
pub fn get_adaptation_state(ctx: Option<&Context>) -> f64 {
    f64::from_bits(
        crate::context::or_global(ctx)
            .adaptation_state
            .load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// `cmsSetAlarmCodes`/`cmsGetAlarmCodes` — per-context alarm values
pub fn set_alarm_codes(ctx: Option<&Context>, codes: &[u16; MAX_CHANNELS]) {
    *crate::context::or_global(ctx)
        .alarm_codes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = *codes;
}

/// `cmsGetAlarmCodes`
pub fn get_alarm_codes(ctx: Option<&Context>) -> [u16; MAX_CHANNELS] {
    *crate::context::or_global(ctx)
        .alarm_codes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `AllocEmptyTransform` — bind lut + formatters, pick the worker
fn alloc_empty_transform(
    ctx: Option<Context>,
    lut: Option<Pipeline>,
    intent: u32,
    input_format: u32,
    output_format: u32,
    dw_flags: u32,
) -> Option<Box<Transform>> {
    let mut flags = dw_flags;
    // transform-plugin hook — no plugin chunk yet, so stock only
    // C's `IsFloat` = `T_FLOAT(in) || T_FLOAT(out)` — bit 22 only (see
    // `change_buffers_format`); `t_bytes==0` wrongly routes BYTES_SH(0)
    // 16-bit formats (TYPE_RGB_565) to the float formatter path.
    let is_float =
        crate::pack::t_float(input_format) != 0 || crate::pack::t_float(output_format) != 0;
    let fmt: Fmt;
    let worker: Worker;
    if is_float {
        let dir_in = get_formatter_ctx(
            ctx.as_ref(),
            input_format,
            FormatterDir::Input,
            CMS_PACK_FLAGS_FLOAT,
        );
        let dir_out = get_formatter_ctx(
            ctx.as_ref(),
            output_format,
            FormatterDir::Output,
            CMS_PACK_FLAGS_FLOAT,
        );
        fmt = match (dir_in, dir_out) {
            (Formatter::UnpackF32(u), Formatter::PackF32(p)) => Fmt::F32 { unroll: u, pack: p },
            _ => {
                crate::err::signal_error(
                    ctx.as_ref(),
                    crate::types::ERROR_UNKNOWN_EXTENSION,
                    "Unsupported raster format",
                );
                return None;
            }
        };
        worker = if flags & FLAGS_NULLTRANSFORM != 0 {
            Worker::NullFloat
        } else {
            Worker::Float
        };
    } else {
        if input_format == 0 && output_format == 0 {
            fmt = Fmt::Noop;
            flags |= FLAGS_CAN_CHANGE_FORMATTER;
        } else {
            let dir_in = get_formatter_ctx(
                ctx.as_ref(),
                input_format,
                FormatterDir::Input,
                CMS_PACK_FLAGS_16BITS,
            );
            let dir_out = get_formatter_ctx(
                ctx.as_ref(),
                output_format,
                FormatterDir::Output,
                CMS_PACK_FLAGS_16BITS,
            );
            fmt = match (dir_in, dir_out) {
                (Formatter::Unpack16(u), Formatter::Pack16(p)) => Fmt::F16 { unroll: u, pack: p },
                _ => {
                    crate::err::signal_error(
                        ctx.as_ref(),
                        crate::types::ERROR_UNKNOWN_EXTENSION,
                        "Unsupported raster format",
                    );
                    return None;
                }
            };
            if crate::pack::t_bytes(input_format) == 0 || crate::pack::t_bytes(input_format) >= 2 {
                flags |= FLAGS_CAN_CHANGE_FORMATTER;
            }
        }
        worker = if flags & FLAGS_NULLTRANSFORM != 0 {
            Worker::Null
        } else if flags & FLAGS_NOCACHE != 0 {
            if flags & FLAGS_GAMUTCHECK != 0 {
                Worker::PrecalculatedGamutCheck
            } else {
                Worker::Precalculated
            }
        } else if flags & FLAGS_GAMUTCHECK != 0 {
            Worker::CachedGamutCheck
        } else {
            Worker::Cached
        };
    }
    // alpha-channel consistency
    if flags & FLAGS_COPY_ALPHA != 0
        && crate::pack::t_extra(input_format) != crate::pack::t_extra(output_format)
    {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_NOT_SUITABLE,
            "Mismatched alpha channels",
        );
        return None;
    }
    let mut t = Box::new(Transform {
        plan: TransformPlan {
            input_format,
            output_format,
            lut,
            gamut_check: None,
            alarm_codes: get_alarm_codes(ctx.as_ref()),
            ctx,
            stride: Stride::default(),
            fmt,
            worker,
            scratch_seed: TransformScratch {
                cache_in: [0; MAX_CHANNELS],
                cache_out: [0; MAX_CHANNELS],
            },
            entry_color_space: 0,
            exit_color_space: 0,
            rendering_intent: intent,
            dw_flags: flags,
            entry_white_point: CieXyz {
                X: 0.0,
                Y: 0.0,
                Z: 0.0,
            },
            exit_white_point: CieXyz {
                X: 0.0,
                Y: 0.0,
                Z: 0.0,
            },
            user_data: None,
            foreign: None,
            input_colorants: None,
            output_colorants: None,
            sequence: None,
            mat_shaper8: None,
            packed_gray8: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            packed_rgb_clut: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            packed_cmyk_clut: None,
            float_matrix_shaper: None,
        },
        scratch: TransformScratch {
            cache_in: [0; MAX_CHANNELS],
            cache_out: [0; MAX_CHANNELS],
        },
    });
    seed_cache(&mut t, flags);
    Some(t)
}

/// C's "init first value, which is zero (16 bits only)" — fill the pixel
/// cache with the transform of all-zero input (through the gamut check
/// when there is one). C does this as the last step of
/// `cmsCreateExtendedTransform` (cmsxform.c:1272), after the gamut-check
/// pipeline exists; `create_extended_transform` re-seeds once it attaches
/// one.
///
/// The result also becomes the plan's `scratch_seed`, so every fresh
/// scratch (`TransformPlan::scratch`, `apply_par` chunks, the `api::Plan`
/// facade) starts where C's transform starts. Without that, a run whose
/// first pixel was all zeros returned the zeroed `cache_out`.
fn seed_cache(t: &mut Transform, flags: u32) {
    if flags & FLAGS_NOCACHE == 0
        && let Some(l) = &mut t.plan.lut
    {
        let z_in = [0u16; MAX_CHANNELS];
        let mut z_out = [0u16; MAX_CHANNELS];
        match &mut t.plan.gamut_check {
            Some(g) => {
                let mut g_out = [0u16; MAX_CHANNELS];
                g.eval16(&z_in, &mut g_out);
                if g_out[0] > 0 {
                    z_out.copy_from_slice(&t.plan.alarm_codes);
                } else {
                    l.eval16(&z_in, &mut z_out);
                }
            }
            None => l.eval16(&z_in, &mut z_out),
        }
        t.scratch.cache_in = z_in;
        t.scratch.cache_out = z_out;
    }
    t.plan.scratch_seed = t.scratch.clone();
}

/// `cmsDetectRGBProfileGamma` — estimate display gamma from the TRCs.
/// C creates an sRGB→Lab transform and fits; we use the curve's own fit.
#[doc(hidden)]
pub fn dbg_detect_rgb_profile_gamma(icc: &mut IccProfile, threshold: f64) -> f64 {
    detect_rgb_profile_gamma(icc, threshold)
}
/// `cmsDetectRGBProfileGamma` — measure Y-curve gamma of an RGB profile.
fn detect_rgb_profile_gamma(icc: &mut IccProfile, threshold: f64) -> f64 {
    use crate::signatures::colorspace as cs;
    use crate::signatures::profileclass as pclass;
    if icc.color_space != cs::SigRgbData {
        return -1.0;
    }
    let cl = icc.device_class;
    if cl != pclass::SigInputClass
        && cl != pclass::SigDisplayClass
        && cl != pclass::SigOutputClass
        && cl != pclass::SigColorSpaceClass
    {
        return -1.0;
    }
    let Some(h_xyz) = crate::virt::create_xyz_profile(icc.ctx.clone()) else {
        return -1.0;
    };
    const TYPE_RGB_16: u32 = (4 << 16) | (3 << 3) | 2;
    const TYPE_XYZ_DBL: u32 = (1 << 22) | (crate::types::PT_XYZ << 16) | (3 << 3);
    let mut profs = [Box::new(icc.clone()), h_xyz];
    let mut bpc = [false, false];
    let Some(mut xf) = create_extended_transform(
        icc.ctx.clone(),
        &mut profs,
        &mut bpc,
        &[
            crate::types::INTENT_RELATIVE_COLORIMETRIC,
            crate::types::INTENT_RELATIVE_COLORIMETRIC,
        ],
        &[1.0, 1.0],
        None,
        0,
        TYPE_RGB_16,
        TYPE_XYZ_DBL,
        FLAGS_NOOPTIMIZE,
    ) else {
        return -1.0;
    };
    let mut rgb = [0u16; 256 * 3];
    for i in 0..256 {
        let v = crate::pack::f8to16(i as u8);
        rgb[i * 3] = v;
        rgb[i * 3 + 1] = v;
        rgb[i * 3 + 2] = v;
    }
    let mut xyz = [0f64; 256 * 3];
    xf.do_transform(
        bytemuck::cast_slice(&rgb),
        bytemuck::cast_slice_mut(&mut xyz),
        256,
    );
    let mut y_norm = [0f32; 256];
    for i in 0..256 {
        y_norm[i] = xyz[i * 3 + 1] as f32;
    }
    let Some(y_curve) = crate::gamma::build_tabulated_tone_curve_float(None, &y_norm) else {
        return -1.0;
    };
    crate::gamma::estimate_gamma(&y_curve, threshold)
}

/// `cmsCreateExtendedTransform` — link + colorspace checks + alloc
pub fn create_extended_transform(
    ctx: Option<Context>,
    profiles: &mut [Box<IccProfile>],
    bpc: &mut [bool],
    intents: &[u32],
    adaptation_states: &[f64],
    gamut_profile: Option<&mut IccProfile>,
    gamut_pcs_position: u32,
    input_format: u32,
    output_format: u32,
    dw_flags: u32,
) -> Option<Box<Transform>> {
    let profile_ctx = profiles.first().and_then(|p| p.ctx.as_ref());
    let ctx = ctx.or_else(|| {
        profile_ctx
            .filter(|c| crate::spec::enabled(Some(c)))
            .cloned()
    });
    let exact = crate::spec::enabled(ctx.as_ref());
    if profiles
        .iter()
        .any(|p| crate::spec::enabled(p.ctx.as_ref()) != exact)
        || gamut_profile
            .as_ref()
            .is_some_and(|p| crate::spec::enabled(p.ctx.as_ref()) != exact)
    {
        crate::spec::refuse("profile and transform behavior modes differ");
        return None;
    }
    let mut flags = dw_flags;
    // C checks `cmsFLAGS_NULLTRANSFORM` before validating the profile array —
    // a null transform needs no profiles at all.
    if flags & FLAGS_NULLTRANSFORM != 0 {
        return alloc_empty_transform(
            ctx,
            None,
            INTENT_PERCEPTUAL,
            input_format,
            output_format,
            flags,
        );
    }
    let n = profiles.len();
    if n == 0 || n > 255 {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_RANGE,
            "Wrong number of profiles",
        );
        return None;
    }
    let last_intent = *intents.last()?;
    let has_gamut = flags & FLAGS_GAMUTCHECK != 0 && gamut_profile.is_some();
    if !has_gamut {
        flags &= !FLAGS_GAMUTCHECK;
    }
    if flags & FLAGS_GAMUTCHECK != 0
        && (gamut_pcs_position == 0 || gamut_pcs_position as usize > n - 1)
    {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_RANGE,
            "Wrong gamut PCS position",
        );
        return None;
    }
    if crate::pack::t_float(input_format) != 0 || crate::pack::t_float(output_format) != 0 {
        flags |= FLAGS_NOCACHE;
    }
    let (entry, exit) = get_xform_color_spaces(profiles)?;
    if !is_proper_color_space(entry, input_format) {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_COLORSPACE_CHECK,
            "Wrong input color space",
        );
        return None;
    }
    if !is_proper_color_space(exit, output_format) {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_COLORSPACE_CHECK,
            "Wrong output color space",
        );
        return None;
    }
    // gamma-detect: low-gamma 16-bit RGB input disables optimizer
    if entry == crate::signatures::colorspace::SigRgbData
        && crate::pack::t_bytes(input_format) == 2
        && flags & FLAGS_NOOPTIMIZE == 0
    {
        let g = detect_rgb_profile_gamma(&mut profiles[0], 0.1);
        if g > 0.0 && g < 1.6 {
            flags |= FLAGS_NOOPTIMIZE;
        }
    }
    let mut lut = cnvrt::link_profiles(
        ctx.clone(),
        profiles,
        intents,
        bpc,
        adaptation_states,
        flags,
    )?;
    // channel-consistency check
    if crate::pcs::channels_of_color_space(entry) != lut.input_channels as i32
        || crate::pcs::channels_of_color_space(exit) != lut.output_channels as i32
    {
        crate::err::signal_error(
            ctx.as_ref(),
            crate::types::ERROR_NOT_SUITABLE,
            "Channel count doesn't match",
        );
        return None;
    }
    // `_cmsOptimizePipeline` runs unconditionally in C's `AllocEmptyTransform`:
    // `PreOptimize` strips identity/inverse pairs even under NOOPTIMIZE.
    if !exact {
        let mut infmt = input_format;
        let mut outfmt = output_format;
        crate::opt::optimize_pipeline(
            ctx.as_ref(),
            &mut lut,
            last_intent,
            &mut infmt,
            &mut outfmt,
            &mut flags,
        );
        // optimizer may rewrite the effective formats — keep ours in sync
        let _ = (infmt, outfmt);
        if !crate::cancel::proceed() {
            return None;
        }
    }
    let mut t = alloc_empty_transform(
        ctx,
        Some(lut),
        last_intent,
        input_format,
        output_format,
        flags,
    )?;
    t.entry_color_space = entry;
    t.exit_color_space = exit;
    t.rendering_intent = last_intent;
    // `_cmsCreateGamutCheckPipeline` — the proof chain → a 3→1 CLUT, built from
    // the profile array + the gamut (proofing) profile (cmsxform.c:1227).
    if flags & FLAGS_GAMUTCHECK != 0
        && let Some(gp) = gamut_profile
    {
        t.gamut_check = crate::sm::create_gamut_check_pipeline(
            t.ctx.as_ref(),
            profiles,
            bpc,
            intents,
            adaptation_states,
            gamut_pcs_position,
            gp,
        );
        if exact && t.gamut_check.is_none() {
            crate::spec::refuse("could not construct the SpecExact gamut check");
            return None;
        }
        // C seeds the cache after the gamut check exists.
        if t.gamut_check.is_some() {
            let f = t.dw_flags;
            seed_cache(&mut t, f);
        }
    }
    // white points (cmsxform.c:1220) — the raw `'wtpt'` tag via
    // `cmsReadTag`, NOT `_cmsReadMediaWhitePoint` (which swaps in D50 for
    // v2 display profiles); absent → D50. Only device links read these.
    let raw_wtpt = |icc: &mut IccProfile| match crate::profile::cms_read_tag(
        icc,
        crate::signatures::tag::SigMediaWhitePointTag,
    ) {
        Some(crate::tagtypes::TagObject::Xyz(x)) => Some(*x),
        _ => None,
    };
    let wp_in = raw_wtpt(&mut profiles[0]);
    let wp_out = raw_wtpt(&mut profiles[n - 1]);
    t.entry_white_point = set_white_point(wp_in.as_ref());
    t.exit_white_point = set_white_point(wp_out.as_ref());
    // Try to read input and output colorant table (cmsxform.c:1241-1264)
    if crate::profile::cms_is_tag(&profiles[0], crate::signatures::tag::SigColorantTableTag)
        && let Some(crate::tagtypes::TagObject::ColorantTable(list)) = crate::profile::cms_read_tag(
            profiles[0].as_mut(),
            crate::signatures::tag::SigColorantTableTag,
        )
    {
        t.input_colorants = crate::named::dup_named_color_list(list);
    }
    // Output is a little bit more complex.
    if profiles[n - 1].device_class == crate::signatures::profileclass::SigLinkClass {
        // This tag may exist only on devicelink profiles.
        if crate::profile::cms_is_tag(
            &profiles[n - 1],
            crate::signatures::tag::SigColorantTableOutTag,
        ) && let Some(crate::tagtypes::TagObject::ColorantTable(list)) =
            crate::profile::cms_read_tag(
                profiles[n - 1].as_mut(),
                crate::signatures::tag::SigColorantTableOutTag,
            )
        {
            t.output_colorants = crate::named::dup_named_color_list(list);
        }
    } else if crate::profile::cms_is_tag(
        &profiles[n - 1],
        crate::signatures::tag::SigColorantTableTag,
    ) && let Some(crate::tagtypes::TagObject::ColorantTable(list)) =
        crate::profile::cms_read_tag(
            profiles[n - 1].as_mut(),
            crate::signatures::tag::SigColorantTableTag,
        )
    {
        t.output_colorants = crate::named::dup_named_color_list(list);
    }
    // Store the sequence of profiles (cmsxform.c:1267)
    t.sequence = if exact || flags & crate::types::FLAGS_KEEP_SEQUENCE != 0 {
        crate::io1::compile_profile_sequence(profiles)
    } else {
        None
    };
    Some(t)
}

/// `cmsGetTransformInputColorants` — input colorant table (borrowed)
pub fn get_transform_input_colorants(xform: &Transform) -> Option<&crate::named::NamedColorList> {
    xform.input_colorants.as_ref()
}

/// `cmsGetTransformOutputColorants` — output colorant table (borrowed)
pub fn get_transform_output_colorants(xform: &Transform) -> Option<&crate::named::NamedColorList> {
    xform.output_colorants.as_ref()
}

/// `cmsGetNamedColorList` — the named-color list of a named-color transform.
/// Should be the first element in the LUT.
pub fn get_named_color_list(xform: &Transform) -> Option<&crate::named::NamedColorList> {
    let mpe = xform.lut.as_ref()?.elements.as_ref()?;
    if let crate::lut::StageData::NamedColor(list) = &mpe.data {
        Some(list)
    } else {
        None
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
#[test]
fn packed_mixed_depth_matches_the_same_plan_without_packing() {
    use crate::api::{Format, Intent, Plan, Profile};
    if crate::packed_rgb_clut::token().is_none() {
        return;
    }
    let cmyk = Profile::open_file(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lcms2cmyk.icc"),
    )
    .unwrap();
    let rgb = Profile::srgb();
    let keep_k = Intent::PreserveKOnlyPerceptual;
    let gray = Profile::gray();
    let tagged = Profile::open_file(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sRGBlcms2.icc"),
    )
    .unwrap();
    for (src, dst, fi, fo, intent) in [
        (
            &tagged,
            &rgb,
            Format::RGB_16,
            Format::RGB_8,
            Intent::RelativeColorimetric,
        ),
        (
            &tagged,
            &rgb,
            Format::RGB_16,
            Format::RGBA_8,
            Intent::RelativeColorimetric,
        ),
        (
            &cmyk,
            &gray,
            Format::CMYK_16,
            Format::GRAY_16,
            Intent::Perceptual,
        ),
        (
            &rgb,
            &cmyk,
            Format::RGB_8,
            Format::CMYK_16,
            Intent::Perceptual,
        ),
        (
            &rgb,
            &cmyk,
            Format::RGBA_8,
            Format::CMYK_16,
            Intent::Perceptual,
        ),
        (&cmyk, &cmyk, Format::CMYK_8, Format::CMYK_16, keep_k),
        (
            &cmyk,
            &rgb,
            Format::CMYK_16,
            Format::RGB_8,
            Intent::RelativeColorimetric,
        ),
        (
            &cmyk,
            &rgb,
            Format::CMYK_16,
            Format::RGBA_8,
            Intent::RelativeColorimetric,
        ),
    ] {
        for flags in [FLAGS_HIGHRESPRECALC, FLAGS_HIGHRESPRECALC | FLAGS_NOCACHE] {
            let mut plan = Plan::build(src, dst, fi, fo, intent, flags).unwrap();
            let mut input = vec![0; 513 * fi.pixel_size()];
            for (i, px) in input.chunks_exact_mut(fi.pixel_size()).enumerate() {
                for (ch, byte) in px.iter_mut().enumerate() {
                    *byte = (i / 2 * (2 * ch + 1)) as u8;
                }
            }
            let mut packed = vec![0xA5; 513 * fo.pixel_size()];
            let mut reference = packed.clone();
            let mut scratch = plan.scratch();
            for (src, dst) in input
                .chunks(7 * fi.pixel_size())
                .zip(packed.chunks_mut(7 * fo.pixel_size()))
            {
                plan.apply(&mut scratch, src, dst);
            }
            // Non-pixel-aligned row padding must be skipped on both sides.
            // Leave the alpha byte untouched when COPY_ALPHA is not requested.
            let strided = |plan: &Plan| {
                let row = 11 * fo.pixel_size() + 3;
                let mut output = vec![0xA5; 5 * row];
                plan.apply_strided(
                    &mut plan.scratch(),
                    &input,
                    11 * fi.pixel_size() + 1,
                    &mut output,
                    row,
                    11,
                    5,
                );
                output
            };
            let packed_rows = strided(&plan);
            let active = plan.inner.packed_rgb_clut.take().is_some()
                || plan.inner.packed_cmyk_clut.take().is_some();
            assert!(active, "no packed CLUT for {fi:?} -> {fo:?}");
            plan.transform(&input, &mut reference);
            assert_eq!(packed, reference, "{fi:?} -> {fo:?}, flags {flags:#x}");
            assert_eq!(packed_rows, strided(&plan), "{fi:?} -> {fo:?} strided");
        }
    }
}
