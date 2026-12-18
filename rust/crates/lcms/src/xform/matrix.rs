//! Fold channel order, the byte input curves and the 1.14 matrix into
//! three columns. A leading alpha changes the address, never the math.
use super::Rows;
use super::layout::{Layout, Order, Shape, Triplet, three_kernel};
use crate::opt::MatShaper8Data;

type Columns = [[[i32; 4]; 256]; 3];

pub(super) struct Matrix8 {
    columns: Box<Columns>,
    bytes: Box<[u8]>,
    from: Order,
    to: Order,
    extra: bool,
    shape: Triplet,
    channels: [usize; 3],
}

impl Matrix8 {
    pub fn prepare(p: &MatShaper8Data, src: Layout, dst: Layout) -> Option<Self> {
        if !src.is_rgb8()
            || dst.format.color_space() != Some(crate::api::ColorSpace::Rgb)
            || p.shaper2.len() != 3 * 16385
        {
            return None;
        }
        let Shape::Three(shape) = dst.shape else {
            return None;
        };
        let mut columns = bytemuck::try_zeroed_box::<Columns>().ok()?;
        let outputs = dst.order.reorder([0, 1, 2]);
        for (table, ch) in columns.iter_mut().zip(src.order.reorder([0, 1, 2])) {
            for (code, cell) in table.iter_mut().enumerate() {
                for (lane, out) in cell[..3].iter_mut().zip(outputs) {
                    *lane = p.shaper1[ch][code].wrapping_mul(p.mat[out][ch]);
                }
            }
        }
        // Add the signed 1.14 offset and rounding bias once, in output order.
        for cell in &mut columns[0] {
            for (lane, out) in outputs.into_iter().enumerate() {
                cell[lane] = cell[lane].wrapping_add(p.off[out]).wrapping_add(0x2000);
            }
        }
        let (tables, _) = p.shaper2.as_chunks::<16385>();
        let shared = tables[0] == tables[1] && tables[1] == tables[2];
        let channels = if shared {
            // Keep a shared output TRC hot without duplicating the LUT.
            [0; 3]
        } else {
            outputs
        };
        let bytes = if matches!(shape, Triplet::Bytes | Triplet::BytesExtra) {
            // Byte shapers hold a replicated byte. Extend the last entry so a
            // saturating SIMD narrow gives a valid index even outside gamut.
            let count = if shared { 1 } else { 3 };
            let mut curves = bytemuck::try_zeroed_vec::<u8>(65536 * count).ok()?;
            let (channels, _) = curves.as_chunks_mut::<65536>();
            for (dst, src) in channels.iter_mut().zip(tables) {
                for (d, &s) in dst.iter_mut().zip(src) {
                    *d = s as u8;
                }
                dst[16385..].fill(src[16384] as u8);
            }
            curves.into_boxed_slice()
        } else {
            Box::default()
        };
        Some(Self {
            channels,
            columns,
            shape,
            bytes,
            from: src.order,
            to: dst.order,
            extra: src.format.extra_channels() != 0,
        })
    }

    pub fn apply(&self, data: &MatShaper8Data, rows: Rows<'_>) {
        archmage::attuned!(run(self, rows, data));
    }
}

#[archmage::attune(_v3_t, _neon_t, _wasm128_t, _scalar_t)]
fn run(token: Token, p: &Matrix8, rows: Rows<'_>, data: &MatShaper8Data) {
    let f: fn(Token, &Matrix8, Rows<'_>, &MatShaper8Data) = if !p.extra {
        three_kernel!(p.shape, kernel, _, 3)
    } else {
        three_kernel!(p.shape, kernel, _, 4)
    };
    f(token, p, rows, data);
}

#[inline(always)]
fn kernel<
    T: magetypes::simd::backends::I32x4Backend + magetypes::simd::backends::U16x8Backend,
    const IN: usize,
    const N: usize,
    const OUT: usize,
>(
    token: T,
    p: &Matrix8,
    mut rows: Rows<'_>,
    data: &MatShaper8Data,
) {
    use magetypes::simd::generic::i32x4;
    let [r, g, b] = p.columns.as_ref();
    let linear = |s: &[u8; IN]| {
        let [x, y, z] = p.from.read::<u8, IN, 3>(s);
        let red = i32x4::load_t(token, &r[x as usize]);
        let green = i32x4::load_t(token, &g[y as usize]);
        let blue = i32x4::load_t(token, &b[z as usize]);
        (red + green + blue).shr_arithmetic::<14>()
    };
    if OUT > 4 {
        let (tables, _) = data.shaper2.as_chunks::<16385>();
        let [sr, sg, sb] = p.channels.map(|ch| &tables[ch]);
        let zero = i32x4::splat_t(token, 0);
        let max = i32x4::splat_t(token, 16384);
        rows.pixels::<IN, OUT>(|s, d| {
            let [a, b, c, _] = linear(s).max(zero).min(max).to_array();
            p.to.write::<N, OUT>(d, [sr[a as usize], sg[b as usize], sb[c as usize], 0]);
        });
        return;
    }
    let (tables, _) = p.bytes.as_chunks::<65536>();
    let [sr, sg, sb] = p.channels.map(|ch| &tables[ch]);
    let indices = |s: &[u8; IN]| {
        let v = linear(s);
        let [a, b, c, _, ..] = v.narrow_saturating_u16(v).to_array();
        [a, b, c]
    };
    let write = |d: &mut [u8; OUT], [a, b, c]: [u16; 3]| {
        p.to.write_bytes::<N, OUT>(d, [sr[a as usize], sg[b as usize], sb[c as usize], 0]);
    };
    // Keep several independent column loads in flight before issuing
    // the dependent shaper lookups. A row may end at any pixel.
    const BLOCK: usize = 8;
    rows.for_each_row::<IN, OUT>(|src, dst| {
        let (blocks, tail) = src.as_chunks::<BLOCK>();
        let (output, rest) = dst.as_chunks_mut::<BLOCK>();
        for (pixels, result) in blocks.iter().zip(output) {
            let codes: [_; BLOCK] = std::array::from_fn(|i| indices(&pixels[i]));
            for (out, c) in result.iter_mut().zip(codes) {
                write(out, c);
            }
        }
        for (pixel, out) in tail.iter().zip(rest) {
            write(out, indices(pixel));
        }
    });
}
