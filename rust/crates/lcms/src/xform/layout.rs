//! Pixel storage for the fused integer kernels. Layouts are classified
//! independently, so accepting a channel order does not add a row loop
//! for each possible partner.
use crate::api::Format;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Shape {
    Gray8,
    Gray16,
    Three(Triplet),
    Four8,
    Four16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Triplet {
    Bytes,
    Words,
    BytesExtra,
    WordsExtra,
}

#[derive(Clone, Copy)]
pub(super) struct Layout {
    pub format: Format,
    pub shape: Shape,
    pub order: Order,
}

#[derive(Clone, Copy)]
pub(super) struct Order {
    pub reverse: bool,
    pub leading: bool,
}

impl Layout {
    pub fn is_rgb8(self) -> bool {
        matches!(
            self.shape,
            Shape::Three(Triplet::Bytes | Triplet::BytesExtra)
        ) && self.format.color_space() == Some(crate::api::ColorSpace::Rgb)
    }

    pub fn output(code: u32) -> Option<Self> {
        // The matrix optimizer adds OPTIMIZED_SH to the output formatter.
        Self::new(code & !(1 << 21))
    }

    pub fn new(code: u32) -> Option<Self> {
        use self::Triplet::*;
        use Shape::*;
        const CMY_8: Format = Format::from_u32(5 << 16 | 3 << 3 | 1);
        const CMY_16: Format = Format::from_u32(5 << 16 | 3 << 3 | 2);
        // Exact matches exclude planar, premultiplied, inverted, endian-swapped
        // and plugin formats. CMY and RGB share storage, never a profile.
        let format = Format::from_u32(code);
        let shape = match format {
            Format::GRAY_8 => Gray8,
            Format::GRAY_16 => Gray16,
            Format::RGB_8 | Format::BGR_8 | CMY_8 => Three(Bytes),
            Format::RGB_16 | Format::BGR_16 | CMY_16 => Three(Words),
            Format::RGBA_8 | Format::BGRA_8 | Format::ARGB_8 | Format::ABGR_8 => Three(BytesExtra),
            Format::RGBA_16 | Format::BGRA_16 | Format::ARGB_16 | Format::ABGR_16 => {
                Three(WordsExtra)
            }
            Format::CMYK_8 => Four8,
            Format::CMYK_16 => Four16,
            _ => return None,
        };
        let reverse = crate::pack::t_doswap(code) != 0;
        let leading =
            crate::pack::t_extra(code) != 0 && (reverse ^ (crate::pack::t_swapfirst(code) != 0));
        Some(Self {
            format,
            shape,
            order: Order { reverse, leading },
        })
    }
}

// Read and write in memory order. The kernel permutes its tables once,
// using reorder() only at boundaries that need canonical channel order.
impl Order {
    #[inline(always)]
    pub fn start<const N: usize, const OUT: usize>(self) -> usize {
        let step = if OUT < 2 * N { 1 } else { 2 };
        usize::from(OUT > N * step && self.leading) * step
    }

    #[inline(always)]
    pub fn read<T: bytemuck::Pod, const IN: usize, const N: usize>(self, px: &[u8; IN]) -> [T; N] {
        let step = size_of::<T>();
        let start = usize::from(IN > N * step && self.leading) * step;
        std::array::from_fn(|i| {
            bytemuck::pod_read_unaligned(&px[start + i * step..start + (i + 1) * step])
        })
    }

    #[inline(always)]
    pub fn reorder<T, const N: usize>(self, mut values: [T; N]) -> [T; N] {
        if N >= 3 && self.reverse {
            values.swap(0, 2);
        }
        values
    }

    #[inline(always)]
    pub fn write_bytes<const N: usize, const OUT: usize>(
        self,
        dst: &mut [u8; OUT],
        bytes: [u8; 4],
    ) {
        let start = self.start::<N, OUT>();
        dst[start..start + N].copy_from_slice(&bytes[..N]);
    }

    #[inline(always)]
    pub fn write<const N: usize, const OUT: usize>(self, dst: &mut [u8; OUT], words: [u16; 4]) {
        // Extra channels belong to the alpha pass. Never use them as padding.
        if OUT < 2 * N {
            self.write_bytes::<N, OUT>(dst, words.map(crate::pack::f16to8));
        } else {
            let start = self.start::<N, OUT>();
            dst[start..start + 2 * N].copy_from_slice(&bytemuck::bytes_of(&words)[..2 * N]);
        }
    }
}

// Specialize on storage size, never on channel order or ICC profile.
// Colour-only operations use just the three-component part of this dispatch.
macro_rules! three_kernel {
    ($shape:expr, $run:ident $(, $arg:tt)*) => {
        match $shape {
            $crate::xform::layout::Triplet::Bytes => $run::<$($arg,)* 3, 3>,
            $crate::xform::layout::Triplet::Words => $run::<$($arg,)* 3, 6>,
            $crate::xform::layout::Triplet::BytesExtra => $run::<$($arg,)* 3, 4>,
            $crate::xform::layout::Triplet::WordsExtra => $run::<$($arg,)* 3, 8>,
        }
    };
}
pub(super) use three_kernel;

macro_rules! output_kernel {
    ($shape:expr, $run:ident $(, $arg:tt)*) => {
        match $shape {
            Shape::Gray8 => $run::<$($arg,)* 1, 1>,
            Shape::Gray16 => $run::<$($arg,)* 1, 2>,
            Shape::Three(layout) => $crate::xform::layout::three_kernel!(layout, $run $(,$arg)*),
            Shape::Four8 => $run::<$($arg,)* 4, 4>,
            Shape::Four16 => $run::<$($arg,)* 4, 8>,
        }
    };
}
pub(super) use output_kernel;
