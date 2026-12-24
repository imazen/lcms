//! Select a fused row function once on the frozen plan. Only the dimensions
//! of the pixel and CLUT specialize the loops, not the profile or channel order.
use super::Rows;
use super::layout::{Layout, Order, Shape, Triplet, output_kernel};
use crate::opt::OptData;
use crate::packed_rgb_clut::{PackedCmykClut, PackedRgbClut, PackedToken};
use magetypes::simd::generic::i32x4;

#[cfg(target_arch = "x86_64")]
use self::{four_v3_t as four, three_v3_t as three};
#[cfg(target_arch = "aarch64")]
use crate::packed_rgb_clut::PackedToken as Token;

type Run<C> = fn(PackedToken, &C, Rows<'_>, Order, Order);
enum Kernel {
    Three(PackedRgbClut, Run<PackedRgbClut>),
    Four(PackedCmykClut, Run<PackedCmykClut>),
}

pub(super) struct Clut {
    kernel: Kernel,
    token: PackedToken,
    from: Order,
    to: Order,
}

impl Clut {
    pub fn prepare(opt: &mut OptData, src: Layout, dst: Layout) -> Option<Self> {
        let token = crate::packed_rgb_clut::token()?;
        let channels = dst.format.channels() as u32;
        let bytes = src.format.bytes_per_channel() == 1;
        let kernel = match src.shape {
            Shape::Gray8 | Shape::Gray16 => return None,
            Shape::Four8 | Shape::Four16 => {
                let OptData::ClutOnly(c) = opt else {
                    return None;
                };
                if c.params16.n_outputs != channels {
                    return None;
                }
                let mut table = PackedCmykClut::direct(c, bytes)?;
                if dst.order.reverse {
                    table.reverse_output();
                }
                let run: Run<PackedCmykClut> = if bytes {
                    output_kernel!(dst.shape, four, 4)
                } else {
                    output_kernel!(dst.shape, four, 8)
                };
                Kernel::Four(table, run)
            }
            Shape::Three(shape) => {
                let mut table = match opt {
                    OptData::ClutOnly(c) if c.params16.n_outputs == channels => {
                        PackedRgbClut::direct(c, bytes)?
                    }
                    OptData::Prelin8(p) if bytes && p.clut.n_outputs == channels => {
                        PackedRgbClut::prelinearized(p)?
                    }
                    _ => return None,
                };
                if src.order.reverse {
                    table.reverse_input();
                }
                if dst.order.reverse {
                    table.reverse_output();
                }
                let run: Run<PackedRgbClut> = match shape {
                    Triplet::Bytes => output_kernel!(dst.shape, three, 3),
                    Triplet::BytesExtra => output_kernel!(dst.shape, three, 4),
                    Triplet::Words => output_kernel!(dst.shape, three, 6),
                    Triplet::WordsExtra => output_kernel!(dst.shape, three, 8),
                };
                Kernel::Three(table, run)
            }
        };
        Some(Self {
            kernel,
            token,
            from: src.order,
            to: dst.order,
        })
    }

    pub fn apply(&self, rows: Rows<'_>) {
        match &self.kernel {
            Kernel::Three(clut, run) => run(self.token, clut, rows, self.from, self.to),
            Kernel::Four(clut, run) => run(self.token, clut, rows, self.from, self.to),
        }
    }
}

#[cfg_attr(
    target_arch = "aarch64",
    multiversion::multiversion(targets("aarch64+neon"))
)]
#[cfg_attr(target_arch = "x86_64", archmage::attune(_v3_t))]
fn three<const IN: usize, const N: usize, const OUT: usize>(
    token: Token,
    clut: &PackedRgbClut,
    rows: Rows<'_>,
    from: Order,
    to: Order,
) {
    let tab = clut.table();
    // Check the length once so LLVM can hoist table bounds checks out of the loop.
    let mask = tab.len().checked_sub(1).unwrap();
    debug_assert!(tab.len().is_power_of_two());
    if IN <= 4 {
        process::<u8, IN, 3, N, OUT>(
            token,
            rows,
            from,
            to,
            #[inline(always)]
            |rgb| clut.eval8_vec(token, tab, mask, rgb),
        );
    } else {
        process::<u16, IN, 3, N, OUT>(
            token,
            rows,
            from,
            to,
            #[inline(always)]
            |rgb| clut.eval16_vec(token, tab, mask, rgb),
        );
    }
}

#[cfg_attr(
    target_arch = "aarch64",
    multiversion::multiversion(targets("aarch64+neon"))
)]
#[cfg_attr(target_arch = "x86_64", archmage::attune(_v3_t))]
fn four<const IN: usize, const N: usize, const OUT: usize>(
    token: Token,
    clut: &PackedCmykClut,
    rows: Rows<'_>,
    from: Order,
    to: Order,
) {
    let (tab, padded) = clut.table_and_padded();
    debug_assert!(padded.is_power_of_two() && tab.len() > padded);
    let tab0 = &tab[..padded];
    let tab1 = &tab[1..=padded];
    let mask = padded.checked_sub(1).unwrap();
    if IN <= 4 {
        process::<u8, IN, 4, N, OUT>(
            token,
            rows,
            from,
            to,
            #[inline(always)]
            |cmyk| clut.eval8_vec(token, tab0, tab1, mask, cmyk),
        );
    } else {
        process::<u16, IN, 4, N, OUT>(
            token,
            rows,
            from,
            to,
            #[inline(always)]
            |cmyk| clut.eval16_vec(token, tab0, tab1, mask, cmyk),
        );
    }
}

// The interpolators receive native codes. Only cache entries use the
// expanded u16 representation shared with the generic transform.
trait Sample: bytemuck::Pod + Eq {
    fn expand(self) -> u16;
    fn from_word(word: u16) -> Self;
}
impl Sample for u8 {
    fn expand(self) -> u16 {
        crate::pack::f8to16(self)
    }
    fn from_word(word: u16) -> Self {
        (word >> 8) as u8
    }
}
impl Sample for u16 {
    fn expand(self) -> u16 {
        self
    }
    fn from_word(word: u16) -> Self {
        word
    }
}

#[inline(always)]
fn process<T: Sample, const IN: usize, const DIM: usize, const N: usize, const OUT: usize>(
    token: PackedToken,
    mut rows: Rows<'_>,
    from: Order,
    to: Order,
    eval: impl Fn([T; DIM]) -> i32x4<PackedToken>,
) where
    [T; DIM]: bytemuck::Pod,
{
    let mul = i32x4::splat_t(token, 65281);
    let bias = i32x4::splat_t(token, 8388608);
    let encode = |v: i32x4<PackedToken>| -> [u8; 8] {
        if OUT < 2 * N {
            let q = (v * mul + bias).shr_logical::<24>();
            let w = q.narrow_saturating_i16(q);
            let bytes = w.narrow_saturating_u8(w).to_array();
            bytes[..8].try_into().unwrap()
        } else {
            let w = v.narrow_saturating_u16(v).to_array();
            bytemuck::cast([w[0], w[1], w[2], w[3]])
        }
    };
    let start = to.start::<N, OUT>();
    let bytes = if OUT < 2 * N { N } else { 2 * N };
    let write = |out: &mut [u8; OUT], pixel: [u8; 8]| {
        out[start..start + bytes].copy_from_slice(&pixel[..bytes]);
    };
    let Some(scratch) = rows.cache.take() else {
        // A document can submit individual colors. Skip row and stride
        // traversal when converting a single word pixel without a cache.
        if cfg!(target_arch = "aarch64")
            && size_of::<T>() == 2
            && rows.width == 1
            && rows.lines == 1
        {
            let first = from.start::<DIM, IN>();
            let codes = bytemuck::pod_read_unaligned::<[T; DIM]>(
                &rows.input[first..first + size_of::<[T; DIM]>()],
            );
            return write(
                rows.output.first_chunk_mut::<OUT>().unwrap(),
                encode(eval(codes)),
            );
        }
        return rows.pixels::<IN, OUT>(
            #[inline(always)]
            |px, out| {
                let v = eval(from.read(px));
                // On Arm a complete four-word pixel can use a single store.
                // Smaller outputs can have padding to preserve.
                if cfg!(target_arch = "aarch64") && N == 4 && OUT == 8 {
                    let (words, _) = out.as_chunks_mut::<2>();
                    for (word, value) in words.iter_mut().zip(v.to_array()) {
                        *word = (value as u16).to_ne_bytes();
                    }
                } else {
                    write(out, encode(v));
                }
            },
        );
    };
    if rows.width == 0 || rows.lines == 0 {
        return;
    }
    let codes = std::array::from_fn(|i| T::from_word(scratch.cache_in[i]));
    let mut last = (scratch.cache_in[DIM..].iter().all(|&v| v == 0)
        && codes.map(T::expand) == scratch.cache_in[..DIM])
        .then(|| from.reorder(codes));
    let initial = std::array::from_fn(|i| i32::from(scratch.cache_out[i]));
    let mut words = i32x4::from_array_t(token, to.reorder(initial));
    // Cache hits skip both interpolation and output rounding. Keep the
    // unrounded vector for the canonical transform scratch.
    let mut pixel = encode(words);
    rows.pixels::<IN, OUT>(
        #[inline(always)]
        |px, out| {
            let codes = from.read(px);
            if last != Some(codes) {
                words = eval(codes);
                // Using the same narrowing here keeps the cache-miss
                // interpolation vectorized for word input on Arm.
                pixel = encode(words);
                last = Some(codes);
            }
            write(out, pixel);
        },
    );
    if let Some(codes) = last {
        scratch.cache_in[..DIM].copy_from_slice(&from.reorder(codes).map(T::expand));
        scratch.cache_in[DIM..].fill(0);
        let result = if OUT < 2 * N {
            words.to_array().map(|v| v as u16)
        } else {
            bytemuck::cast(pixel)
        };
        let channels = *result.first_chunk::<N>().unwrap();
        scratch.cache_out[..N].copy_from_slice(&to.reorder(channels));
        scratch.cache_out[N..].fill(0);
    }
}
