//! Fold channel order, the byte input curves and the 1.14 matrix into
//! three columns. A leading alpha changes the address, never the math.
use super::Rows;
use super::layout::{Layout, Order, Shape, Triplet, three_kernel};
use crate::opt::MatShaper8Data;

type Columns = [[[i32; 4]; 256]; 3];
type Shaper = [u16; 16385];

pub(super) struct Matrix8 {
    columns: Box<Columns>,
    offset: [i32; 3],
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
        let (tables, _) = p.shaper2.as_chunks::<16385>();
        let channels = if tables[0] == tables[1] && tables[1] == tables[2] {
            // Keep a shared output TRC hot without duplicating the LUT.
            [0; 3]
        } else {
            outputs
        };
        Some(Self {
            channels,
            columns,
            shape,
            offset: dst.order.reorder(p.off.map(|o| o.wrapping_add(0x2000))),
            from: src.order,
            to: dst.order,
            extra: src.format.extra_channels() != 0,
        })
    }

    pub fn apply(&self, p: &MatShaper8Data, rows: Rows<'_>) {
        let (words, _) = p.shaper2.as_chunks::<16385>();
        let curves = self.channels.map(|ch| &words[ch]);
        archmage::attuned!(run(self, rows, curves));
    }
}

#[archmage::attune(_v3_t, _neon_t, _wasm128_t, _scalar_t)]
fn run(token: Token, p: &Matrix8, rows: Rows<'_>, curves: [&Shaper; 3]) {
    let f: fn(Token, &Matrix8, Rows<'_>, [&Shaper; 3]) = if !p.extra {
        three_kernel!(p.shape, kernel, _, 3)
    } else {
        three_kernel!(p.shape, kernel, _, 4)
    };
    f(token, p, rows, curves);
}

#[inline(always)]
fn kernel<
    T: magetypes::simd::backends::I32x4Backend,
    const IN: usize,
    const N: usize,
    const OUT: usize,
>(
    token: T,
    p: &Matrix8,
    mut rows: Rows<'_>,
    curves: [&Shaper; 3],
) {
    use magetypes::simd::generic::i32x4;
    let [r, g, b] = p.columns.as_ref();
    let [sr, sg, sb] = curves;
    let [ro, go, bo] = p.offset;
    let offset = i32x4::from_array_t(token, [ro, go, bo, 0]);
    let zero = i32x4::splat_t(token, 0);
    let max = i32x4::splat_t(token, 16384);
    rows.pixels::<IN, OUT>(
        #[inline(always)]
        |s, d| {
            let [x, y, z] = p.from.read::<u8, IN, 3>(s);
            let red = i32x4::load_t(token, &r[x as usize]);
            let green = i32x4::load_t(token, &g[y as usize]);
            let blue = i32x4::load_t(token, &b[z as usize]);
            let [a, b, c, _] = (red + green + blue + offset)
                .shr_arithmetic::<14>()
                .max(zero)
                .min(max)
                .to_array();
            let words = [sr[a as usize], sg[b as usize], sb[c as usize], 0];
            if OUT <= 4 {
                // FillSecondShaper replicates the quantized byte in both halves.
                p.to.write_bytes::<N, OUT>(d, words.map(|w| w as u8));
            } else {
                p.to.write::<N, OUT>(d, words);
            }
        },
    );
}
