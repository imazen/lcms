//! Fused stock per-component curves. Borrow the full-width tables in the
//! pipeline. Even for 16-bit inputs we never copy the 65,536-entry curves.
use super::Rows;
use super::layout::{Layout, Order, Shape, Triplet, three_kernel};
use crate::opt::Curves16Data;

type Run = fn(&Curves16Data, Order, Order, Rows<'_>);

pub(super) struct Curves {
    from: Order,
    to: Order,
    run: Run,
}

impl Curves {
    pub fn prepare(data: &Curves16Data, src: Layout, dst: Layout) -> Option<Self> {
        let n = src.format.channels();
        let size = if src.format.bytes_per_channel() == 1 {
            256
        } else {
            65536
        };
        if n != dst.format.channels()
            || data.curves.len() != n
            || data.curves.iter().any(|t| t.len() != size)
        {
            return None;
        }
        // Gray and CMYK have no extra sample in the supported layouts.
        macro_rules! plain {
            ($ty:ty, $entries:literal, $n:literal) => {
                if dst.format.bytes_per_channel() == 1 {
                    apply::<$ty, $entries, { $n * size_of::<$ty>() }, $n, $n>
                } else {
                    apply::<$ty, $entries, { $n * size_of::<$ty>() }, $n, { 2 * $n }>
                }
            };
        }
        let run: Run = match src.shape {
            Shape::Three(input) => {
                let Shape::Three(output) = dst.shape else {
                    return None;
                };
                match input {
                    Triplet::Bytes => three_kernel!(output, apply, u8, 256, 3),
                    Triplet::BytesExtra => three_kernel!(output, apply, u8, 256, 4),
                    Triplet::Words => three_kernel!(output, apply, u16, 65536, 6),
                    Triplet::WordsExtra => three_kernel!(output, apply, u16, 65536, 8),
                }
            }
            Shape::Four8 => plain!(u8, 256, 4),
            Shape::Four16 => plain!(u16, 65536, 4),
            Shape::Gray16 => plain!(u16, 65536, 1),
            Shape::Gray8 => return None,
        };
        Some(Self {
            from: src.order,
            to: dst.order,
            run,
        })
    }

    pub fn apply(&self, data: &Curves16Data, rows: Rows<'_>) {
        (self.run)(data, self.from, self.to, rows);
    }
}

fn apply<
    T: bytemuck::Pod + Into<usize>,
    const LEN: usize,
    const IN: usize,
    const N: usize,
    const OUT: usize,
>(
    data: &Curves16Data,
    from: Order,
    to: Order,
    mut rows: Rows<'_>,
) {
    let curves: [&[u16; LEN]; N] =
        std::array::from_fn(|i| data.curves[i].as_slice().try_into().unwrap());
    let tables = from.reorder(curves);
    let swap = from.reverse ^ to.reverse;
    rows.pixels::<IN, OUT>(
        #[inline(always)]
        |input, output| {
            let codes = from.read::<T, IN, N>(input);
            let mut words = [0; 4];
            for ch in 0..N {
                words[ch] = tables[ch][codes[ch].into()];
            }
            if N == 3 && swap {
                words.swap(0, 2)
            }
            to.write::<N, OUT>(output, words);
        },
    );
}
