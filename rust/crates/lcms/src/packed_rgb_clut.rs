//! Prepared 3D and 4D CLUTs for packed RGB, CMY and CMYK integer plans.

use crate::intrp::{InterpParams, InterpTable, KernelKind};
#[cfg(test)]
use crate::intrp::{eval4_inputs, tetrahedral_interp16};
use crate::opt::{ClutOnly, Prelin8Data};
use magetypes::simd::generic::i32x4;
#[cfg(target_arch = "x86_64")]
use magetypes::simd::generic::{i32x8, u16x8};

#[cfg(target_arch = "aarch64")]
pub(crate) use archmage::NeonToken as PackedToken;
#[cfg(target_arch = "x86_64")]
pub(crate) use archmage::X64V3Token as PackedToken;

#[inline]
pub(crate) fn token() -> Option<PackedToken> {
    #[cfg(target_arch = "x86_64")]
    {
        crate::intrp::x64v3_cached()
    }
    #[cfg(target_arch = "aarch64")]
    {
        use archmage::SimdToken;
        // The packed kernels are validated on little-endian targets.
        if cfg!(target_endian = "little") {
            PackedToken::summon()
        } else {
            None
        }
    }
}

/// The four vertices and ordered weights of one tetrahedron. A 4D
/// cell uses the same simplex on both neighbouring planes.
struct Simplex {
    nodes: [usize; 4],
    weights: [i32; 3],
}

impl Simplex {
    #[inline(always)]
    fn new(base: u32, mask: usize, rx: u32, ry: u32, rz: u32) -> Self {
        // Equal fractions may visit either edge first. Their weighted
        // differences telescope modulo 2^32 before signed rounding.
        let high = rx.max(ry).max(rz);
        let low = rx.min(ry).min(rz);
        let total = rx.wrapping_add(ry).wrapping_add(rz);
        let mid = total.wrapping_sub(high).wrapping_sub(low);
        Self {
            nodes: [0, high, total.wrapping_sub(low), total]
                .map(|edge| (base + (edge & 0xffff)) as usize & mask),
            weights: [high, mid, low].map(|rank| (rank >> 16) as i32),
        }
    }

    #[cfg_attr(target_arch = "x86_64", archmage::attune(v3))]
    #[cfg_attr(target_arch = "aarch64", inline(always))]
    fn interpolate(&self, token: PackedToken, table: &[[u16; 4]]) -> i32x4<PackedToken> {
        #[cfg(target_arch = "aarch64")]
        let (start, rest) = {
            // Borrow each node. Passing it by value can turn one widening
            // load into four scalar loads and shifts.
            let load = |idx: usize| -> [i32; 4] {
                let node = &table[idx];
                std::array::from_fn(|i| i32::from(node[i]))
            };
            let [s, x, y, z] = self.nodes;
            let [start, a, b, c] = [load(s), load(x), load(y), load(z)];
            let [h, m, l] = self.weights;
            let rest = std::array::from_fn(|i| {
                (a[i] - start[i])
                    .wrapping_mul(h)
                    .wrapping_add((b[i] - a[i]).wrapping_mul(m))
                    .wrapping_add((c[i] - b[i]).wrapping_mul(l))
                    .wrapping_add(0x8001)
            });
            (
                i32x4::from_array_t(token, start),
                i32x4::from_array_t(token, rest),
            )
        };
        #[cfg(target_arch = "x86_64")]
        let (start, rest) = {
            let [start, a, b, c] = self
                .nodes
                .map(|idx| PackedRgbClut::load_node(token, table[idx]));
            let [h, m, l] = self.weights.map(|w| i32x4::splat_t(token, w));
            let rest = (a - start) * h + (b - a) * m + (c - b) * l + i32x4::splat_t(token, 0x8001);
            (start, rest)
        };
        // Vector rounding keeps even a single-channel destination from
        // scalarizing the entire interpolation on Arm.
        (start + (rest + rest.shr_arithmetic::<16>()).shr_arithmetic::<16>())
            & i32x4::splat_t(token, 0xffff)
    }
}

#[derive(Clone, Copy)]
struct Axis {
    base: u32,
    // The fraction orders the axes. The low half carries the grid step
    // so the same sort orders the steps. At an upper face the fraction
    // is zero, so this axis sorts after all nonzero terms. All later
    // differences have weight zero and masked loads are still in bounds.
    rank: u32,
}

// Use the kernel selected by the plan. Comparing function addresses again
// here can reject an equivalent copy emitted in a different codegen unit.
pub(crate) struct PackedRgbClut {
    table: Box<[[u16; 4]]>,
    domains: [u32; 3],
    steps: [u32; 3],
    bytes: Option<Box<[[Axis; 256]; 3]>>,
}

impl PackedRgbClut {
    pub(crate) fn direct(clut: &mut ClutOnly, byte_input: bool) -> Option<Self> {
        let p = &clut.params16;
        if p.n_inputs != 3
            || !(p.n_outputs == 1 || p.n_outputs == 3 || p.n_outputs == 4)
            || p.foreign.is_some()
            || p.kernel != KernelKind::Tetra3
        {
            return None;
        }
        let tab = clut.clut.tab16.as_ref()?;
        // The resampler snapshots the same table twice. Share the
        // allocation for the generic evaluator of this frozen plan.
        match &p.table {
            InterpTable::U16Rc(words) if words.as_ref() == tab.as_ref() => {}
            _ => return None,
        }
        let (mut out, steps) = Self::new(tab, p.domain, p.opta, p.n_outputs)?;
        if byte_input {
            out.bytes = Some(Axis::byte_tables(out.domains, steps));
        }
        clut.params16.table = InterpTable::U16Rc(tab.clone());
        Some(out)
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn from_stage_clut(clut: &crate::lut::CLutData) -> Option<Self> {
        let p = clut.params16.as_ref()?;
        if p.n_inputs != 3
            || !(p.n_outputs == 1 || p.n_outputs == 3 || p.n_outputs == 4)
            || p.foreign.is_some()
            || p.kernel != KernelKind::Tetra3
        {
            return None;
        }
        let tab = clut.tab16.as_ref()?;
        let (out, _) = Self::new(tab, p.domain, p.opta, p.n_outputs)?;
        Some(out)
    }

    pub(crate) fn prelinearized(p: &Prelin8Data) -> Option<Self> {
        let n_out = p.clut.n_outputs;
        if p.clut.n_inputs != 3
            || !(n_out == 1 || n_out == 3 || n_out == 4)
            || p.clut.foreign.is_some()
        {
            return None;
        }
        let (mut out, steps) =
            Self::new(p.clut.tab16.as_ref()?, p.clut.domain, p.clut.opta, n_out)?;
        let bases = [&p.x0, &p.y0, &p.z0];
        let fractions = [&p.rx, &p.ry, &p.rz];
        let axes = std::array::from_fn(|ch| {
            std::array::from_fn(|code| {
                let fraction = u32::from(fractions[ch][code]);
                let step = steps[ch];
                Axis {
                    base: bases[ch][code] / n_out,
                    rank: (fraction << 16) | step,
                }
            })
        });
        out.bytes = Some(Box::new(axes));
        Some(out)
    }

    fn new(
        tab: &[u16],
        [r, g, b, ..]: [u32; crate::intrp::MAX_INPUT_DIMENSIONS],
        [bz, gy, rx, ..]: [u32; crate::intrp::MAX_INPUT_DIMENSIONS],
        n_out: u32,
    ) -> Option<(Self, [u32; 3])> {
        if [r, g, b].iter().any(|d| !(1..=255).contains(d)) {
            return None;
        }
        let step_b = 1u32;
        let step_g = b.checked_add(1)?;
        let step_r = g.checked_add(1)?.checked_mul(step_g)?;
        let total_nodes = r.checked_add(1)?.checked_mul(step_r)?;
        // Low 16 bits of Axis::rank hold the 3D simplex step sum; cap at 1M nodes.
        if step_r + step_g + step_b > 0xffff || total_nodes > (1 << 20) {
            return None;
        }
        let steps = [step_r, step_g, step_b];
        if [rx, gy, bz] != steps.map(|step| step * n_out)
            || (total_nodes as usize).checked_mul(n_out as usize)? != tab.len()
        {
            return None;
        }
        let padded = (total_nodes as usize).next_power_of_two();
        let mut table = bytemuck::try_zeroed_vec::<[u16; 4]>(padded).ok()?;
        match n_out {
            1 => {
                for (&c0, node) in tab.iter().zip(&mut table) {
                    *node = [c0, 0, 0, 0];
                }
            }
            3 => {
                for (&[c0, c1, c2], node) in tab.as_chunks::<3>().0.iter().zip(&mut table) {
                    *node = [c0, c1, c2, 0];
                }
            }
            4 => {
                for (&[c0, c1, c2, c3], node) in tab.as_chunks::<4>().0.iter().zip(&mut table) {
                    *node = [c0, c1, c2, c3];
                }
            }
            _ => return None,
        }
        Some((
            Self {
                table: table.into_boxed_slice(),
                domains: [r, g, b],
                steps,
                bytes: None,
            },
            steps,
        ))
    }

    // Tetrahedral interpolation sorts the fractional weights together with
    // their grid steps. Permuting whole axes therefore preserves the simplex.
    pub(crate) fn reverse_input(&mut self) {
        self.domains.swap(0, 2);
        self.steps.swap(0, 2);
        if let Some(axes) = self.bytes.as_mut() {
            axes.swap(0, 2);
        }
    }

    pub(crate) fn reverse_output(&mut self) {
        for node in &mut self.table {
            node.swap(0, 2);
        }
    }

    #[inline(always)]
    pub(crate) fn table(&self) -> &[[u16; 4]] {
        &self.table
    }

    #[cfg(target_arch = "x86_64")]
    #[archmage::attune(v3)]
    fn load_node(token: PackedToken, [a, b, c, d]: [u16; 4]) -> i32x4<PackedToken> {
        let v = u16x8::from_array_t(token, [a, b, c, d, 0, 0, 0, 0]);
        i32x4::from_raw_t(token, core::arch::x86_64::_mm_cvtepu16_epi32(v.raw()))
    }

    #[cfg_attr(target_arch = "x86_64", archmage::attune(v3))]
    #[cfg_attr(target_arch = "aarch64", inline(always))]
    pub(crate) fn eval8_vec(
        &self,
        token: PackedToken,
        tab: &[[u16; 4]],
        mask: usize,
        codes: [u8; 3],
    ) -> i32x4<PackedToken> {
        let axes = Axis::from_bytes(self.bytes.as_deref().unwrap(), codes);
        Self::eval_core(token, tab, mask, axes)
    }

    #[cfg_attr(target_arch = "x86_64", archmage::attune(v3))]
    #[cfg_attr(target_arch = "aarch64", inline(always))]
    pub(crate) fn eval16_vec(
        &self,
        token: PackedToken,
        tab: &[[u16; 4]],
        mask: usize,
        words: [u16; 3],
    ) -> i32x4<PackedToken> {
        let axes = Axis::from_words(token, words, self.domains, self.steps);
        Self::eval_core(token, tab, mask, axes)
    }

    #[cfg_attr(target_arch = "x86_64", archmage::attune(v3))]
    #[cfg_attr(target_arch = "aarch64", inline(always))]
    fn eval_core(
        token: PackedToken,
        tab: &[[u16; 4]],
        mask: usize,
        [x, y, z]: [Axis; 3],
    ) -> i32x4<PackedToken> {
        let cell = Simplex::new(x.base + y.base + z.base, mask, x.rank, y.rank, z.rank);
        cell.interpolate(token, tab)
    }
}

impl Axis {
    fn byte_tables<const N: usize>(domains: [u32; N], steps: [u32; N]) -> Box<[[Self; 256]; N]> {
        Box::new(std::array::from_fn(|ch| {
            std::array::from_fn(|code| {
                let word = crate::pack::f8to16(code as u8);
                Self::new(to_fixed_domain_fast(word, domains[ch]), steps[ch])
            })
        }))
    }

    #[inline(always)]
    fn from_bytes<const N: usize>(axes: &[[Axis; 256]; N], codes: [u8; N]) -> [Self; N] {
        std::array::from_fn(|i| axes[i][codes[i] as usize])
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn from_words<const N: usize>(
        _: PackedToken,
        words: [u16; N],
        domains: [u32; N],
        steps: [u32; N],
    ) -> [Self; N] {
        std::array::from_fn(|i| Self::new(to_fixed_domain_fast(words[i], domains[i]), steps[i]))
    }

    #[cfg(target_arch = "x86_64")]
    #[archmage::attune(v3)]
    fn from_words<const N: usize>(
        token: PackedToken,
        words: [u16; N],
        domains: [u32; N],
        steps: [u32; N],
    ) -> [Self; N] {
        // Pad only the register input. Three-channel pixels do not
        // necessarily have a fourth word we can read.
        fn pad<T: Copy + Default, const N: usize>(values: [T; N]) -> [T; 4] {
            let mut lanes = [T::default(); 4];
            lanes[..N].copy_from_slice(&values);
            lanes
        }
        let codes = PackedRgbClut::load_node(token, pad(words));
        let domains = i32x4::from_array_t(token, pad(domains).map(|x| x as i32));
        let steps = i32x4::from_array_t(token, pad(steps).map(|x| x as i32));
        let a = codes * domains;
        let x = a + i32x4::splat_t(token, 0x8000);
        let fixed = a + (x + x.shr_logical::<16>()).shr_logical::<16>();
        let bases = (fixed.shr_logical::<16>() * steps).to_array();
        let ranks = (fixed.shl::<16>() | steps).to_array();
        std::array::from_fn(|i| Self {
            base: bases[i] as u32,
            rank: ranks[i] as u32,
        })
    }

    #[inline(always)]
    fn new(fixed: u32, step: u32) -> Self {
        Self {
            base: (fixed >> 16) * step,
            rank: (fixed << 16) | step,
        }
    }
}

#[inline(always)]
pub(crate) fn to_fixed_domain_fast(code: u16, domain: u32) -> u32 {
    let a = u32::from(code) * domain;
    let x = a + 0x8000;
    a + ((x + (x >> 16)) >> 16)
}

/// Prepared 4D CLUT for packed CMYK8 and CMYK16 plans.
///
/// Transposes the outer K-dimension to the innermost axis with one duplicate
/// tail slice (`stride_k = dk + 2`) so both K-planes of any tetrahedral corner
/// sit contiguously as eight `u16`s. Both K-planes are interpolated
/// together using the same 3D simplex.
pub(crate) struct PackedCmykClut {
    table: Box<[[u16; 4]]>,
    padded: usize,
    domains: [u32; 4],
    steps: [u32; 4],
    bytes: Option<Box<[[Axis; 256]; 4]>>,
}

impl PackedCmykClut {
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn from_stage_clut(clut: &crate::lut::CLutData) -> Option<Self> {
        let p = clut.params16.as_ref()?;
        let tab = clut.tab16.as_ref()?;
        Self::build(p, tab, false)
    }

    pub(crate) fn direct(clut: &mut ClutOnly, byte_input: bool) -> Option<Self> {
        let p = &clut.params16;
        let tab = clut.clut.tab16.as_ref()?;
        match &p.table {
            InterpTable::U16Rc(words) if words.as_ref() == tab.as_ref() => {}
            _ => return None,
        }
        let out = Self::build(p, tab, byte_input)?;
        clut.params16.table = InterpTable::U16Rc(tab.clone());
        Some(out)
    }

    fn build(p: &InterpParams, tab: &[u16], byte_input: bool) -> Option<Self> {
        if p.n_inputs != 4
            || !matches!(p.n_outputs, 1 | 3 | 4)
            || p.foreign.is_some()
            || p.kernel != KernelKind::Eval4
        {
            return None;
        }
        let domains = [p.domain[0], p.domain[1], p.domain[2], p.domain[3]];
        if domains.iter().any(|&d| !(1..=255).contains(&d)) {
            return None;
        }
        let [dk, dx, dy, dz] = domains;
        // Original table layout: [k][x][y][z].
        let orig_step_z = 1u32;
        let orig_step_y = dz.checked_add(1)?;
        let orig_step_x = dy.checked_add(1)?.checked_mul(orig_step_y)?;
        let orig_step_k = dx.checked_add(1)?.checked_mul(orig_step_x)?;
        let orig_total_nodes = dk.checked_add(1)?.checked_mul(orig_step_k)?;
        let n_out = p.n_outputs;
        if p.opta[..4]
            != [
                orig_step_z * n_out,
                orig_step_y * n_out,
                orig_step_x * n_out,
                orig_step_k * n_out,
            ]
            || (orig_total_nodes as usize).checked_mul(n_out as usize)? != tab.len()
        {
            return None;
        }
        // Transposed layout: [x][y][z][k] with stride_k = dk + 2 (duplicating
        // the last k slice so (k0, k0 + 1) is always contiguous and branchless).
        let stride_k = dk.checked_add(2)?;
        let step_z = stride_k;
        let step_y = dz.checked_add(1)?.checked_mul(step_z)?;
        let step_x = dy.checked_add(1)?.checked_mul(step_y)?;
        let total_nodes = dx.checked_add(1)?.checked_mul(step_x)?;
        // Low 16 bits of Axis::rank hold the 3D simplex step sum; cap table at 1M nodes.
        if step_x + step_y + step_z > 0xffff || total_nodes > (1 << 20) {
            return None;
        }
        let padded = (total_nodes as usize).next_power_of_two();
        // +1 trailing sentinel node so tab[idx] and tab[idx + 1] are in bounds
        // for every masked idx in 0..padded.
        let mut table = bytemuck::try_zeroed_vec::<[u16; 4]>(padded + 1).ok()?;
        let n_out_usize = n_out as usize;
        for xi in 0..=dx {
            let dst_x = xi * step_x;
            let src_x = xi * orig_step_x;
            for yi in 0..=dy {
                let dst_xy = dst_x + yi * step_y;
                let src_xy = src_x + yi * orig_step_y;
                for zi in 0..=dz {
                    let dst_base = (dst_xy + zi * step_z) as usize;
                    let src_xyz = src_xy + zi * orig_step_z;
                    for ki in 0..=dk {
                        let base = (ki * orig_step_k + src_xyz) as usize * n_out_usize;
                        table[dst_base + ki as usize][..n_out_usize]
                            .copy_from_slice(&tab[base..base + n_out_usize]);
                    }
                    table[dst_base + (dk + 1) as usize] = table[dst_base + dk as usize];
                }
            }
        }
        let steps = [1u32, step_x, step_y, step_z];
        let bytes = byte_input.then(|| Axis::byte_tables(domains, steps));
        Some(Self {
            table: table.into_boxed_slice(),
            padded,
            domains,
            steps,
            bytes,
        })
    }

    pub(crate) fn reverse_output(&mut self) {
        for node in &mut self.table {
            node.swap(0, 2);
        }
    }

    #[inline(always)]
    pub(crate) fn table_and_padded(&self) -> (&[[u16; 4]], usize) {
        (&self.table, self.padded)
    }

    #[cfg_attr(target_arch = "x86_64", archmage::attune(v3))]
    #[cfg_attr(target_arch = "aarch64", inline(always))]
    pub(crate) fn eval8_vec(
        &self,
        token: PackedToken,
        tab0: &[[u16; 4]],
        tab1: &[[u16; 4]],
        mask: usize,
        codes: [u8; 4],
    ) -> i32x4<PackedToken> {
        let axes = Axis::from_bytes(self.bytes.as_deref().unwrap(), codes);
        Self::eval_core(token, tab0, tab1, mask, axes)
    }

    #[cfg_attr(target_arch = "x86_64", archmage::attune(v3))]
    #[cfg_attr(target_arch = "aarch64", inline(always))]
    pub(crate) fn eval16_vec(
        &self,
        token: PackedToken,
        tab0: &[[u16; 4]],
        tab1: &[[u16; 4]],
        mask: usize,
        words: [u16; 4],
    ) -> i32x4<PackedToken> {
        let axes = Axis::from_words(token, words, self.domains, self.steps);
        Self::eval_core(token, tab0, tab1, mask, axes)
    }

    #[cfg_attr(target_arch = "x86_64", archmage::attune(v3))]
    #[cfg_attr(target_arch = "aarch64", inline(always))]
    fn eval_core(
        token: PackedToken,
        tab0: &[[u16; 4]],
        tab1: &[[u16; 4]],
        mask: usize,
        [outer, x, y, z]: [Axis; 4],
    ) -> i32x4<PackedToken> {
        let base = outer.base + x.base + y.base + z.base;
        let k_frac = (outer.rank >> 16) as i32;
        let cell = Simplex::new(base, mask, x.rank, y.rank, z.rank);
        #[cfg(target_arch = "aarch64")]
        let [v0, v1] = [cell.interpolate(token, tab0), cell.interpolate(token, tab1)];
        #[cfg(target_arch = "x86_64")]
        let [v0, v1] = {
            let [start, a, b, c] = cell.nodes.map(|idx| {
                let pair: [u16; 8] = bytemuck::cast([tab0[idx], tab1[idx]]);
                let v = u16x8::from_array_t(token, pair);
                i32x8::from_raw_t(token, core::arch::x86_64::_mm256_cvtepu16_epi32(v.raw()))
            });
            let [h, m, l] = cell.weights.map(|x| i32x8::splat_t(token, x));
            let rest = (a - start) * h + (b - a) * m + (c - b) * l + i32x8::splat_t(token, 0x8001);
            let pair = (start + (rest + rest.shr_arithmetic::<16>()).shr_arithmetic::<16>())
                & i32x8::splat_t(token, 0xffff);
            let halves: [[i32; 4]; 2] = bytemuck::cast(pair.to_array());
            halves.map(|v| i32x4::from_array_t(token, v))
        };
        let dif = (v1 - v0) * i32x4::splat_t(token, k_frac) + i32x4::splat_t(token, 0x8000);
        (v0 + dif.shr_logical::<16>()) & i32x4::splat_t(token, 0xffff)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_fixed_domain_fast_matches_exact() {
        for domain in [1u32, 2, 8, 9, 16, 17, 22, 32, 33, 64, 128, 255] {
            for code in 0..=u16::MAX {
                let exact = crate::fixed::to_fixed_domain(i32::from(code) * domain as i32) as u32;
                let fast = to_fixed_domain_fast(code, domain);
                assert_eq!(fast, exact, "code={code} domain={domain}");
            }
        }
    }

    fn make_test_clut(dims: [u32; 4], n_outputs: u32) -> ClutOnly {
        let total = dims.iter().map(|&d| d as usize).product::<usize>() * n_outputs as usize;
        let mut seed = 0x1234_5678u32;
        let table: Vec<u16> = (0..total)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 16) as u16
            })
            .collect();
        let stage =
            crate::lut::stage_alloc_clut16bit_granular(None, &dims, 4, n_outputs, Some(&table))
                .unwrap();
        let crate::lut::StageData::CLut(ref clut) = stage.data else {
            unreachable!();
        };
        let params16 = crate::opt::snapshot_clut16(clut);
        ClutOnly {
            clut: clut.as_ref().clone(),
            params16,
            params_f: None,
        }
    }

    #[test]
    fn packed_cmyk_clut_matches_eval4_bit_exact() {
        let Some(token) = token() else {
            return;
        };
        #[cfg(target_arch = "x86_64")]
        let check = check_v3_t;
        #[cfg(target_arch = "aarch64")]
        let check = check_neon_t;
        #[archmage::attune(_v3_t, _neon_t)]
        fn check(token: Token, packed: &PackedCmykClut, p: &InterpParams, byte_input: bool) {
            let (tab, padded) = packed.table_and_padded();
            let tab0 = &tab[..padded];
            let tab1 = &tab[1..=padded];
            let mask = padded - 1;
            let n_out = p.n_outputs as usize;
            let mut expected = [0u16; 4];

            if byte_input {
                let edges = [0u8, 1, 15, 16, 127, 128, 254, 255];
                for &c in &edges {
                    for &m in &edges {
                        for &y in &edges {
                            for &k in &edges {
                                let in16 = [c, m, y, k].map(crate::pack::f8to16);
                                eval4_inputs(&in16, &mut expected[..n_out], p);
                                let got = packed
                                    .eval8_vec(token, tab0, tab1, mask, [c, m, y, k])
                                    .to_array();
                                for ch in 0..n_out {
                                    assert_eq!(
                                        got[ch] as u16, expected[ch],
                                        "u8 edge {c},{m},{y},{k} ch={ch}"
                                    );
                                }
                            }
                        }
                    }
                }
            } else {
                let edges = [0u16, 1, 255, 256, 32767, 32768, 65534, 65535];
                for &c in &edges {
                    for &m in &edges {
                        for &y in &edges {
                            for &k in &edges {
                                let in16 = [c, m, y, k];
                                eval4_inputs(&in16, &mut expected[..n_out], p);
                                let got =
                                    packed.eval16_vec(token, tab0, tab1, mask, in16).to_array();
                                for ch in 0..n_out {
                                    assert_eq!(
                                        got[ch] as u16, expected[ch],
                                        "u16 edge {c},{m},{y},{k} ch={ch}"
                                    );
                                }
                            }
                        }
                    }
                }
                let mut seed = 0xdead_beefu32;
                for _ in 0..4096 {
                    let in16 = std::array::from_fn(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        (seed >> 16) as u16
                    });
                    eval4_inputs(&in16, &mut expected[..n_out], p);
                    let got = packed.eval16_vec(token, tab0, tab1, mask, in16).to_array();
                    for ch in 0..n_out {
                        assert_eq!(got[ch] as u16, expected[ch], "u16 rand {in16:?} ch={ch}");
                    }
                }
            }
        }

        for (dims, n_out) in [
            ([5, 7, 9, 6], 1),
            ([5, 7, 9, 6], 3),
            ([5, 7, 9, 6], 4),
            ([9, 9, 9, 9], 3),
            ([23; 4], 3),
            ([23; 4], 4),
        ] {
            for byte_input in [true, false] {
                let mut clut = make_test_clut(dims, n_out);
                let packed = PackedCmykClut::direct(&mut clut, byte_input)
                    .expect("PackedCmykClut::direct should accept 4D CLUT");
                check(token, &packed, &clut.params16, byte_input);
            }
        }
    }

    #[test]
    fn packed_cmyk_rgba_preserves_alpha_and_matches_nocache() {
        use crate::api::{Format, Intent, Plan, Profile};
        let cmyk_icc = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lcms2cmyk.icc"),
        )
        .expect("read lcms2cmyk.icc");
        let src = Profile::open(&cmyk_icc).unwrap();
        let dst = Profile::srgb();

        // Include repeated adjacent pixels to exercise the 1-entry cache path.
        let in8: Vec<u8> = [
            [0u8, 0, 0, 0],
            [0, 0, 0, 0],
            [255, 0, 0, 0],
            [255, 255, 255, 255],
            [255, 255, 255, 255],
            [40, 120, 200, 15],
            [40, 120, 200, 15],
            [180, 90, 30, 240],
        ]
        .into_iter()
        .flatten()
        .collect();
        let n = in8.len() / 4;

        for (out_fmt, out_stride, has_alpha) in
            [(Format::RGB_8, 3usize, false), (Format::RGBA_8, 4, true)]
        {
            let x_cached =
                Plan::build(&src, &dst, Format::CMYK_8, out_fmt, Intent::Perceptual, 0).unwrap();
            let x_nocache = Plan::build(
                &src,
                &dst,
                Format::CMYK_8,
                out_fmt,
                Intent::Perceptual,
                crate::xform::FLAGS_NOCACHE,
            )
            .unwrap();
            let mut out_c = vec![0xA5u8; n * out_stride];
            let mut out_n = vec![0xA5u8; n * out_stride];
            x_cached.transform(&in8, &mut out_c);
            x_nocache.transform(&in8, &mut out_n);
            assert_eq!(out_c, out_n);
            if has_alpha {
                for px in out_c.as_chunks::<4>().0 {
                    assert_eq!(px[3], 0xA5, "alpha byte must be preserved");
                }
            }
        }

        let in16: Vec<u16> = [
            [0u16, 0, 0, 0],
            [0, 0, 0, 0],
            [65535, 0, 0, 0],
            [65535, 65535, 65535, 65535],
            [12345, 54321, 32768, 1],
            [12345, 54321, 32768, 1],
        ]
        .into_iter()
        .flatten()
        .collect();
        let n16 = in16.len() / 4;

        for (out_fmt, out_stride, has_alpha) in
            [(Format::RGB_16, 3usize, false), (Format::RGBA_16, 4, true)]
        {
            let x_cached =
                Plan::build(&src, &dst, Format::CMYK_16, out_fmt, Intent::Perceptual, 0).unwrap();
            let x_nocache = Plan::build(
                &src,
                &dst,
                Format::CMYK_16,
                out_fmt,
                Intent::Perceptual,
                crate::xform::FLAGS_NOCACHE,
            )
            .unwrap();
            let mut out_c = vec![0xBEEFu16; n16 * out_stride];
            let mut out_n = vec![0xBEEFu16; n16 * out_stride];
            x_cached.transform_pixels(&in16, &mut out_c);
            x_nocache.transform_pixels(&in16, &mut out_n);
            assert_eq!(out_c, out_n);
            if has_alpha {
                for px in out_c.as_chunks::<4>().0 {
                    assert_eq!(px[3], 0xBEEF, "alpha word must be preserved");
                }
            }
        }
    }

    fn make_test_rgb_clut(dims: [u32; 3], n_outputs: u32) -> ClutOnly {
        let total = dims.iter().map(|&d| d as usize).product::<usize>() * n_outputs as usize;
        let mut seed = 0x55aa_1337u32;
        let table: Vec<u16> = (0..total)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 16) as u16
            })
            .collect();
        let stage =
            crate::lut::stage_alloc_clut16bit_granular(None, &dims, 3, n_outputs, Some(&table))
                .unwrap();
        let crate::lut::StageData::CLut(ref clut) = stage.data else {
            unreachable!();
        };
        let params16 = crate::opt::snapshot_clut16(clut);
        ClutOnly {
            clut: clut.as_ref().clone(),
            params16,
            params_f: None,
        }
    }

    #[test]
    fn packed_rgb_clut_matches_tetrahedral_1ch_3ch_and_4ch() {
        let Some(token) = token() else {
            return;
        };
        #[cfg(target_arch = "x86_64")]
        let check = check_v3_t;
        #[cfg(target_arch = "aarch64")]
        let check = check_neon_t;
        #[archmage::attune(_v3_t, _neon_t)]
        fn check(token: Token, packed: &PackedRgbClut, p: &InterpParams, byte_input: bool) {
            let tab = packed.table();
            let mask = tab.len() - 1;
            let n_out = p.n_outputs as usize;
            let mut expected = [0u16; 4];

            if byte_input {
                let edges = [0u8, 1, 15, 16, 127, 128, 254, 255];
                for &r in &edges {
                    for &g in &edges {
                        for &b in &edges {
                            let in16 = [r, g, b].map(crate::pack::f8to16);
                            tetrahedral_interp16(&in16, &mut expected[..n_out], p);
                            let got = packed.eval8_vec(token, tab, mask, [r, g, b]).to_array();
                            for ch in 0..n_out {
                                assert_eq!(
                                    got[ch] as u16, expected[ch],
                                    "u8 rgb edge {r},{g},{b} ch={ch}"
                                );
                            }
                        }
                    }
                }
            } else {
                let edges = [0u16, 1, 255, 256, 32767, 32768, 65534, 65535];
                for &r in &edges {
                    for &g in &edges {
                        for &b in &edges {
                            let in16 = [r, g, b];
                            tetrahedral_interp16(&in16, &mut expected[..n_out], p);
                            let got = packed.eval16_vec(token, tab, mask, in16).to_array();
                            for ch in 0..n_out {
                                assert_eq!(
                                    got[ch] as u16, expected[ch],
                                    "u16 rgb edge {r},{g},{b} ch={ch}"
                                );
                            }
                        }
                    }
                }
            }
        }

        for (dims, n_out) in [
            ([5, 7, 9], 3),
            ([5, 7, 9], 4),
            ([17, 17, 17], 4),
            ([49; 3], 1),
            ([49; 3], 4),
        ] {
            for byte_input in [true, false] {
                let mut clut = make_test_rgb_clut(dims, n_out);
                let packed = PackedRgbClut::direct(&mut clut, byte_input)
                    .expect("PackedRgbClut::direct should accept 3D CLUT");
                check(token, &packed, &clut.params16, byte_input);
            }
        }
    }

    #[test]
    fn packed_rgb_to_cmyk_and_rgba_copy_alpha_match_nocache() {
        use crate::api::{Format, Intent, Plan, Profile};
        let cmyk_icc = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lcms2cmyk.icc"),
        )
        .expect("read lcms2cmyk.icc");
        let cmyk = Profile::open(&cmyk_icc).unwrap();
        let srgb = Profile::srgb();

        // RGB8 -> CMYK8 and RGB16 -> CMYK16 (3D -> 4D PackedRgbClut)
        let rgb8: Vec<u8> = [
            [0u8, 0, 0],
            [0, 0, 0],
            [255, 0, 0],
            [0, 255, 0],
            [255, 255, 255],
            [42, 137, 211],
            [42, 137, 211],
        ]
        .into_iter()
        .flatten()
        .collect();
        let n = rgb8.len() / 3;
        let x8_c = Plan::build(
            &srgb,
            &cmyk,
            Format::RGB_8,
            Format::CMYK_8,
            Intent::Perceptual,
            0,
        )
        .unwrap();
        let x8_n = Plan::build(
            &srgb,
            &cmyk,
            Format::RGB_8,
            Format::CMYK_8,
            Intent::Perceptual,
            crate::xform::FLAGS_NOCACHE,
        )
        .unwrap();
        let mut out8_c = vec![0u8; n * 4];
        let mut out8_n = vec![0u8; n * 4];
        x8_c.transform(&rgb8, &mut out8_c);
        x8_n.transform(&rgb8, &mut out8_n);
        assert_eq!(out8_c, out8_n);

        let rgb16: Vec<u16> = rgb8.iter().map(|&b| crate::pack::f8to16(b)).collect();
        let x16_c = Plan::build(
            &srgb,
            &cmyk,
            Format::RGB_16,
            Format::CMYK_16,
            Intent::Perceptual,
            0,
        )
        .unwrap();
        let x16_n = Plan::build(
            &srgb,
            &cmyk,
            Format::RGB_16,
            Format::CMYK_16,
            Intent::Perceptual,
            crate::xform::FLAGS_NOCACHE,
        )
        .unwrap();
        let mut out16_c = vec![0u16; n * 4];
        let mut out16_n = vec![0u16; n * 4];
        x16_c.transform_pixels(&rgb16, &mut out16_c);
        x16_n.transform_pixels(&rgb16, &mut out16_n);
        assert_eq!(out16_c, out16_n);

        // CMYK_FLT -> RGB_FLT and RGBA_FLT: SIMD float stage chain vs scalar NOOPTIMIZE
        let cmyk_f: Vec<f32> = [
            [0.0f32, 0.0, 0.0, 0.0],
            [100.0, 0.0, 0.0, 0.0],
            [0.0, 100.0, 0.0, 0.0],
            [0.0, 0.0, 100.0, 0.0],
            [25.0, 50.0, 75.0, 10.0],
            [100.0, 100.0, 100.0, 100.0],
            [12.5, 37.5, 62.5, 87.5],
        ]
        .into_iter()
        .flatten()
        .collect();
        let nf = cmyk_f.len() / 4;
        let xf_opt = Plan::build(
            &cmyk,
            &srgb,
            Format::CMYK_FLT,
            Format::RGB_FLT,
            Intent::Perceptual,
            0,
        )
        .unwrap();
        let xf_noopt = Plan::build(
            &cmyk,
            &srgb,
            Format::CMYK_FLT,
            Format::RGB_FLT,
            Intent::Perceptual,
            crate::xform::FLAGS_NOOPTIMIZE,
        )
        .unwrap();
        let mut outf_opt = vec![0.0f32; nf * 3];
        let mut outf_noopt = vec![0.0f32; nf * 3];
        xf_opt.transform_pixels(&cmyk_f, &mut outf_opt);
        xf_noopt.transform_pixels(&cmyk_f, &mut outf_noopt);
        assert_eq!(
            outf_opt.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            outf_noopt.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            "CMYK_FLT -> RGB_FLT SIMD stage chain must be bit-exact"
        );
    }
}
