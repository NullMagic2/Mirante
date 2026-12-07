//! Module: mirante_format_avif::av1::intrabc
//! Purpose: Intra block copy: the reference motion vector from neighbouring
//! blocks, the coded vector difference, its clipping to decoded area, and the
//! bilinear copy from the frame being decoded.
//! Created: 2026-12-06
//! Architecture: Ported from dav1d (BSD-2-Clause): refmvs.c's
//! dav1d_refmvs_find restricted to intra frames, decode.c's MV residual and
//! clipping, recon_tmpl.c's mc() with put_bilin. Positions are frame
//! coordinates in 4x4 luma units; vectors are in 1/8 luma sample.

use mirante_core::DecodeError;

use super::msac::Msac;
use super::types::PlaneBuf;

/// dav1d's EDGE_I444_TOP_HAS_RIGHT bit of a block's intra edge flags.
pub const EDGE_TOP_HAS_RIGHT: u8 = 1;

/// Candidates dav1d keeps on its motion-vector stack.
const MAX_CANDIDATES: usize = 8;
/// Weight bonus that keeps direct neighbours ahead of secondary ones.
const NEAREST_BONUS: i32 = 640;
/// Rows of 4x4 units in the largest superblock, the motion field's alignment.
const SUPERBLOCK_UNITS: usize = 32;
/// Candidates are clamped to this many 4x4 units beyond the frame.
const CLAMP_MARGIN: i32 = 4;
const EIGHTHS_PER_UNIT: i32 = 32;
/// Fixed fraction bits of an integer-precision vector difference.
const INTEGER_DIFF_LOW_BITS: i32 = 7;
const MV_CLASSES: usize = 11;
const MV_JOINT_HORIZONTAL: usize = 1;
const MV_JOINT_VERTICAL: usize = 2;
/// Bilinear weights are in 1/16 sample.
const FILTER_UNIT: i32 = 16;

/// A motion vector in 1/8 luma sample.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mv {
    pub y: i32,
    pub x: i32,
}

/// A coded block: position and size in 4x4 luma units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockPosition {
    pub bx: usize,
    pub by: usize,
    pub bw4: usize,
    pub bh4: usize,
}

/// dav1d's ts->tiling: the tile's 4x4 luma unit bounds, ends exclusive and
/// already limited to the frame's 8-aligned size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileBounds {
    pub col_start: usize,
    pub col_end: usize,
    pub row_start: usize,
    pub row_end: usize,
}

/// Frame facts IntraBC needs. `width4`/`height4` are dav1d's f->bw/f->bh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameGeometry {
    pub width4: usize,
    pub height4: usize,
    pub has_chroma_planes: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub bit_depth: u8,
    pub sb128: bool,
}

impl FrameGeometry {
    /// Geometry of a `width` x `height` luma frame.
    pub fn new(
        width: usize,
        height: usize,
        has_chroma_planes: bool,
        subsampling: (bool, bool),
        bit_depth: u8,
        sb128: bool,
    ) -> Self {
        Self {
            width4: width.div_ceil(8) * 2,
            height4: height.div_ceil(8) * 2,
            has_chroma_planes,
            subsampling_x: subsampling.0,
            subsampling_y: subsampling.1,
            bit_depth,
            sb128,
        }
    }

    /// decode_b's has_chroma: odd 4x4 blocks carry the chroma of their pair.
    pub fn block_has_chroma(&self, block: BlockPosition) -> bool {
        self.has_chroma_planes
            && (block.bw4 > usize::from(self.subsampling_x) || block.bx & 1 == 1)
            && (block.bh4 > usize::from(self.subsampling_y) || block.by & 1 == 1)
    }

    fn sb_shift(&self) -> u32 {
        u32::from(self.sb128)
    }
}

/// One 4x4 unit of dav1d's refmvs_block: the vector (None for intra
/// blocks) and the size of the block covering it.
#[derive(Clone, Copy, Debug, Default)]
struct MotionCell {
    mv: Option<Mv>,
    bw4: usize,
    bh4: usize,
}

/// Every block's IntraBC vector, frame-wide; dav1d keeps only the rows
/// it can still read, which holds the same values at every read.
pub struct MotionField {
    width4: usize,
    height4: usize,
    stride: usize,
    cells: Vec<MotionCell>,
}

/// dav1d's refmvs_candidate stack.
struct CandidateStack {
    entries: [(Mv, i32); MAX_CANDIDATES],
    count: usize,
}

impl CandidateStack {
    fn add(&mut self, cell: MotionCell, weight: i32) {
        let Some(mv) = cell.mv else { return };
        if let Some(entry) = self.entries[..self.count].iter_mut().find(|e| e.0 == mv) {
            entry.1 += weight;
        } else if self.count < MAX_CANDIDATES {
            self.entries[self.count] = (mv, weight);
            self.count += 1;
        }
    }

    /// dav1d's bubble sort by descending weight over `range`.
    fn sort(&mut self, start: usize, end: usize) {
        let mut len = end;
        while len > start {
            let mut last = start;
            for n in start + 1..len {
                if self.entries[n - 1].1 < self.entries[n].1 {
                    self.entries.swap(n - 1, n);
                    last = n;
                }
            }
            len = last;
        }
    }
}

/// Inputs shared by the row and column scans of one block.
struct Scan {
    bw4: i32,
    bh4: i32,
    w4: i32,
    h4: i32,
}

impl MotionField {
    pub fn new(geometry: &FrameGeometry) -> Self {
        let stride = geometry.width4.next_multiple_of(SUPERBLOCK_UNITS);
        let rows = geometry.height4.next_multiple_of(SUPERBLOCK_UNITS);
        Self {
            width4: geometry.width4,
            height4: geometry.height4,
            stride,
            cells: vec![MotionCell::default(); stride * rows],
        }
    }

    /// dav1d's splat_intraref: an ordinary intra block.
    pub fn store_intra(&mut self, block: BlockPosition) {
        self.splat(block, None);
    }

    /// dav1d's splat_intrabc_mv, with the final (clipped) vector.
    pub fn store_intrabc(&mut self, block: BlockPosition, mv: Mv) {
        self.splat(block, Some(mv));
    }

    fn splat(&mut self, block: BlockPosition, mv: Option<Mv>) {
        let cell = MotionCell { mv, bw4: block.bw4, bh4: block.bh4 };
        let rows = self.cells.len() / self.stride;
        let right = (block.bx + block.bw4).min(self.stride);
        for y in block.by..(block.by + block.bh4).min(rows) {
            self.cells[y * self.stride + block.bx..y * self.stride + right].fill(cell);
        }
    }

    fn cell(&self, x: i32, y: i32) -> MotionCell {
        self.cells[y as usize * self.stride + x as usize]
    }

    /// decode_b's reference vector: the first two non-zero candidates of
    /// dav1d_refmvs_find for the {0, -1} reference, else a default that
    /// points one superblock up (or further left in the first rows).
    pub fn reference_mv(
        &self,
        block: BlockPosition,
        edge_flags: u8,
        tile: &TileBounds,
        sb128: bool,
    ) -> Mv {
        let [first, second] = self.find(block, edge_flags, tile);
        let zero = Mv::default();
        if first != zero {
            return first;
        }
        if second != zero {
            return second;
        }
        let shift = u32::from(sb128);
        if (block.by as i32) - (16 << shift) < tile.row_start as i32 {
            Mv { y: 0, x: -(512 << shift) - 2048 }
        } else {
            Mv { y: -(512 << shift), x: 0 }
        }
    }

    /// dav1d_refmvs_find with no temporal or global motion: spatial
    /// candidates, sorted and clamped, padded with zero vectors.
    fn find(&self, block: BlockPosition, edge_flags: u8, tile: &TileBounds) -> [Mv; 2] {
        let (bx4, by4) = (block.bx as i32, block.by as i32);
        let (bw4, bh4) = (block.bw4 as i32, block.bh4 as i32);
        let col_start = tile.col_start as i32;
        let row_start = tile.row_start as i32;
        let col_end = tile.col_end.min(self.width4) as i32;
        let row_end = tile.row_end.min(self.height4) as i32;
        let scan = Scan {
            bw4,
            bh4,
            w4: bw4.min(16).min(col_end - bx4),
            h4: bh4.min(16).min(row_end - by4),
        };
        let mut stack = CandidateStack { entries: [(Mv::default(), 0); MAX_CANDIDATES], count: 0 };
        let not_scanned = u32::MAX;

        let (mut max_rows, mut n_rows) = (0, not_scanned);
        if by4 > row_start {
            max_rows = ((by4 - row_start + 1) >> 1).min(2 + i32::from(bh4 > 1)) as u32;
            let step = if bw4 >= 16 { 4 } else { 1 };
            n_rows = self.scan_row(&mut stack, &scan, bx4, by4 - 1, max_rows as i32, step);
        }
        let (mut max_cols, mut n_cols) = (0, not_scanned);
        if bx4 > col_start {
            max_cols = ((bx4 - col_start + 1) >> 1).min(2 + i32::from(bw4 > 1)) as u32;
            let step = if bh4 >= 16 { 4 } else { 1 };
            n_cols = self.scan_col(&mut stack, &scan, bx4 - 1, by4, max_cols as i32, step);
        }
        if n_rows != not_scanned
            && edge_flags & EDGE_TOP_HAS_RIGHT != 0
            && bw4.max(bh4) <= 16
            && bw4 + bx4 < col_end
        {
            stack.add(self.cell(bx4 + bw4, by4 - 1), 4);
        }
        let nearest_count = stack.count;
        stack.entries[..nearest_count].iter_mut().for_each(|e| e.1 += NEAREST_BONUS);

        if n_rows != not_scanned && n_cols != not_scanned {
            stack.add(self.cell(bx4 - 1, by4 - 1), 4);
        }
        // Secondary rows and columns sit at odd 4x4 positions.
        for n in 2..=3u32 {
            let offset = 2 * n as i32 - 1;
            if n > n_rows && n <= max_rows {
                let step = if bw4 >= 16 { 4 } else { 2 };
                let limit = (1 + max_rows - n) as i32;
                n_rows +=
                    self.scan_row(&mut stack, &scan, bx4 | 1, (by4 - offset) | 1, limit, step);
            }
            if n > n_cols && n <= max_cols {
                let step = if bh4 >= 16 { 4 } else { 2 };
                let limit = (1 + max_cols - n) as i32;
                n_cols +=
                    self.scan_col(&mut stack, &scan, (bx4 - offset) | 1, by4 | 1, limit, step);
            }
        }

        stack.sort(0, nearest_count);
        stack.sort(nearest_count, stack.count);
        let left = -(bx4 + bw4 + CLAMP_MARGIN) * EIGHTHS_PER_UNIT;
        let right = (self.width4 as i32 - bx4 + CLAMP_MARGIN) * EIGHTHS_PER_UNIT;
        let top = -(by4 + bh4 + CLAMP_MARGIN) * EIGHTHS_PER_UNIT;
        let bottom = (self.height4 as i32 - by4 + CLAMP_MARGIN) * EIGHTHS_PER_UNIT;
        let pick = |n: usize| {
            if n < stack.count {
                let mv = stack.entries[n].0;
                Mv { y: iclip(mv.y, top, bottom), x: iclip(mv.x, left, right) }
            } else {
                Mv::default()
            }
        };
        [pick(0), pick(1)]
    }

    /// dav1d's scan_row along the row `y` from column `x`.
    fn scan_row(
        &self,
        stack: &mut CandidateStack,
        scan: &Scan,
        x: i32,
        y: i32,
        max_rows: i32,
        step: i32,
    ) -> u32 {
        let first = self.cell(x, y);
        let first_bw4 = first.bw4 as i32;
        let mut len = step.max(scan.bw4.min(first_bw4));
        if scan.bw4 <= first_bw4 {
            let weight =
                if scan.bw4 == 1 { 2 } else { (2 * max_rows).min(first.bh4 as i32).max(2) };
            stack.add(first, len * weight);
            return (weight >> 1) as u32;
        }
        let (mut offset, mut candidate) = (0, first);
        loop {
            stack.add(candidate, len * 2);
            offset += len;
            if offset >= scan.w4 {
                return 1;
            }
            candidate = self.cell(x + offset, y);
            len = step.max(candidate.bw4 as i32);
        }
    }

    /// dav1d's scan_col down the column `x` from row `y`.
    fn scan_col(
        &self,
        stack: &mut CandidateStack,
        scan: &Scan,
        x: i32,
        y: i32,
        max_cols: i32,
        step: i32,
    ) -> u32 {
        let first = self.cell(x, y);
        let first_bh4 = first.bh4 as i32;
        let mut len = step.max(scan.bh4.min(first_bh4));
        if scan.bh4 <= first_bh4 {
            let weight =
                if scan.bh4 == 1 { 2 } else { (2 * max_cols).min(first.bw4 as i32).max(2) };
            stack.add(first, len * weight);
            return (weight >> 1) as u32;
        }
        let (mut offset, mut candidate) = (0, first);
        loop {
            stack.add(candidate, len * 2);
            offset += len;
            if offset >= scan.h4 {
                return 1;
            }
            candidate = self.cell(x, y + offset);
            len = step.max(candidate.bh4 as i32);
        }
    }
}

/// dav1d's iclip, which (unlike i32::clamp) tolerates min > max.
fn iclip(value: i32, min: i32, max: i32) -> i32 {
    if value < min {
        min
    } else if value > max {
        max
    } else {
        value
    }
}

/// One component's CDFs (the integer-precision part of CdfMvComponent).
#[derive(Clone, Debug)]
pub struct MvComponentCdf {
    classes: [u16; 16],
    sign: [u16; 2],
    class0: [u16; 2],
    class_n: [[u16; 2]; MV_CLASSES - 1],
}

/// dav1d's cdf.mv, which IntraBC uses; one per tile, reset to default.
#[derive(Clone, Debug)]
pub struct MvCdf {
    joint: [u16; 4],
    components: [MvComponentCdf; 2],
}

/// CDF values are stored inverted with a zero adaptation counter last.
const fn inverted<const N: usize>(cdf: [u16; N]) -> [u16; N] {
    let mut out = [0; N];
    let mut i = 0;
    while i < N {
        out[i] = if cdf[i] == 0 { 0 } else { 32768 - cdf[i] };
        i += 1;
    }
    out
}

/// default_cdf.mv from dav1d's cdf.c (both components start alike).
const DEFAULT_MV_COMPONENT: MvComponentCdf = MvComponentCdf {
    classes: inverted([
        28672, 30976, 31858, 32320, 32551, 32656, 32740, 32757, 32762, 32767, 0, 0, 0, 0, 0, 0,
    ]),
    sign: inverted([16384, 0]),
    class0: inverted([27648, 0]),
    class_n: [
        inverted([17408, 0]),
        inverted([17920, 0]),
        inverted([18944, 0]),
        inverted([20480, 0]),
        inverted([22528, 0]),
        inverted([24576, 0]),
        inverted([28672, 0]),
        inverted([29952, 0]),
        inverted([29952, 0]),
        inverted([30720, 0]),
    ],
};

impl Default for MvCdf {
    fn default() -> Self {
        Self {
            joint: inverted([4096, 11264, 19328, 0]),
            components: [DEFAULT_MV_COMPONENT, DEFAULT_MV_COMPONENT],
        }
    }
}

/// decode.c's read_mv_residual at integer precision (mv_prec = -1).
pub fn read_mv_residual(msac: &mut Msac, cdf: &mut MvCdf, reference: Mv) -> Mv {
    let joint = msac.symbol(&mut cdf.joint, 3);
    let mut mv = reference;
    if joint & MV_JOINT_VERTICAL != 0 {
        mv.y += read_component_diff(msac, &mut cdf.components[0]);
    }
    if joint & MV_JOINT_HORIZONTAL != 0 {
        mv.x += read_component_diff(msac, &mut cdf.components[1]);
    }
    mv
}

fn read_component_diff(msac: &mut Msac, cdf: &mut MvComponentCdf) -> i32 {
    let negative = msac.bool_adapt(&mut cdf.sign);
    let class = msac.symbol(&mut cdf.classes, MV_CLASSES - 1);
    let integer = if class == 0 {
        i32::from(msac.bool_adapt(&mut cdf.class0))
    } else {
        let mut value = 1 << class;
        for (n, bit_cdf) in cdf.class_n[..class].iter_mut().enumerate() {
            value |= i32::from(msac.bool_adapt(bit_cdf)) << n;
        }
        value
    };
    let diff = ((integer << 3) | INTEGER_DIFF_LOW_BITS) + 1;
    if negative { -diff } else { diff }
}

/// decode_b's clipping of an IntraBC vector to the decoded part of the
/// tile, outside the current superblock; Err when no such place exists.
pub fn clip_mv(
    mv: Mv,
    block: BlockPosition,
    tile: &TileBounds,
    geometry: &FrameGeometry,
) -> Result<Mv, DecodeError> {
    let (bx, by) = (block.bx as i32, block.by as i32);
    let (bw4, bh4) = (block.bw4 as i32, block.bh4 as i32);
    let mut border_left = tile.col_start as i32 * 4;
    let mut border_top = tile.row_start as i32 * 4;
    if geometry.block_has_chroma(block) {
        if bw4 < 2 && geometry.subsampling_x {
            border_left += 4;
        }
        if bh4 < 2 && geometry.subsampling_y {
            border_top += 4;
        }
    }
    let mut src_left = bx * 4 + (mv.x >> 3);
    let mut src_top = by * 4 + (mv.y >> 3);
    let mut src_right = src_left + bw4 * 4;
    let mut src_bottom = src_top + bh4 * 4;
    let border_right = ((tile.col_end as i32 + (bw4 - 1)) & !(bw4 - 1)) * 4;

    if src_left < border_left {
        src_right += border_left - src_left;
        src_left = border_left;
    } else if src_right > border_right {
        src_left -= src_right - border_right;
        src_right = border_right;
    }
    if src_top < border_top {
        src_bottom += border_top - src_top;
        src_top = border_top;
    }

    let shift = geometry.sb_shift();
    let sbx = (bx >> (4 + shift)) << (6 + shift);
    let sby = (by >> (4 + shift)) << (6 + shift);
    let sb_size = 1 << (6 + shift);
    if src_bottom > sby && src_right > sbx {
        if src_top - border_top >= src_bottom - sby {
            src_top -= src_bottom - sby;
            src_bottom = sby;
        } else if src_left - border_left >= src_right - sbx {
            src_left -= src_right - sbx;
            src_right = sbx;
        }
    }
    if src_bottom > sby + sb_size {
        src_top -= src_bottom - (sby + sb_size);
        src_bottom = sby + sb_size;
    }
    if src_bottom > sby && src_right > sbx {
        return Err(DecodeError::corrupt("AV1: intra block copy overlaps its superblock"));
    }
    Ok(Mv { y: (src_top - by * 4) * 8, x: (src_left - bx * 4) * 8 })
}

/// recon_b_inter's IntraBC prediction of every plane of `block` from
/// already decoded samples of the same frame; `planes` holds Y or Y, U, V.
pub fn predict(planes: &mut [PlaneBuf], block: BlockPosition, mv: Mv, geometry: &FrameGeometry) {
    let luma = PlaneCopy {
        subsampled: (false, false),
        bx: block.bx,
        by: block.by,
        bw4: block.bw4,
        bh4: block.bh4,
    };
    luma.run(&mut planes[0], mv, geometry);
    if !geometry.block_has_chroma(block) {
        return;
    }
    let (ss_x, ss_y) = (geometry.subsampling_x, geometry.subsampling_y);
    // A 4-sample-wide subsampled block predicts the chroma of its pair.
    let chroma = PlaneCopy {
        subsampled: (ss_x, ss_y),
        bx: block.bx & !usize::from(ss_x),
        by: block.by & !usize::from(ss_y),
        bw4: block.bw4 << usize::from(block.bw4 == usize::from(ss_x)),
        bh4: block.bh4 << usize::from(block.bh4 == usize::from(ss_y)),
    };
    for plane in &mut planes[1..3] {
        chroma.run(plane, mv, geometry);
    }
}

/// One plane's part of dav1d's mc(): position and size in 4x4 luma units.
struct PlaneCopy {
    subsampled: (bool, bool),
    bx: usize,
    by: usize,
    bw4: usize,
    bh4: usize,
}

impl PlaneCopy {
    fn run(&self, plane: &mut PlaneBuf, mv: Mv, geometry: &FrameGeometry) {
        let (ss_x, ss_y) = (u32::from(self.subsampled.0), u32::from(self.subsampled.1));
        let (h_mul, v_mul) = (4 >> ss_x, 4 >> ss_y);
        let width = self.bw4 * h_mul;
        let height = self.bh4 * v_mul;
        let mx = (mv.x & (15 >> (1 - ss_x))) << (1 - ss_x);
        let my = (mv.y & (15 >> (1 - ss_y))) << (1 - ss_y);
        let source_x = (self.bx * h_mul) as i32 + (mv.x >> (3 + ss_x));
        let source_y = (self.by * v_mul) as i32 + (mv.y >> (3 + ss_y));
        // dav1d's emu_edge clamps reads to the 8-aligned frame.
        let limit_x = ((geometry.width4 * 4) >> ss_x) as i32 - 1;
        let limit_y = ((geometry.height4 * 4) >> ss_y) as i32 - 1;
        let sample = |x: usize, y: usize| {
            let px = (source_x + x as i32).clamp(0, limit_x) as usize;
            let py = (source_y + y as i32).clamp(0, limit_y) as usize;
            i32::from(plane.get(px, py))
        };
        let filtered = bilinear(width, height, mx, my, geometry.bit_depth, sample);
        let (dst_x, dst_y) = ((self.bx >> ss_x) * 4, (self.by >> ss_y) * 4);
        for (y, row) in filtered.chunks_exact(width).enumerate() {
            let start = (dst_y + y) * plane.stride + dst_x;
            plane.data[start..start + width].copy_from_slice(row);
        }
    }
}

/// dav1d's put_bilin_c: `mx`/`my` are 1/16-sample fractions and `sample`
/// reads the reference relative to the block's integer position.
fn bilinear(
    width: usize,
    height: usize,
    mx: i32,
    my: i32,
    bit_depth: u8,
    sample: impl Fn(usize, usize) -> i32,
) -> Vec<u16> {
    let pixel_max = (1 << bit_depth) - 1;
    let intermediate_bits = if bit_depth == 8 { 4 } else { 14 - i32::from(bit_depth) };
    let rounded = |value: i32, shift: i32| (value + ((1 << shift) >> 1)) >> shift;
    let blend = |a: i32, b: i32, fraction: i32| FILTER_UNIT * a + fraction * (b - a);
    let horizontal = |x: usize, y: usize| {
        rounded(blend(sample(x, y), sample(x + 1, y), mx), 4 - intermediate_bits)
    };
    let mut out = Vec::with_capacity(width * height);
    for y in 0..height {
        for x in 0..width {
            let value = match (mx != 0, my != 0) {
                (true, true) => {
                    let mixed = blend(horizontal(x, y), horizontal(x, y + 1), my);
                    rounded(mixed, 4 + intermediate_bits)
                }
                (true, false) => rounded(horizontal(x, y), intermediate_bits),
                (false, true) => rounded(blend(sample(x, y), sample(x, y + 1), my), 4),
                (false, false) => sample(x, y),
            };
            out.push(value.clamp(0, pixel_max) as u16);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry(width: usize, height: usize, chroma: bool) -> FrameGeometry {
        FrameGeometry::new(width, height, chroma, (true, true), 8, false)
    }

    fn tile(geometry: &FrameGeometry) -> TileBounds {
        TileBounds {
            col_start: 0,
            col_end: geometry.width4,
            row_start: 0,
            row_end: geometry.height4,
        }
    }

    fn ramp(width: usize, height: usize) -> PlaneBuf {
        let mut plane = PlaneBuf::new(width, height);
        for (i, v) in plane.data.iter_mut().enumerate() {
            *v = (i % 251) as u16;
        }
        plane
    }

    #[test]
    fn integer_vectors_copy_exactly() {
        let geometry = geometry(128, 64, false);
        let mut planes = [ramp(128, 64)];
        let block = BlockPosition { bx: 20, by: 2, bw4: 2, bh4: 4 };
        let mv = Mv { y: -8 * 8, x: -64 * 8 };
        predict(&mut planes, block, mv, &geometry);
        let original = ramp(128, 64);
        for y in 0..16 {
            for x in 0..8 {
                assert_eq!(planes[0].get(80 + x, 8 + y), original.get(16 + x, y));
            }
        }
    }

    #[test]
    fn odd_luma_vectors_average_chroma() {
        let geometry = geometry(128, 64, true);
        let mut planes = [ramp(128, 64), ramp(64, 32), ramp(64, 32)];
        let block = BlockPosition { bx: 20, by: 0, bw4: 2, bh4: 2 };
        predict(&mut planes, block, Mv { y: 0, x: -8 * 33 }, &geometry);
        let original = ramp(64, 32);
        // 33 luma samples left is 16.5 chroma samples: a rounded average.
        for x in 0..4 {
            let (a, b) = (original.get(23 + x, 0), original.get(24 + x, 0));
            assert_eq!(planes[1].get(40 + x, 0), (a + b).div_ceil(2));
        }
    }

    #[test]
    fn clipping_moves_out_of_the_current_superblock() {
        let geometry = geometry(256, 256, false);
        let tile = tile(&geometry);
        // Second superblock row: a vector into the current superblock moves up.
        let block = BlockPosition { bx: 20, by: 20, bw4: 4, bh4: 4 };
        let clipped = clip_mv(Mv { y: -8 * 8, x: 0 }, block, &tile, &geometry).unwrap();
        assert_eq!(clipped, Mv { y: -(16 + 16) * 8, x: 0 });
        // First superblock of the frame: nowhere left to copy from.
        let first = BlockPosition { bx: 4, by: 4, bw4: 4, bh4: 4 };
        assert!(clip_mv(Mv { y: -8 * 8, x: 0 }, first, &tile, &geometry).is_err());
    }

    #[test]
    fn reference_comes_from_a_neighbour_or_the_default() {
        let geometry = geometry(256, 256, false);
        let tile = tile(&geometry);
        let mut field = MotionField::new(&geometry);
        let block = BlockPosition { bx: 20, by: 20, bw4: 2, bh4: 2 };
        assert_eq!(field.reference_mv(block, 0, &tile, false), Mv { y: -512, x: 0 });
        let top = BlockPosition { bx: 0, by: 2, bw4: 2, bh4: 2 };
        assert_eq!(field.reference_mv(top, 0, &tile, false), Mv { y: 0, x: -2560 });

        let neighbour = BlockPosition { bx: 18, by: 20, bw4: 2, bh4: 2 };
        field.store_intrabc(neighbour, Mv { y: -128, x: -64 });
        field.store_intra(BlockPosition { bx: 20, by: 18, bw4: 2, bh4: 2 });
        assert_eq!(field.reference_mv(block, 0, &tile, false), Mv { y: -128, x: -64 });
    }

    #[test]
    fn residuals_keep_whole_sample_vectors() {
        let data = [0x9C, 0x31, 0xE5, 0x07, 0x6A, 0xD2, 0x48, 0xBF, 0x13, 0x7E, 0xA0, 0x55];
        let mut msac = Msac::new(&data, false);
        let mut cdf = MvCdf::default();
        for _ in 0..8 {
            let mv = read_mv_residual(&mut msac, &mut cdf, Mv { y: -64, x: 8 });
            assert_eq!((mv.y % 8, mv.x % 8), (0, 0));
        }
    }
}
