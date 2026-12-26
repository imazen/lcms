//! A byte input has just 256 possible results. Word inputs start on the
//! original grid and expand it once a frozen plan sees enough pixels.
use super::layout::{Layout, Order, Shape, output_kernel};
use super::{MAX_CHANNELS, Pipeline, Rows, TransformScratch};

// Both stock gray unpackers replicate the sample into three cache lanes.
fn cache_gray(scratch: &mut TransformScratch, sample: u16) {
    scratch.cache_in[..3].fill(sample);
    scratch.cache_in[3..].fill(0);
    scratch.cache_out.fill(0);
}

pub(super) struct Gray8 {
    table: Box<[u8]>,
    start: usize,
    run: fn(&Gray8, &mut Rows<'_>),
}

impl Gray8 {
    pub fn prepare(lut: &Pipeline, dst: Layout) -> Option<Self> {
        let build: fn(&Pipeline, Order) -> Option<Self> = output_kernel!(dst.shape, build8);
        build(lut, dst.order)
    }

    pub fn apply(&self, mut rows: Rows<'_>, lut: &Pipeline) {
        (self.run)(self, &mut rows);
        // Preserve full precision for the cache, including 8-bit destinations.
        if let Some(scratch) = rows.cache
            && rows.width > 0
            && rows.lines > 0
        {
            let i = (rows.lines - 1) * rows.stride.bytes_per_line_in as usize + rows.width - 1;
            cache_gray(scratch, crate::pack::f8to16(rows.input[i]));
            lut.eval16(&scratch.cache_in[..1], &mut scratch.cache_out);
        }
    }
}

fn build8<const N: usize, const OUT: usize>(lut: &Pipeline, order: Order) -> Option<Gray8> {
    if lut.input_channels != 1 || lut.output_channels != N as u32 {
        return None;
    }
    // Power-of-two entries avoid a multiply and work for unaligned rows.
    let entry = OUT.next_power_of_two();
    let mut table = bytemuck::try_zeroed_vec::<u8>(256 * entry).ok()?;
    let mut words = [0u16; MAX_CHANNELS];
    for (code, slot) in table.chunks_exact_mut(entry).enumerate() {
        lut.eval16(&[crate::pack::f8to16(code as u8)], &mut words);
        let pixel = order.reorder([words[0], words[1], words[2], words[3]]);
        Order {
            leading: false,
            ..order
        }
        .write::<N, OUT>((&mut slot[..OUT]).try_into().unwrap(), pixel);
    }
    Some(Gray8 {
        table: table.into_boxed_slice(),
        start: order.start::<N, OUT>(),
        run: run8::<N, OUT>,
    })
}

fn run8<const N: usize, const OUT: usize>(lut: &Gray8, rows: &mut Rows<'_>) {
    let bytes = if OUT < 2 * N { N } else { 2 * N };
    let entry = OUT.next_power_of_two();
    let table = &lut.table[..256 * entry];
    let start = if OUT > bytes { lut.start } else { 0 };
    rows.pixels::<1, OUT>(|&[code], pixel| {
        let at = usize::from(code) * entry;
        pixel[start..start + bytes].copy_from_slice(&table[at..at + bytes]);
    });
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(super) struct Gray16 {
    grid: std::sync::Arc<[u16]>,
    order: Order,
    run: fn(&Gray16, Rows<'_>, bool),
    seen: std::sync::atomic::AtomicUsize,
    table: std::sync::OnceLock<Option<Box<[u8]>>>,
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
impl Gray16 {
    pub fn prepare(lut: &Pipeline, dst: Layout) -> Option<Self> {
        use crate::intrp::{InterpTable, KernelKind};
        let crate::opt::OptData::ClutOnly(c) = lut.opt_data.as_ref()? else {
            return None;
        };
        let p = &c.params16;
        let InterpTable::U16Rc(grid) = &p.table else {
            return None;
        };
        if !matches!(p.kernel, KernelKind::Eval1 | KernelKind::LinLerp1D)
            || p.foreign.is_some()
            || p.n_inputs != 1
            || p.n_outputs != dst.format.channels() as u32
            || p.opta[0] != p.n_outputs
            || p.domain[0] > 255
            || grid.len() != ((p.domain[0] + 1) * p.n_outputs) as usize
        {
            return None;
        }
        // A BGR grid has at most 256 triples. Swap the private copy once,
        // leaving both the original LUT and canonical cache order untouched.
        let mut grid = grid.clone();
        if dst.order.reverse {
            for node in std::sync::Arc::make_mut(&mut grid).as_chunks_mut::<3>().0 {
                node.swap(0, 2);
            }
        }
        Some(Self {
            grid,
            order: dst.order,
            run: output_kernel!(dst.shape, run16),
            seen: Default::default(),
            table: Default::default(),
        })
    }

    pub fn apply(&self, rows: Rows<'_>) {
        // Charge expansion (up to 512 KiB) to long or repeatedly used plans.
        // The counter is only a sizing hint. OnceLock publishes a single
        // table across all scratch instances, or remembers allocation failure.
        // A full frame can pay for the table immediately. For a stream of
        // short rows, wait until the plan has already served that much work.
        const THRESHOLD: usize = 4 * 65536;
        let n = rows.width.saturating_mul(rows.lines);
        let expand = self.table.get().is_some()
            || n >= THRESHOLD
            || self.seen.fetch_add(n, std::sync::atomic::Ordering::Relaxed) >= THRESHOLD;
        (self.run)(self, rows, expand)
    }

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    pub fn apply_once(&self, rows: Rows<'_>) {
        // The mutable C-style transform rebuilds this view on every call.
        (self.run)(self, rows, false)
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn run16<const N: usize, const OUT: usize>(gray: &Gray16, mut rows: Rows<'_>, expand: bool) {
    let (nodes, _) = gray.grid.as_chunks::<N>();
    let domain = (nodes.len() - 1) as u32;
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
    // Keep triples of bytes compact, pad triples of words to an 8-byte stride.
    let entry = if OUT == 6 { 8 } else { OUT };
    if expand
        && let Some(table) = gray.table.get_or_init(|| {
            let mut data = bytemuck::try_zeroed_vec::<u8>(65536 * entry).ok()?;
            for (slot, code) in data.chunks_exact_mut(entry).zip(0..=u16::MAX) {
                gray.order
                    .write::<N, OUT>((&mut slot[..OUT]).try_into().unwrap(), evaluate(code));
            }
            Some(data.into_boxed_slice())
        })
    {
        let start = gray.order.start::<N, OUT>();
        let bytes = if OUT < 2 * N { N } else { 2 * N };
        let table = &table[..65536 * entry];
        rows.pixels::<2, OUT>(|&word, out| {
            let at = usize::from(u16::from_ne_bytes(word)) * entry + start;
            out[start..start + bytes].copy_from_slice(&table[at..at + bytes]);
        });
    } else {
        rows.pixels::<2, OUT>(|&word, out| {
            let pixel = evaluate(u16::from_ne_bytes(word));
            gray.order.write::<N, OUT>(out, pixel);
        });
    }
    if let Some(scratch) = rows.cache
        && rows.width > 0
        && rows.lines > 0
    {
        let i = (rows.lines - 1) * rows.stride.bytes_per_line_in as usize + 2 * (rows.width - 1);
        let last = u16::from_ne_bytes([rows.input[i], rows.input[i + 1]]);
        cache_gray(scratch, last);
        scratch.cache_out[..N].copy_from_slice(&gray.order.reorder(evaluate(last))[..N]);
    }
}
