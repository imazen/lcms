//! Optional packed RGB16 path. Keep the linked matrix in f64 and spend
//! samples on the one-dimensional curves instead of a 3D color grid.
use super::Rows;
use super::layout::{Layout, Shape, Triplet};
use crate::api::{ColorSpace, flags};
use crate::float_lut::{BoundedMatrix, curves_identical};
use crate::gamma::ToneCurve;
use crate::lut::Pipeline;
use crate::types::CpowExt;

// 256 linear pieces per octave. With |row| <= 8, input in [0, 1] and
// |offset| <= 2, 64 consecutive exponents cover [2^-60, 16). Even for
// gamma 3 the first positive sample rounds to black in a 16-bit word.
const SHIFT: u32 = 15;
const SIZE: usize = 64 << (23 - SHIFT);
const BLACK: f32 = f32::from_bits((127 - 60) << 23);
type Segment = [f32; 2];

pub(super) struct Matrix16 {
    decode: Box<[f64]>,
    encode: Box<[Segment]>,
    columns: [[f64; 4]; 3],
    offset: [f64; 4],
    src: Layout,
    dst: Layout,
}

fn channels(curves: &[ToneCurve; 3]) -> &[ToneCurve] {
    if curves_identical(&curves[0], &curves[1]) && curves_identical(&curves[0], &curves[2]) {
        &curves[..1]
    } else {
        curves
    }
}

fn output_table(curve: &ToneCurve, table: &mut [Segment; SIZE]) -> Option<()> {
    let segment = curve.stock_parametric_segment()?;
    let [gamma, a, b, c, d, ..] = segment.params;
    if !(1.0..=3.0).contains(&gamma) {
        return None;
    }
    let join = match segment.r#type {
        -1 => None,
        -4 if (0.5..=2.0).contains(&a)
            && (0.0..=0.5).contains(&b)
            && (1.0 / 32.0..=4.0).contains(&c)
            && (0.0..=0.25).contains(&d) =>
        {
            Some((a * d + b).cpow(gamma))
        }
        _ => return None,
    };
    let mut x = BLACK;
    let mut y = curve.eval_float(x);
    for i in 0..SIZE {
        if i % 1024 == 0 && !crate::cancel::proceed() {
            return None;
        }
        let next = f32::from_bits(x.to_bits() + (1 << SHIFT));
        let end = curve.eval_float(next);
        if !end.is_finite() {
            return None;
        }
        // Include the word conversion and half-code rounding bias in
        // the line, so a single multiply-add precedes the saturating cast.
        let slope = (end - y) * 65535.0 / (next - x);
        let intercept = y * 65535.0 + 0.5 - slope * x;
        table[index(x)] = [slope, intercept];
        x = next;
        y = end;
    }
    if let Some(cut) = join {
        // A parametric curve can have a jump at its linear/power join.
        // Check both limits of the piece that would straddle the jump.
        let [slope, intercept] = table[index((cut as f32).max(BLACK))];
        let value = f64::from(slope) * cut + f64::from(intercept) - 0.5;
        if [cut / c, d]
            .iter()
            .any(|&v| (value - v * 65535.0).abs() > 0.9)
        {
            return None;
        }
    }
    Some(())
}

#[inline(always)]
fn index(x: f32) -> usize {
    // Upper mantissa bits select the interval within an octave. Taking
    // the low six exponent bits wraps the 64 octaves into one dense table.
    (x.to_bits() >> SHIFT) as usize & (SIZE - 1)
}

impl Matrix16 {
    pub fn prepare(lut: &Pipeline, input: u32, output: u32, bits: u32) -> Option<Box<Self>> {
        let allowed = flags::NO_CACHE
            | flags::BLACK_POINT_COMPENSATION
            | flags::COPY_ALPHA
            | flags::HIGH_RES_PRECALC;
        if bits & !allowed != 0 {
            return None;
        }
        let src = Layout::new(input)?;
        let dst = Layout::new(output)?;
        for layout in [src, dst] {
            if layout.format.color_space() != Some(ColorSpace::Rgb)
                || !matches!(
                    layout.shape,
                    Shape::Three(Triplet::Words | Triplet::WordsExtra)
                )
            {
                return None;
            }
        }
        let (first, matrix, last) = lut.float_matrix_shaper()?;
        let matrix = BoundedMatrix::new(matrix)?;
        let mut columns = [[0.0; 4]; 3];
        let mut bias = [0.0; 4];
        if let Some(offset) = matrix.offset {
            bias[..3].copy_from_slice(&offset);
        }
        for (i, col) in columns.iter_mut().enumerate() {
            col[..3].copy_from_slice(&dst.order.reorder(matrix.rows.map(|row| row[i])));
        }
        if first.iter().any(|c| {
            !c.is_stock_table()
                && !matches!(c.stock_parametric_segment().map(|s| s.r#type), Some(1 | 4))
        }) {
            return None;
        }
        let last = channels(last);
        let mut encode = bytemuck::try_zeroed_vec::<Segment>(SIZE * last.len()).ok()?;
        for (table, curve) in encode.as_chunks_mut::<SIZE>().0.iter_mut().zip(last) {
            output_table(curve, table)?;
        }
        let first = channels(first);
        // Match the input rounding of lut_eval16. Widen each decoded
        // value once so the hot loop can load doubles directly.
        let mut decode = bytemuck::try_zeroed_vec::<f64>(65536 * first.len()).ok()?;
        for (table, curve) in decode.as_chunks_mut::<65536>().0.iter_mut().zip(first) {
            for (i, s) in table.iter_mut().enumerate() {
                if i % 1024 == 0 && !crate::cancel::proceed() {
                    return None;
                }
                *s = f64::from(curve.eval_float(i as f32 / 65535.0));
                if !(0.0..=1.0).contains(s) {
                    return None;
                }
            }
        }
        Some(Box::new(Self {
            decode: decode.into_boxed_slice(),
            encode: encode.into_boxed_slice(),
            columns,
            offset: dst.order.reorder(bias),
            src,
            dst,
        }))
    }

    pub fn apply(&self, rows: Rows<'_>) {
        let run: fn(&Matrix16, Rows<'_>) = match (
            self.src.format.extra_channels(),
            self.dst.format.extra_channels(),
        ) {
            (0, 0) => dispatch::<6, 6>,
            (0, _) => dispatch::<6, 8>,
            (_, 0) => dispatch::<8, 6>,
            _ => dispatch::<8, 8>,
        };
        run(self, rows);
    }
}

#[cfg(target_arch = "aarch64")]
#[multiversion::multiversion(targets("aarch64+neon"))]
fn dispatch<const IN: usize, const OUT: usize>(p: &Matrix16, rows: Rows<'_>) {
    let [red, green, blue] = p.columns;
    let offset = p.offset;
    apply::<IN, OUT>(p, rows, move |r, g, b| {
        std::array::from_fn(|i| blue[i].mul_add(b, green[i].mul_add(g, red[i] * r)) + offset[i])
    });
}

#[cfg(not(target_arch = "aarch64"))]
fn dispatch<const IN: usize, const OUT: usize>(p: &Matrix16, rows: Rows<'_>) {
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = crate::intrp::x64v3_cached() {
        return kernel_v3_t::<IN, OUT>(token, p, rows);
    }
    archmage::attuned!(kernel::<IN, OUT>(p, rows), [_wasm128, _scalar]);
}

fn tables<T, const N: usize>(data: &[T]) -> [&[T; N]; 3] {
    let (t, _) = data.as_chunks::<N>();
    if t.len() == 1 {
        [&t[0]; 3]
    } else {
        [&t[0], &t[1], &t[2]]
    }
}

#[cfg(not(target_arch = "aarch64"))]
#[archmage::attune(_v3_t, _wasm128_t, _scalar_t)]
fn kernel<const IN: usize, const OUT: usize>(token: Token, p: &Matrix16, rows: Rows<'_>) {
    use magetypes::simd::generic::f64x4;
    let [cr, cg, cb] = p.columns.map(|col| f64x4::from_array_t(token, col));
    let bias = f64x4::from_array_t(token, p.offset);
    apply::<IN, OUT>(p, rows, |r, g, b| {
        let r = f64x4::splat_t(token, r);
        let g = f64x4::splat_t(token, g);
        let b = f64x4::splat_t(token, b);
        (cb.mul_add_relaxed(b, cg.mul_add_relaxed(g, cr * r)) + bias).to_array()
    });
}

#[inline(always)]
fn apply<const IN: usize, const OUT: usize>(
    p: &Matrix16,
    mut rows: Rows<'_>,
    matrix: impl Fn(f64, f64, f64) -> [f64; 4],
) {
    let [r, g, b] = tables::<_, 65536>(&p.decode);
    let [red, green, blue] = p.dst.order.reorder(tables::<_, SIZE>(&p.encode));
    let encode = |x: f64, t: &[Segment; SIZE]| {
        let x = (x as f32).max(BLACK);
        let [slope, bias] = t[index(x)];
        x.mul_add(slope, bias) as u16
    };

    let eval = |s: &[u8; IN]| {
        let [x, y, z] = p.src.order.reorder(p.src.order.read::<u16, IN, 3>(s));
        matrix(r[x as usize], g[y as usize], b[z as usize])
    };
    let write = |d: &mut [u8; OUT], [x, y, z, _]: [f64; 4]| {
        p.dst
            .order
            .write::<3, OUT>(d, [encode(x, red), encode(y, green), encode(z, blue), 0]);
    };
    rows.batches::<4, IN, OUT, _>(eval, write);
    if let Some(scratch) = rows.cache
        && rows.width > 0
        && rows.lines > 0
    {
        let i = (rows.lines - 1) * rows.stride.bytes_per_line_in as usize + (rows.width - 1) * IN;
        let o = (rows.lines - 1) * rows.stride.bytes_per_line_out as usize + (rows.width - 1) * OUT;
        let x = p
            .src
            .order
            .read::<u16, IN, 3>(rows.input[i..i + IN].try_into().unwrap());
        let y = p
            .dst
            .order
            .read::<u16, OUT, 3>(rows.output[o..o + OUT].try_into().unwrap());
        scratch.cache_in[..3].copy_from_slice(&p.src.order.reorder(x));
        scratch.cache_out[..3].copy_from_slice(&p.dst.order.reorder(y));
        scratch.cache_in[3..].fill(0);
        scratch.cache_out[3..].fill(0);
    }
}
