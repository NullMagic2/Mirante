//! Module: mirante_format_avif::av1::cdef
//! Purpose: AV1 constrained directional enhancement filter (spec 7.15).
//! Created: 2026-12-06
//! Architecture: Runs after deblock.rs on 8x8 luma blocks (and the matching
//! chroma blocks). Every tap reads the deblocked input, never filtered output,
//! so the caller keeps that copy (loop restoration needs it too). Block walk
//! follows dav1d's cdef_apply_tmpl.c, arithmetic its cdef_tmpl.c.

use mirante_core::DecodeError;

use super::deblock::{FrameFormat, MI_SIZE, MiGrid, check_frame};
use super::types::PlaneBuf;

/// CDEF works on 8x8 luma blocks: two mi units per side.
const BLOCK_MI: usize = 2;
const BLOCK_SIZE: usize = BLOCK_MI * MI_SIZE;
/// cdef_idx is coded once per 64x64 luma area (16 mi units).
const INDEX_AREA_MI: usize = 16;
/// Taps reach two samples away from the filtered one.
const TAP_REACH: usize = 2;
const DIRECTIONS: usize = 8;
/// Cdef_Directions: (dy, dx) of the near and far tap for each direction.
const DIRECTION_TAPS: [[(isize, isize); 2]; DIRECTIONS] = [
    [(-1, 1), (-2, 2)],
    [(0, 1), (-1, 2)],
    [(0, 1), (0, 2)],
    [(0, 1), (1, 2)],
    [(1, 1), (2, 2)],
    [(1, 0), (2, 1)],
    [(1, 0), (2, 0)],
    [(1, 0), (2, -1)],
];
/// Chroma direction for each luma direction in 4:2:2, whose samples are twice
/// as tall as wide.
const DIRECTION_422: [usize; DIRECTIONS] = [7, 0, 2, 4, 5, 6, 6, 6];
/// Coded secondary strength 3 means 4.
const SECONDARY_THREE: u32 = 3;
const SECONDARY_FOUR: i32 = 4;
/// Primary strength is the coded value's top 4 bits, secondary its low 2.
const SECONDARY_BITS: u32 = 2;
const SECONDARY_MASK: u32 = 3;
/// Direction search: per-line weights (840 / line length) and the full-line
/// weight 105, as in cdef_find_dir_c.
const DIVISORS: [u32; 7] = [840, 420, 280, 210, 168, 140, 120];
const FULL_LINE_WEIGHT: u32 = 105;
const VARIANCE_SHIFT: u32 = 10;
const SAMPLE_CENTER: i32 = 128;

/// Frame-level CDEF parameters plus the per-64x64 index.
#[derive(Clone, Copy, Debug)]
pub struct CdefParams<'a> {
    /// cdef_damping_minus_3 + 3.
    pub damping: u32,
    /// Per cdef index: (primary << 2) | coded secondary, as in the header.
    pub y_strengths: &'a [u32],
    pub uv_strengths: &'a [u32],
    /// One entry per 64x64 luma area, row-major, MiCols.div_ceil(16) per row;
    /// -1 where no cdef_idx was coded (every block in the area skipped).
    pub cdef_index: &'a [i8],
}

/// Strengths scaled to the sample depth for one plane type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Strength {
    primary: i32,
    secondary: i32,
}

impl Strength {
    fn from_coded(coded: u32, depth_shift: u32) -> Self {
        let secondary = coded & SECONDARY_MASK;
        let secondary =
            if secondary == SECONDARY_THREE { SECONDARY_FOUR } else { secondary as i32 };
        Self {
            primary: ((coded >> SECONDARY_BITS) as i32) << depth_shift,
            secondary: secondary << depth_shift,
        }
    }
}

/// Which neighbours of an 8x8 block lie inside the mi-aligned frame.
#[derive(Clone, Copy, Debug)]
struct Edges {
    top: bool,
    bottom: bool,
    left: bool,
    right: bool,
}

/// Parameters of one block filter call.
#[derive(Clone, Copy, Debug)]
struct BlockFilter {
    primary: i32,
    secondary: i32,
    direction: usize,
    damping: i32,
    depth_shift: u32,
}

/// One block's place in its plane: top-left sample and size.
#[derive(Clone, Copy, Debug)]
struct BlockArea {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

/// Applies CDEF. `planes` must hold the same samples as `deblocked` on entry
/// and receives the result; both cover MiCols x MiRows units.
pub fn cdef(
    deblocked: &[PlaneBuf],
    planes: &mut [PlaneBuf],
    mi: &MiGrid,
    format: &FrameFormat,
    params: &CdefParams,
) -> Result<(), DecodeError> {
    check_frame(deblocked, mi, format)?;
    check_frame(planes, mi, format)?;
    if deblocked.len() != planes.len() || deblocked.is_empty() {
        return Err(DecodeError::corrupt("AV1 CDEF plane count mismatch"));
    }
    let index_cols = mi.cols.div_ceil(INDEX_AREA_MI);
    if params.cdef_index.len() < index_cols * mi.rows.div_ceil(INDEX_AREA_MI) {
        return Err(DecodeError::corrupt("AV1 CDEF index map too small"));
    }
    let depth_shift = format.bit_depth - 8;
    let damping = (params.damping + depth_shift) as i32;
    let has_chroma = planes.len() == 3;
    let is_422 = format.subsampling_x && !format.subsampling_y;

    for row in (0..mi.rows).step_by(BLOCK_MI) {
        for col in (0..mi.cols).step_by(BLOCK_MI) {
            let index = params.cdef_index[(row / INDEX_AREA_MI) * index_cols + col / INDEX_AREA_MI];
            let Ok(index) = usize::try_from(index) else { continue };
            let (Some(&y_coded), Some(&uv_coded)) =
                (params.y_strengths.get(index), params.uv_strengths.get(index))
            else {
                return Err(DecodeError::corrupt("AV1 cdef_idx out of range"));
            };
            if (y_coded == 0 && uv_coded == 0) || block_is_skipped(mi, row, col) {
                continue;
            }
            let edges = Edges {
                top: row > 0,
                bottom: row + BLOCK_MI < mi.rows,
                left: col > 0,
                right: col + BLOCK_MI < mi.cols,
            };
            let y_strength = Strength::from_coded(y_coded, depth_shift);
            let uv_strength = Strength::from_coded(uv_coded, depth_shift);
            let luma_area = BlockArea {
                x: col * MI_SIZE,
                y: row * MI_SIZE,
                width: BLOCK_SIZE,
                height: BLOCK_SIZE,
            };
            let (direction, variance) = if y_strength.primary != 0 || uv_strength.primary != 0 {
                find_direction(&deblocked[0], luma_area.x, luma_area.y, depth_shift)
            } else {
                (0, 0)
            };

            let (luma_primary, luma_direction) = if y_strength.primary != 0 {
                (adjust_strength(y_strength.primary, variance), direction)
            } else {
                (0, 0)
            };
            if luma_primary != 0 || y_strength.secondary != 0 {
                let filter = BlockFilter {
                    primary: luma_primary,
                    secondary: y_strength.secondary,
                    direction: luma_direction,
                    damping,
                    depth_shift,
                };
                filter_block(&deblocked[0], &mut planes[0], luma_area, &filter, edges);
            }

            if !has_chroma || uv_coded == 0 {
                continue;
            }
            let chroma_direction = match (uv_strength.primary, is_422) {
                (0, _) => 0,
                (_, true) => DIRECTION_422[direction],
                (_, false) => direction,
            };
            let (ss_x, ss_y) = format.plane_shifts(1);
            let chroma_area = BlockArea {
                x: luma_area.x >> ss_x,
                y: luma_area.y >> ss_y,
                width: BLOCK_SIZE >> ss_x,
                height: BLOCK_SIZE >> ss_y,
            };
            let filter = BlockFilter {
                primary: uv_strength.primary,
                secondary: uv_strength.secondary,
                direction: chroma_direction,
                damping: damping - 1,
                depth_shift,
            };
            for plane in 1..3 {
                filter_block(&deblocked[plane], &mut planes[plane], chroma_area, &filter, edges);
            }
        }
    }
    Ok(())
}

/// An 8x8 block is left alone when all four of its mi units were skipped.
fn block_is_skipped(mi: &MiGrid, row: usize, col: usize) -> bool {
    (row..(row + BLOCK_MI).min(mi.rows))
        .all(|r| (col..(col + BLOCK_MI).min(mi.cols)).all(|c| mi.get(r, c).skip))
}

fn floor_log2(value: u32) -> u32 {
    31 - value.leading_zeros()
}

/// Scales the luma primary strength by the block's directional variance.
fn adjust_strength(strength: i32, variance: u32) -> i32 {
    if variance == 0 {
        return 0;
    }
    let step = if variance >> 6 != 0 { floor_log2(variance >> 6).min(12) as i32 } else { 0 };
    (strength * (4 + step) + 8) >> 4
}

/// cdef_find_dir_c: the dominant direction of an 8x8 luma block and how
/// strongly it dominates the orthogonal one.
fn find_direction(plane: &PlaneBuf, x0: usize, y0: usize, depth_shift: u32) -> (usize, u32) {
    let mut lines_hv = [[0i32; 8]; 2];
    let mut lines_diag = [[0i32; 15]; 2];
    let mut lines_alt = [[0i32; 11]; 4];
    for y in 0..BLOCK_SIZE {
        for x in 0..BLOCK_SIZE {
            let px = (i32::from(plane.get(x0 + x, y0 + y)) >> depth_shift) - SAMPLE_CENTER;
            lines_diag[0][y + x] += px;
            lines_alt[0][y + (x >> 1)] += px;
            lines_hv[0][y] += px;
            lines_alt[1][3 + y - (x >> 1)] += px;
            lines_diag[1][7 + y - x] += px;
            lines_alt[2][3 - (y >> 1) + x] += px;
            lines_hv[1][x] += px;
            lines_alt[3][(y >> 1) + x] += px;
        }
    }
    let square = |value: i32| (value * value) as u32;

    let mut cost = [0u32; DIRECTIONS];
    cost[2] = lines_hv[0].iter().map(|&s| square(s)).sum::<u32>() * FULL_LINE_WEIGHT;
    cost[6] = lines_hv[1].iter().map(|&s| square(s)).sum::<u32>() * FULL_LINE_WEIGHT;
    for (diag, direction) in [(0, 0), (1, 4)] {
        let lines = &lines_diag[diag];
        for (n, &divisor) in DIVISORS.iter().enumerate() {
            cost[direction] += (square(lines[n]) + square(lines[14 - n])) * divisor;
        }
        cost[direction] += square(lines[7]) * FULL_LINE_WEIGHT;
    }
    for (n, lines) in lines_alt.iter().enumerate() {
        let direction = n * 2 + 1;
        cost[direction] = lines[3..8].iter().map(|&s| square(s)).sum::<u32>() * FULL_LINE_WEIGHT;
        for m in 0..3 {
            cost[direction] += (square(lines[m]) + square(lines[10 - m])) * DIVISORS[2 * m + 1];
        }
    }

    let mut best = 0;
    for direction in 1..DIRECTIONS {
        if cost[direction] > cost[best] {
            best = direction;
        }
    }
    (best, (cost[best] - cost[best ^ 4]) >> VARIANCE_SHIFT)
}

/// Clamps a sample difference towards zero once it exceeds the strength.
fn constrain(diff: i32, threshold: i32, shift: u32) -> i32 {
    let magnitude = diff.abs();
    let limited = magnitude.min((threshold - (magnitude >> shift)).max(0));
    if diff < 0 { -limited } else { limited }
}

/// cdef_filter_block_c for one block. Taps outside the available area (the
/// frame's mi edges) are ignored, as dav1d's large padding value makes them.
fn filter_block(
    source: &PlaneBuf,
    target: &mut PlaneBuf,
    area: BlockArea,
    filter: &BlockFilter,
    edges: Edges,
) {
    let reach_before = |available: bool| if available { TAP_REACH } else { 0 };
    let x_start = area.x - reach_before(edges.left);
    let x_end = area.x + area.width + reach_before(edges.right);
    let y_start = area.y - reach_before(edges.top);
    let y_end = area.y + area.height + reach_before(edges.bottom);
    let sample = |x: usize, y: usize, (dy, dx): (isize, isize)| {
        let tap_x = x.checked_add_signed(dx).filter(|&v| v >= x_start && v < x_end)?;
        let tap_y = y.checked_add_signed(dy).filter(|&v| v >= y_start && v < y_end)?;
        Some(i32::from(source.get(tap_x, tap_y)))
    };

    let primary_tap = 4 - ((filter.primary >> filter.depth_shift) & 1);
    let primary_shift = if filter.primary != 0 {
        (filter.damping - floor_log2(filter.primary as u32) as i32).max(0) as u32
    } else {
        0
    };
    let secondary_shift = if filter.secondary != 0 {
        (filter.damping - floor_log2(filter.secondary as u32) as i32).max(0) as u32
    } else {
        0
    };
    let secondary_directions =
        [(filter.direction + 2) % DIRECTIONS, (filter.direction + 6) % DIRECTIONS];

    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            let px = i32::from(source.get(x, y));
            let mut sum = 0;
            let mut min = px;
            let mut max = px;
            let mut add_tap = |offset: (isize, isize), weight: i32, threshold: i32, shift: u32| {
                for (dy, dx) in [offset, (-offset.0, -offset.1)] {
                    if let Some(value) = sample(x, y, (dy, dx)) {
                        sum += weight * constrain(value - px, threshold, shift);
                        min = min.min(value);
                        max = max.max(value);
                    }
                }
            };
            // Near taps weigh 4 (even primary strength) or 3, and 2 for secondary;
            // far taps 2 or 3, and 1.
            let tap_weights = [(primary_tap, 2), ((primary_tap & 3) | 2, 1)];
            for (distance, (primary_weight, secondary_weight)) in
                tap_weights.into_iter().enumerate()
            {
                if filter.primary != 0 {
                    let offset = DIRECTION_TAPS[filter.direction][distance];
                    add_tap(offset, primary_weight, filter.primary, primary_shift);
                }
                if filter.secondary != 0 {
                    for direction in secondary_directions {
                        let offset = DIRECTION_TAPS[direction][distance];
                        add_tap(offset, secondary_weight, filter.secondary, secondary_shift);
                    }
                }
            }
            let value = px + ((sum - i32::from(sum < 0) + 8) >> 4);
            // With a single strength the result provably stays in range, so
            // dav1d only clamps when both apply.
            let value = if filter.primary != 0 && filter.secondary != 0 {
                value.clamp(min, max)
            } else {
                value
            };
            target.set(x, y, value as u16);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::av1::deblock::MiInfo;

    fn format(size: usize, bit_depth: u32) -> FrameFormat {
        FrameFormat {
            width: size,
            height: size,
            subsampling_x: true,
            subsampling_y: true,
            bit_depth,
        }
    }

    fn frame(size: usize, value: u16) -> Vec<PlaneBuf> {
        let mut planes = vec![
            PlaneBuf::new(size, size),
            PlaneBuf::new(size / 2, size / 2),
            PlaneBuf::new(size / 2, size / 2),
        ];
        for plane in &mut planes {
            plane.data.fill(value);
        }
        planes
    }

    fn grid(size: usize, skip: bool) -> MiGrid {
        let mut mi = MiGrid::new(size / MI_SIZE, size / MI_SIZE);
        mi.fill_block(0, 0, mi.cols, mi.rows, MiInfo { skip, ..MiInfo::default() });
        mi
    }

    fn params<'a>(y: &'a [u32], uv: &'a [u32]) -> CdefParams<'a> {
        CdefParams { damping: 3, y_strengths: y, uv_strengths: uv, cdef_index: &[0] }
    }

    #[test]
    fn flat_frame_is_unchanged() {
        let deblocked = frame(16, 512);
        let mut planes = deblocked.clone();
        let strengths = params(&[(9 << 2) | 3], &[(5 << 2) | 1]);
        cdef(&deblocked, &mut planes, &grid(16, false), &format(16, 10), &strengths).unwrap();
        assert_eq!(planes, deblocked);
    }

    #[test]
    fn secondary_three_acts_as_four() {
        let mut deblocked = frame(8, 100);
        deblocked[0].set(3, 3, 104);
        let mut planes = deblocked.clone();
        cdef(&deblocked, &mut planes, &grid(8, false), &format(8, 8), &params(&[3], &[0])).unwrap();
        // Eight secondary taps each constrain -4 to -2 (weights 2,2,2,2,1,1,1,1);
        // with strength 3 they would give -1 and the sum would round to -1.
        assert_eq!(planes[0].get(3, 3), 102);
        assert_eq!(planes[0].get(4, 3), 100);
    }

    #[test]
    fn skipped_blocks_are_unchanged() {
        let mut deblocked = frame(8, 100);
        deblocked[0].set(3, 3, 104);
        let mut planes = deblocked.clone();
        cdef(&deblocked, &mut planes, &grid(8, true), &format(8, 8), &params(&[3], &[0])).unwrap();
        assert_eq!(planes, deblocked);
    }

    #[test]
    fn direction_of_stripes() {
        let mut vertical = PlaneBuf::new(8, 8);
        let mut horizontal = PlaneBuf::new(8, 8);
        for y in 0..8 {
            for x in 0..8 {
                vertical.set(x, y, if x < 4 { 20 } else { 230 });
                horizontal.set(x, y, if y < 4 { 20 } else { 230 });
            }
        }
        assert_eq!(find_direction(&vertical, 0, 0, 0).0, 6);
        assert_eq!(find_direction(&horizontal, 0, 0, 0).0, 2);
    }
}
