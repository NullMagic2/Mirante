//! Module: mirante_format_avif::av1::deblock
//! Purpose: AV1 deblocking loop filter over a reconstructed key frame.
//! Created: 2026-12-06
//! Architecture: The block decoder fills a MiGrid (one MiInfo per 4x4 luma
//! unit). deblock() filters every transform edge of each plane, all vertical
//! edges first, then all horizontal ones (spec 7.14). Edge selection follows
//! dav1d's lf_mask.c/lf_apply_tmpl.c, sample arithmetic its loopfilter_tmpl.c.

use mirante_core::DecodeError;

use super::obu::FrameHeader;
use super::types::{PlaneBuf, TX_DIMENSIONS};

/// Luma samples per side of one mode-info unit.
pub const MI_SIZE: usize = 4;
/// Lines filtered per edge segment: one 4x4 unit.
const EDGE_LINES: usize = 4;
const MAX_FILTER_LEVEL: usize = 63;
/// Samples read on each side of an edge by the widest (16) filter.
const MAX_REACH: usize = 7;
/// Filter lengths (dav1d's `wd`) by min(log2 tx width in 4-units, 2) for luma
/// and by "tx wider than 4" for chroma.
const LUMA_LENGTHS: [usize; 3] = [4, 8, 16];
const CHROMA_LENGTHS: [usize; 2] = [4, 6];
/// filter_level slots used for chroma planes 1 and 2 (both edge directions).
const U_LEVEL: usize = 2;
const V_LEVEL: usize = 3;
/// Above this base level the reference delta counts double.
const DOUBLE_DELTA_LEVEL: i32 = 32;

/// What the loop filters need to know about one 4x4 luma unit of a key frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MiInfo {
    /// Luma transform size (types.rs numbering) of the block covering the unit.
    pub tx_y: u8,
    /// Chroma transform size of that block (only read on chroma-owning units).
    pub tx_uv: u8,
    /// The block's coded skip flag (no residual); used by CDEF only.
    pub skip: bool,
    /// Final levels 0..=63 for luma vertical edges, luma horizontal edges, U, V,
    /// after segment and delta-lf adjustments (0 disables the edge).
    pub filter_level: [u8; 4],
}

/// Mode info for every 4x4 luma unit of the frame, row-major.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MiGrid {
    pub cols: usize,
    pub rows: usize,
    units: Vec<MiInfo>,
}

impl MiGrid {
    /// `cols`/`rows` are the spec's MiCols/MiRows (always even).
    pub fn new(cols: usize, rows: usize) -> Self {
        Self { cols, rows, units: vec![MiInfo::default(); cols * rows] }
    }

    pub fn get(&self, row: usize, col: usize) -> &MiInfo {
        &self.units[row * self.cols + col]
    }

    /// Stores `info` for a block of `w4` x `h4` units, clipped to the grid.
    pub fn fill_block(&mut self, row: usize, col: usize, w4: usize, h4: usize, info: MiInfo) {
        for unit_row in row..(row + h4).min(self.rows) {
            let start = unit_row * self.cols;
            let end = start + (col + w4).min(self.cols);
            self.units[start + col.min(self.cols)..end].fill(info);
        }
    }

    /// The unit whose block carries a chroma 4x4 unit: with subsampling the
    /// chroma of a 2x2 (or 2x1) group belongs to its last luma block.
    pub fn chroma_owner(
        &self,
        chroma_row: usize,
        chroma_col: usize,
        format: &FrameFormat,
    ) -> &MiInfo {
        let ss_x = usize::from(format.subsampling_x);
        let ss_y = usize::from(format.subsampling_y);
        let row = ((chroma_row << ss_y) | ss_y).min(self.rows - 1);
        let col = ((chroma_col << ss_x) | ss_x).min(self.cols - 1);
        self.get(row, col)
    }
}

/// dav1d_calc_lf_values restricted to intra blocks: the levels of one block
/// for MiInfo::filter_level. `delta_lf` is the tile's running delta_lf
/// (only [0] is used unless delta_lf_multi); pass zeros without delta_lf_present.
pub fn filter_levels(header: &FrameHeader, segment_id: usize, delta_lf: [i8; 4]) -> [u8; 4] {
    if header.filter_level[0] == 0 && header.filter_level[1] == 0 {
        return [0; 4];
    }
    let segment_deltas =
        if header.segmentation { header.segments[segment_id].delta_lf } else { [0; 4] };
    let reference_delta = header.mode_ref_delta_enabled.then_some(header.intra_ref_delta);
    let mut levels = [0; 4];
    for (slot, level) in levels.iter_mut().enumerate() {
        let base = header.filter_level[slot] as i32;
        // Chroma with a zero frame level stays off whatever the deltas.
        if slot >= U_LEVEL && base == 0 {
            continue;
        }
        let running_delta = i32::from(delta_lf[if header.delta_lf_multi { slot } else { 0 }]);
        *level = block_level(base, running_delta, segment_deltas[slot], reference_delta);
    }
    levels
}

/// calc_lf_value for the intra reference frame.
fn block_level(
    base: i32,
    running_delta: i32,
    segment_delta: i32,
    reference_delta: Option<i32>,
) -> u8 {
    let max = MAX_FILTER_LEVEL as i32;
    let level = ((base + running_delta).clamp(0, max) + segment_delta).clamp(0, max);
    let level = match reference_delta {
        Some(delta) => {
            let shift = u32::from(level >= DOUBLE_DELTA_LEVEL);
            (level + delta * (1 << shift)).clamp(0, max)
        }
        None => level,
    };
    level as u8
}

/// Picture size in luma samples, chroma subsampling and sample depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameFormat {
    pub width: usize,
    pub height: usize,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub bit_depth: u32,
}

impl FrameFormat {
    /// Subsampling shifts of plane `plane` (0 for luma).
    pub fn plane_shifts(&self, plane: usize) -> (usize, usize) {
        if plane == 0 {
            (0, 0)
        } else {
            (usize::from(self.subsampling_x), usize::from(self.subsampling_y))
        }
    }
}

/// Checks that the grid covers the picture and every plane covers the grid,
/// since filters read reconstructed samples up to the mi-aligned frame size.
pub fn check_frame(
    planes: &[PlaneBuf],
    mi: &MiGrid,
    format: &FrameFormat,
) -> Result<(), DecodeError> {
    if mi.cols * MI_SIZE < format.width || mi.rows * MI_SIZE < format.height || mi.units.is_empty()
    {
        return Err(DecodeError::corrupt("AV1 mode info smaller than the picture"));
    }
    if !(8..=12).contains(&format.bit_depth) {
        return Err(DecodeError::unsupported("AV1 bit depth"));
    }
    for (index, plane) in planes.iter().enumerate() {
        let (ss_x, ss_y) = format.plane_shifts(index);
        let width = (mi.cols * MI_SIZE) >> ss_x;
        let height = (mi.rows * MI_SIZE) >> ss_y;
        if plane.width < width || plane.height < height || plane.stride < plane.width {
            return Err(DecodeError::corrupt("AV1 plane smaller than the mode info area"));
        }
        if plane.data.len() < (plane.height - 1) * plane.stride + plane.width {
            return Err(DecodeError::corrupt("AV1 plane buffer too short"));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EdgeDirection {
    /// An edge between columns, filtered across horizontally.
    Vertical,
    /// An edge between rows, filtered across vertically.
    Horizontal,
}

/// 8-bit thresholds for one filter level: edge (E), interior (I), high edge
/// variance (H).
#[derive(Clone, Copy, Debug, Default)]
struct LevelLimits {
    edge: i32,
    interior: i32,
    variance: i32,
}

/// dav1d_calc_eih: sharpness lowers the interior limit.
fn level_limits(sharpness: u32) -> [LevelLimits; MAX_FILTER_LEVEL + 1] {
    let sharpness = sharpness as i32;
    let mut table = [LevelLimits::default(); MAX_FILTER_LEVEL + 1];
    for (level, limits) in table.iter_mut().enumerate() {
        let level = level as i32;
        let mut limit = level;
        if sharpness > 0 {
            limit >>= (sharpness + 3) >> 2;
            limit = limit.min(9 - sharpness);
        }
        let limit = limit.max(1);
        *limits =
            LevelLimits { edge: 2 * (level + 2) + limit, interior: limit, variance: level >> 4 };
    }
    table
}

/// Deblocks a key frame in place. `planes` holds Y (and U, V unless
/// monochrome), each covering MiCols x MiRows units of reconstruction.
pub fn deblock(
    planes: &mut [PlaneBuf],
    mi: &MiGrid,
    format: &FrameFormat,
    sharpness: u32,
) -> Result<(), DecodeError> {
    check_frame(planes, mi, format)?;
    let limits = level_limits(sharpness);
    let luma_cols = format.width.div_ceil(MI_SIZE);
    let luma_rows = format.height.div_ceil(MI_SIZE);
    for (index, plane) in planes.iter_mut().enumerate() {
        let (ss_x, ss_y) = format.plane_shifts(index);
        let cols = (luma_cols + ss_x) >> ss_x;
        let rows = (luma_rows + ss_y) >> ss_y;
        for direction in [EdgeDirection::Vertical, EdgeDirection::Horizontal] {
            for row in 0..rows {
                for col in 0..cols {
                    let unit = PlaneUnit { plane: index, row, col };
                    if let Some(edge) = edge_at(unit, direction, mi, format) {
                        let limits = limits[usize::from(edge.level).min(MAX_FILTER_LEVEL)];
                        let x = col * MI_SIZE;
                        let y = row * MI_SIZE;
                        filter_edge(plane, x, y, direction, edge.length, limits, format.bit_depth);
                    }
                }
            }
        }
    }
    Ok(())
}

/// A 4x4 unit in the sample grid of one plane.
#[derive(Clone, Copy, Debug)]
struct PlaneUnit {
    plane: usize,
    row: usize,
    col: usize,
}

struct Edge {
    level: u8,
    length: usize,
}

fn unit_info<'a>(unit: PlaneUnit, mi: &'a MiGrid, format: &FrameFormat) -> &'a MiInfo {
    if unit.plane == 0 {
        mi.get(unit.row, unit.col)
    } else {
        mi.chroma_owner(unit.row, unit.col, format)
    }
}

/// The edge on the left (vertical) or top (horizontal) side of `unit`, if it
/// is a transform edge inside the frame with a non-zero level.
fn edge_at(
    unit: PlaneUnit,
    direction: EdgeDirection,
    mi: &MiGrid,
    format: &FrameFormat,
) -> Option<Edge> {
    let previous = match direction {
        EdgeDirection::Vertical => PlaneUnit { col: unit.col.checked_sub(1)?, ..unit },
        EdgeDirection::Horizontal => PlaneUnit { row: unit.row.checked_sub(1)?, ..unit },
    };
    let current_info = unit_info(unit, mi, format);
    let previous_info = unit_info(previous, mi, format);
    let tx_of = |info: &MiInfo| {
        let tx = if unit.plane == 0 { info.tx_y } else { info.tx_uv };
        TX_DIMENSIONS[usize::from(tx)]
    };
    let current_tx = tx_of(current_info);
    let previous_tx = tx_of(previous_info);
    // Transforms tile their aligned block, so a unit starts one exactly when
    // its position is a multiple of the transform size.
    let (position, span, log2, previous_log2) = match direction {
        EdgeDirection::Vertical => (unit.col, current_tx.w, current_tx.lw, previous_tx.lw),
        EdgeDirection::Horizontal => (unit.row, current_tx.h, current_tx.lh, previous_tx.lh),
    };
    if position % usize::from(span) != 0 {
        return None;
    }
    let length = if unit.plane == 0 {
        LUMA_LENGTHS[usize::from(log2.min(previous_log2).min(2))]
    } else {
        CHROMA_LENGTHS[usize::from(log2.min(previous_log2).min(1))]
    };
    let slot = match (unit.plane, direction) {
        (0, EdgeDirection::Vertical) => 0,
        (0, EdgeDirection::Horizontal) => 1,
        (1, _) => U_LEVEL,
        _ => V_LEVEL,
    };
    let own_level = current_info.filter_level[slot];
    let level = if own_level != 0 { own_level } else { previous_info.filter_level[slot] };
    (level != 0).then_some(Edge { level, length })
}

/// Thresholds scaled to the sample depth.
#[derive(Clone, Copy, Debug)]
struct EdgeThresholds {
    edge: i32,
    interior: i32,
    variance: i32,
    flat: i32,
    depth_shift: u32,
    max_sample: i32,
}

/// Samples read across the edge by a filter of `length`.
fn reach(length: usize) -> usize {
    match length {
        4 => 2,
        6 => 3,
        8 => 4,
        _ => MAX_REACH,
    }
}

/// Filters the 4 lines of one edge segment whose first q0 sample is (x, y).
fn filter_edge(
    plane: &mut PlaneBuf,
    x: usize,
    y: usize,
    direction: EdgeDirection,
    length: usize,
    limits: LevelLimits,
    bit_depth: u32,
) {
    let depth_shift = bit_depth - 8;
    let thresholds = EdgeThresholds {
        edge: limits.edge << depth_shift,
        interior: limits.interior << depth_shift,
        variance: limits.variance << depth_shift,
        flat: 1 << depth_shift,
        depth_shift,
        max_sample: (1 << bit_depth) - 1,
    };
    let (line_step, tap_step) = match direction {
        EdgeDirection::Vertical => (plane.stride, 1),
        EdgeDirection::Horizontal => (1, plane.stride),
    };
    let reach = reach(length);
    let origin = y * plane.stride + x;
    for line in 0..EDGE_LINES {
        let first = origin + line * line_step - reach * tap_step;
        // taps[MAX_REACH - 1 - i] is p_i, taps[MAX_REACH + i] is q_i.
        let mut taps = [0i32; 2 * MAX_REACH];
        for k in 0..2 * reach {
            taps[MAX_REACH - reach + k] = i32::from(plane.data[first + k * tap_step]);
        }
        if filter_line(&mut taps, length, &thresholds) {
            for k in 0..2 * reach {
                plane.data[first + k * tap_step] = taps[MAX_REACH - reach + k] as u16;
            }
        }
    }
}

/// dav1d's loop_filter() for one line; returns whether samples changed.
fn filter_line(taps: &mut [i32; 2 * MAX_REACH], length: usize, t: &EdgeThresholds) -> bool {
    let p = |i: usize| taps[MAX_REACH - 1 - i];
    let q = |i: usize| taps[MAX_REACH + i];
    let (p1, p0, q0, q1) = (p(1), p(0), q(0), q(1));
    let mut mask = (p1 - p0).abs() <= t.interior
        && (q1 - q0).abs() <= t.interior
        && (p0 - q0).abs() * 2 + ((p1 - q1).abs() >> 1) <= t.edge;
    if length > 4 {
        mask &= (p(2) - p1).abs() <= t.interior && (q(2) - q1).abs() <= t.interior;
        if length > 6 {
            mask &= (p(3) - p(2)).abs() <= t.interior && (q(3) - q(2)).abs() <= t.interior;
        }
    }
    if !mask {
        return false;
    }
    let flat_inner = length >= 6
        && (1..=2).all(|i| (p(i) - p0).abs() <= t.flat && (q(i) - q0).abs() <= t.flat)
        && (length < 8 || ((p(3) - p0).abs() <= t.flat && (q(3) - q0).abs() <= t.flat));
    let flat_outer =
        length >= 16 && (4..=6).all(|i| (p(i) - p0).abs() <= t.flat && (q(i) - q0).abs() <= t.flat);

    if length >= 16 && flat_inner && flat_outer {
        let (p6, p5, p4, p3, p2) = (p(6), p(5), p(4), p(3), p(2));
        let (q2, q3, q4, q5, q6) = (q(2), q(3), q(4), q(5), q(6));
        let new = [
            (p6 * 7 + p5 * 2 + p4 * 2 + p3 + p2 + p1 + p0 + q0 + 8) >> 4,
            (p6 * 5 + p5 * 2 + p4 * 2 + p3 * 2 + p2 + p1 + p0 + q0 + q1 + 8) >> 4,
            (p6 * 4 + p5 + p4 * 2 + p3 * 2 + p2 * 2 + p1 + p0 + q0 + q1 + q2 + 8) >> 4,
            (p6 * 3 + p5 + p4 + p3 * 2 + p2 * 2 + p1 * 2 + p0 + q0 + q1 + q2 + q3 + 8) >> 4,
            (p6 * 2 + p5 + p4 + p3 + p2 * 2 + p1 * 2 + p0 * 2 + q0 + q1 + q2 + q3 + q4 + 8) >> 4,
            (p6 + p5 + p4 + p3 + p2 + p1 * 2 + p0 * 2 + q0 * 2 + q1 + q2 + q3 + q4 + q5 + 8) >> 4,
            (p5 + p4 + p3 + p2 + p1 + p0 * 2 + q0 * 2 + q1 * 2 + q2 + q3 + q4 + q5 + q6 + 8) >> 4,
            (p4 + p3 + p2 + p1 + p0 + q0 * 2 + q1 * 2 + q2 * 2 + q3 + q4 + q5 + q6 * 2 + 8) >> 4,
            (p3 + p2 + p1 + p0 + q0 + q1 * 2 + q2 * 2 + q3 * 2 + q4 + q5 + q6 * 3 + 8) >> 4,
            (p2 + p1 + p0 + q0 + q1 + q2 * 2 + q3 * 2 + q4 * 2 + q5 + q6 * 4 + 8) >> 4,
            (p1 + p0 + q0 + q1 + q2 + q3 * 2 + q4 * 2 + q5 * 2 + q6 * 5 + 8) >> 4,
            (p0 + q0 + q1 + q2 + q3 + q4 * 2 + q5 * 2 + q6 * 7 + 8) >> 4,
        ];
        taps[MAX_REACH - 6..MAX_REACH + 6].copy_from_slice(&new);
    } else if length >= 8 && flat_inner {
        let (p3, p2, q2, q3) = (p(3), p(2), q(2), q(3));
        let new = [
            (p3 * 3 + 2 * p2 + p1 + p0 + q0 + 4) >> 3,
            (p3 * 2 + p2 + 2 * p1 + p0 + q0 + q1 + 4) >> 3,
            (p3 + p2 + p1 + 2 * p0 + q0 + q1 + q2 + 4) >> 3,
            (p2 + p1 + p0 + 2 * q0 + q1 + q2 + q3 + 4) >> 3,
            (p1 + p0 + q0 + 2 * q1 + q2 + q3 * 2 + 4) >> 3,
            (p0 + q0 + q1 + 2 * q2 + q3 * 3 + 4) >> 3,
        ];
        taps[MAX_REACH - 3..MAX_REACH + 3].copy_from_slice(&new);
    } else if length == 6 && flat_inner {
        let (p2, q2) = (p(2), q(2));
        let new = [
            (p2 * 3 + 2 * p1 + 2 * p0 + q0 + 4) >> 3,
            (p2 + 2 * p1 + 2 * p0 + 2 * q0 + q1 + 4) >> 3,
            (p1 + 2 * p0 + 2 * q0 + 2 * q1 + q2 + 4) >> 3,
            (p0 + 2 * q0 + 2 * q1 + q2 * 3 + 4) >> 3,
        ];
        taps[MAX_REACH - 2..MAX_REACH + 2].copy_from_slice(&new);
    } else {
        filter_narrow(taps, t);
    }
    true
}

/// The 4-tap filter: moves p0/q0 (and p1/q1 without high edge variance).
fn filter_narrow(taps: &mut [i32; 2 * MAX_REACH], t: &EdgeThresholds) {
    let (p1, p0) = (taps[MAX_REACH - 2], taps[MAX_REACH - 1]);
    let (q0, q1) = (taps[MAX_REACH], taps[MAX_REACH + 1]);
    let diff_min = -128 << t.depth_shift;
    let diff_max = (128 << t.depth_shift) - 1;
    let clip_diff = |value: i32| value.clamp(diff_min, diff_max);
    let clip_sample = |value: i32| value.clamp(0, t.max_sample);
    let high_variance = (p1 - p0).abs() > t.variance || (q1 - q0).abs() > t.variance;
    let outer = if high_variance { clip_diff(p1 - q1) } else { 0 };
    let f = clip_diff(3 * (q0 - p0) + outer);
    let f1 = (f + 4).min(diff_max) >> 3;
    let f2 = (f + 3).min(diff_max) >> 3;
    taps[MAX_REACH - 1] = clip_sample(p0 + f2);
    taps[MAX_REACH] = clip_sample(q0 - f1);
    if !high_variance {
        let f = (f1 + 1) >> 1;
        taps[MAX_REACH - 2] = clip_sample(p1 + f);
        taps[MAX_REACH + 1] = clip_sample(q1 - f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::av1::types::{TX_4X4, TX_16X16};

    fn header(levels: [u32; 4]) -> FrameHeader {
        FrameHeader {
            filter_level: levels,
            intra_ref_delta: 1,
            mode_ref_delta_enabled: true,
            ..FrameHeader::default()
        }
    }

    #[test]
    fn levels_add_the_intra_reference_delta() {
        assert_eq!(filter_levels(&header([10, 40, 0, 5]), 0, [0; 4]), [11, 42, 0, 6]);
        let plain = FrameHeader { mode_ref_delta_enabled: false, ..header([10, 40, 0, 5]) };
        assert_eq!(filter_levels(&plain, 0, [0; 4]), [10, 40, 0, 5]);
    }

    #[test]
    fn levels_are_off_without_luma_levels() {
        assert_eq!(filter_levels(&header([0, 0, 7, 7]), 0, [5; 4]), [0; 4]);
    }

    #[test]
    fn levels_apply_running_and_segment_deltas() {
        let mut segmented = header([20, 20, 20, 20]);
        segmented.segmentation = true;
        segmented.segments[3].delta_lf = [-30, 0, 50, 0];
        // Running deltas clip to 0..=63 before the segment delta is added.
        assert_eq!(filter_levels(&segmented, 3, [50, 9, 9, 9]), [35, 63, 63, 63]);
        segmented.delta_lf_multi = true;
        assert_eq!(filter_levels(&segmented, 3, [-25, 2, 0, -21]), [1, 23, 63, 1]);
    }

    fn frame(width: usize, height: usize) -> FrameFormat {
        FrameFormat { width, height, subsampling_x: false, subsampling_y: false, bit_depth: 8 }
    }

    fn grid(width: usize, height: usize, tx: usize, level: u8) -> MiGrid {
        let mut mi = MiGrid::new(width / MI_SIZE, height / MI_SIZE);
        let info =
            MiInfo { tx_y: tx as u8, tx_uv: tx as u8, skip: false, filter_level: [level; 4] };
        mi.fill_block(0, 0, mi.cols, mi.rows, info);
        mi
    }

    fn step_plane(width: usize, height: usize, edge_x: usize, left: u16, right: u16) -> PlaneBuf {
        let mut plane = PlaneBuf::new(width, height);
        for y in 0..height {
            for x in 0..width {
                plane.set(x, y, if x < edge_x { left } else { right });
            }
        }
        plane
    }

    #[test]
    fn flat_frame_is_unchanged() {
        let mut planes = vec![step_plane(16, 16, 0, 100, 100)];
        let original = planes.clone();
        deblock(&mut planes, &grid(16, 16, TX_4X4, 40), &frame(16, 16), 0).unwrap();
        assert_eq!(planes, original);
    }

    #[test]
    fn narrow_filter_smooths_small_step() {
        let mut planes = vec![step_plane(8, 8, 4, 100, 104)];
        deblock(&mut planes, &grid(8, 8, TX_4X4, 10), &frame(8, 8), 0).unwrap();
        for y in 0..8 {
            let row: Vec<u16> = (0..8).map(|x| planes[0].get(x, y)).collect();
            assert_eq!(row, [100, 100, 101, 101, 102, 103, 104, 104]);
        }
    }

    #[test]
    fn wide_filter_between_large_transforms() {
        let mut planes = vec![step_plane(32, 16, 16, 100, 132)];
        deblock(&mut planes, &grid(32, 16, TX_16X16, 40), &frame(32, 16), 0).unwrap();
        assert_eq!(planes[0].get(15, 5), 114);
        assert_eq!(planes[0].get(16, 5), 118);
        assert_eq!(planes[0].get(9, 5), 100);
        assert_eq!(planes[0].get(22, 5), 132);
    }

    #[test]
    fn zero_level_takes_neighbour_level() {
        let mut planes = vec![step_plane(8, 8, 4, 100, 104)];
        let mut mi = grid(8, 8, TX_4X4, 10);
        let silent = MiInfo { filter_level: [0; 4], ..*mi.get(0, 1) };
        mi.fill_block(0, 1, 1, 2, silent);
        deblock(&mut planes, &mi, &frame(8, 8), 0).unwrap();
        assert_eq!(planes[0].get(4, 0), 102);
    }
}
