//! Module: mirante_format_avif::av1::predict
//! Purpose: Intra prediction: neighbour gathering and every intra kernel,
//! including filter intra, chroma-from-luma and palette.
//! Created: 2026-12-06
//! Architecture: Ported from dav1d's ipred_prepare_tmpl.c and ipred_tmpl.c.
//! Frames are reconstructed whole before loop filtering, so neighbours are
//! read straight from the plane being predicted. Positions and sizes are in
//! samples of that plane; the caller supplies dav1d's availability flags.

use super::types::{
    CFL_PRED, DC_PRED, PAETH_PRED, PlaneBuf, SMOOTH_H_PRED, SMOOTH_PRED, SMOOTH_V_PRED,
    VERT_LEFT_PRED, VERT_PRED,
};

/// Longest edge a kernel reads on each side of the top-left sample.
const MAX_EDGE: usize = 128;
/// Index of the top-left sample in an edge buffer; left samples lie below it.
const TOP_LEFT: usize = MAX_EDGE;
const EDGE_LEN: usize = 2 * MAX_EDGE + 1;

/// Degrees per angle_delta step.
const ANGLE_STEP: i32 = 3;
/// Nominal angles of VERT_PRED..=VERT_LEFT_PRED.
const BASE_ANGLES: [i32; 8] = [90, 180, 45, 135, 113, 157, 203, 67];
const ANGLE_VERTICAL: i32 = 90;
const ANGLE_HORIZONTAL: i32 = 180;
const ANGLE_Z3_END: i32 = 270;

/// Z2 filters its top-left sample when width + height reaches this.
const Z2_TOP_LEFT_FILTER_SIZE: usize = 24;
/// Positions in 1/64 sample; dav1d keeps only even fractions.
const FRACTION_MASK: i32 = 0x3E;
const POSITION_SHIFT: i32 = 6;
const POSITION_ONE: i32 = 1 << POSITION_SHIFT;

/// Unit DC multipliers for 1:2 and 1:4 blocks (8-bit, then 10/12-bit).
const DC_MULTIPLIER_8BIT: (u32, u32, u32) = (0x5556, 0x3334, 16);
const DC_MULTIPLIER_HIGH: (u32, u32, u32) = (0xAAAB, 0x6667, 17);

/// dav1d_sm_weights: smooth weights, indexed by block size plus position.
const SM_WEIGHTS: [u8; 128] = [
    0, 0, 255, 128, 255, 149, 85, 64, 255, 197, 146, 105, 73, 50, 37, 32, 255, 225, 196, 170, 145,
    123, 102, 84, 68, 54, 43, 33, 26, 20, 17, 16, 255, 240, 225, 210, 196, 182, 169, 157, 145, 133,
    122, 111, 101, 92, 83, 74, 66, 59, 52, 45, 39, 34, 29, 25, 21, 17, 14, 12, 10, 9, 8, 8, 255,
    248, 240, 233, 225, 218, 210, 203, 196, 189, 182, 176, 169, 163, 156, 150, 144, 138, 133, 127,
    121, 116, 111, 106, 101, 96, 91, 86, 82, 77, 73, 69, 65, 61, 57, 54, 50, 47, 44, 41, 38, 35,
    32, 29, 27, 25, 22, 20, 18, 16, 15, 13, 12, 10, 9, 8, 7, 6, 6, 5, 5, 4, 4, 4,
];

/// dav1d_dr_intra_derivative, indexed by half the angle within its zone.
const DR_INTRA_DERIVATIVE: [u16; 44] = [
    0, 1023, 0, 547, 372, 0, 0, 273, 215, 0, 178, 151, 0, 132, 116, 0, 102, 0, 90, 80, 0, 71, 64,
    0, 57, 51, 0, 45, 0, 40, 35, 0, 31, 27, 0, 23, 19, 0, 15, 0, 11, 0, 7, 3,
];

/// Taps of the five filter-intra modes: for each of the 4x2 outputs, the
/// weights of top-left, four top and two left samples.
const FILTER_INTRA_TAPS: [[[i8; 7]; 8]; 5] = [
    [
        [-6, 10, 0, 0, 0, 12, 0],
        [-5, 2, 10, 0, 0, 9, 0],
        [-3, 1, 1, 10, 0, 7, 0],
        [-3, 1, 1, 2, 10, 5, 0],
        [-4, 6, 0, 0, 0, 2, 12],
        [-3, 2, 6, 0, 0, 2, 9],
        [-3, 2, 2, 6, 0, 2, 7],
        [-3, 1, 2, 2, 6, 3, 5],
    ],
    [
        [-10, 16, 0, 0, 0, 10, 0],
        [-6, 0, 16, 0, 0, 6, 0],
        [-4, 0, 0, 16, 0, 4, 0],
        [-2, 0, 0, 0, 16, 2, 0],
        [-10, 16, 0, 0, 0, 0, 10],
        [-6, 0, 16, 0, 0, 0, 6],
        [-4, 0, 0, 16, 0, 0, 4],
        [-2, 0, 0, 0, 16, 0, 2],
    ],
    [
        [-8, 8, 0, 0, 0, 16, 0],
        [-8, 0, 8, 0, 0, 16, 0],
        [-8, 0, 0, 8, 0, 16, 0],
        [-8, 0, 0, 0, 8, 16, 0],
        [-4, 4, 0, 0, 0, 0, 16],
        [-4, 0, 4, 0, 0, 0, 16],
        [-4, 0, 0, 4, 0, 0, 16],
        [-4, 0, 0, 0, 4, 0, 16],
    ],
    [
        [-2, 8, 0, 0, 0, 10, 0],
        [-1, 3, 8, 0, 0, 6, 0],
        [-1, 2, 3, 8, 0, 4, 0],
        [0, 1, 2, 3, 8, 2, 0],
        [-1, 4, 0, 0, 0, 3, 10],
        [-1, 3, 4, 0, 0, 4, 6],
        [-1, 2, 3, 4, 0, 4, 4],
        [-1, 2, 2, 3, 4, 3, 3],
    ],
    [
        [-12, 14, 0, 0, 0, 14, 0],
        [-10, 0, 14, 0, 0, 12, 0],
        [-9, 0, 0, 14, 0, 11, 0],
        [-8, 0, 0, 0, 14, 10, 0],
        [-10, 12, 0, 0, 0, 0, 14],
        [-9, 1, 12, 0, 0, 0, 12],
        [-8, 0, 0, 12, 0, 1, 11],
        [-7, 0, 0, 1, 12, 1, 9],
    ],
];

/// Intra edge filter kernels for strengths 1..=3.
const EDGE_FILTER_KERNELS: [[i32; 5]; 3] = [[0, 4, 8, 4, 0], [0, 5, 6, 5, 0], [2, 4, 4, 4, 2]];
const EDGE_UPSAMPLE_KERNEL: [i32; 4] = [-1, 9, 9, -1];

/// A transform-block-sized area of one plane, in samples of that plane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

/// Which neighbours are decoded already: dav1d's have_left/have_top and the
/// EDGE_I444_TOP_HAS_RIGHT / EDGE_I444_LEFT_HAS_BOTTOM bits of its EdgeFlags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EdgeFlags {
    pub have_left: bool,
    pub have_top: bool,
    pub have_top_right: bool,
    pub have_bottom_left: bool,
}

/// Per plane and tile, in samples of the plane: where neighbours stop
/// existing (tile_*) and the aligned frame size that bounds edge filtering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaneContext {
    pub tile_right: usize,
    pub tile_bottom: usize,
    pub frame_width: usize,
    pub frame_height: usize,
    pub bit_depth: u8,
    pub filter_edge: bool,
}

impl PlaneContext {
    fn pixel_max(&self) -> i32 {
        (1 << self.bit_depth) - 1
    }
}

/// dav1d's internal prediction functions, after mode substitution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kernel {
    Dc,
    DcTop,
    DcLeft,
    Dc128,
    Vertical,
    Horizontal,
    Paeth,
    Smooth,
    SmoothV,
    SmoothH,
    Z1,
    Z2,
    Z3,
    Filter,
}

#[derive(Clone, Copy, Default)]
struct EdgeNeeds {
    left: bool,
    top: bool,
    top_left: bool,
    top_right: bool,
    bottom_left: bool,
}

impl Kernel {
    fn needs(self) -> EdgeNeeds {
        let none = EdgeNeeds::default();
        let left_top = EdgeNeeds { left: true, top: true, ..none };
        match self {
            Kernel::Dc | Kernel::Smooth | Kernel::SmoothV | Kernel::SmoothH => left_top,
            Kernel::Vertical | Kernel::DcTop => EdgeNeeds { top: true, ..none },
            Kernel::Horizontal | Kernel::DcLeft => EdgeNeeds { left: true, ..none },
            Kernel::Dc128 => none,
            Kernel::Z1 => EdgeNeeds { top: true, top_right: true, top_left: true, ..none },
            Kernel::Z2 | Kernel::Paeth | Kernel::Filter => EdgeNeeds { top_left: true, ..left_top },
            Kernel::Z3 => EdgeNeeds { left: true, bottom_left: true, top_left: true, ..none },
        }
    }
}

/// Gathered neighbours: [TOP_LEFT] is the corner, above it the top and
/// top-right samples left to right, below it the left and bottom-left ones.
struct Edge {
    samples: [u16; EDGE_LEN],
}

impl Edge {
    fn top(&self, index: usize) -> i32 {
        i32::from(self.samples[TOP_LEFT + 1 + index])
    }

    fn left(&self, index: usize) -> i32 {
        i32::from(self.samples[TOP_LEFT - 1 - index])
    }

    fn top_left(&self) -> i32 {
        i32::from(self.samples[TOP_LEFT])
    }
}

/// Settings of one directional prediction.
struct Directional {
    angle: i32,
    filter_enabled: bool,
    smooth_neighbour: bool,
    max_width: i32,
    max_height: i32,
    pixel_max: i32,
}

/// Reads edge samples around `origin` with dav1d's clamped indexing.
struct EdgeSource<'a> {
    samples: &'a [u16],
    origin: usize,
    from: i32,
    to: i32,
}

impl EdgeSource<'_> {
    fn get(&self, index: i32) -> i32 {
        let clipped = iclip(index, self.from, self.to - 1);
        i32::from(self.samples[(self.origin as i32 + clipped) as usize])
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

/// Predicts `area` with `mode` (types.rs numbering; CFL_PRED predicts DC).
/// `angle_delta` is -3..=3; `smooth_neighbour` is dav1d's sm_flag of the
/// above or left block, which softens directional edge filtering.
pub fn predict_intra(
    plane: &mut PlaneBuf,
    context: &PlaneContext,
    area: Area,
    edges: EdgeFlags,
    mode: usize,
    angle_delta: i8,
    smooth_neighbour: bool,
) {
    let (kernel, angle) = choose_kernel(mode, i32::from(angle_delta), edges);
    let edge = gather_edges(plane, context, area, edges, kernel);
    match kernel {
        Kernel::Dc | Kernel::DcTop | Kernel::DcLeft | Kernel::Dc128 => {
            let dc = dc_value(kernel, &edge, area, context.bit_depth);
            fill_area(plane, area, |_, _| dc);
        }
        Kernel::Vertical => fill_area(plane, area, |x, _| edge.top(x)),
        Kernel::Horizontal => fill_area(plane, area, |_, y| edge.left(y)),
        Kernel::Paeth => fill_area(plane, area, |x, y| paeth(&edge, x, y)),
        Kernel::Smooth | Kernel::SmoothV | Kernel::SmoothH => {
            predict_smooth(plane, area, &edge, kernel);
        }
        Kernel::Z1 | Kernel::Z2 | Kernel::Z3 => {
            let directional = Directional {
                angle,
                filter_enabled: context.filter_edge,
                smooth_neighbour,
                max_width: context.frame_width as i32 - area.x as i32,
                max_height: context.frame_height as i32 - area.y as i32,
                pixel_max: context.pixel_max(),
            };
            match kernel {
                Kernel::Z1 => predict_z1(plane, area, &edge, &directional),
                Kernel::Z2 => predict_z2(plane, area, &edge, &directional),
                _ => predict_z3(plane, area, &edge, &directional),
            }
        }
        Kernel::Filter => unreachable!("filter intra has its own entry point"),
    }
}

/// Filter intra (`filter_mode` 0..=4) over `area`, at most 32x32 samples.
pub fn predict_filter_intra(
    plane: &mut PlaneBuf,
    context: &PlaneContext,
    area: Area,
    edges: EdgeFlags,
    filter_mode: usize,
) {
    let edge = gather_edges(plane, context, area, edges, Kernel::Filter);
    let taps = &FILTER_INTRA_TAPS[filter_mode];
    let pixel_max = context.pixel_max();
    for block_y in (0..area.height as i32).step_by(2) {
        for block_x in (0..area.width as i32).step_by(4) {
            let at = |dx: i32, dy: i32| neighbour(plane, area, &edge, block_x + dx, block_y + dy);
            let inputs =
                [at(-1, -1), at(0, -1), at(1, -1), at(2, -1), at(3, -1), at(-1, 0), at(-1, 1)];
            for (output, weights) in taps.iter().enumerate() {
                let sum: i32 = weights.iter().zip(inputs).map(|(&w, p)| i32::from(w) * p).sum();
                let x = area.x + block_x as usize + output % 4;
                let y = area.y + block_y as usize + output / 4;
                plane.set(x, y, ((sum + 8) >> 4).clamp(0, pixel_max) as u16);
            }
        }
    }
}

/// Filter intra reads its own earlier output, so a sample at (x, y) relative
/// to the block comes from the plane, or from the edge when x or y is -1.
fn neighbour(plane: &PlaneBuf, area: Area, edge: &Edge, x: i32, y: i32) -> i32 {
    match (x < 0, y < 0) {
        (true, true) => edge.top_left(),
        (false, true) => edge.top(x as usize),
        (true, false) => edge.left(y as usize),
        (false, false) => i32::from(plane.get(area.x + x as usize, area.y + y as usize)),
    }
}

/// dav1d's cfl_ac: luma under the chroma `area`, averaged to chroma
/// resolution, scaled to 1/8 sample and stripped of its mean. `w_pad` and
/// `h_pad` count 4-sample chroma columns/rows replicated past visible luma.
pub fn cfl_ac(
    luma: &PlaneBuf,
    area: Area,
    w_pad: usize,
    h_pad: usize,
    subsampling_x: bool,
    subsampling_y: bool,
) -> Vec<i16> {
    let (width, height) = (area.width, area.height);
    let (ss_x, ss_y) = (usize::from(subsampling_x), usize::from(subsampling_y));
    let shift = 1 + usize::from(!subsampling_x) + usize::from(!subsampling_y);
    let mut ac = vec![0i16; width * height];
    let visible_width = width - 4 * w_pad;
    let visible_height = height - 4 * h_pad;
    for y in 0..visible_height {
        let luma_y = (area.y + y) << ss_y;
        for x in 0..visible_width {
            let luma_x = (area.x + x) << ss_x;
            let mut sum = i32::from(luma.get(luma_x, luma_y));
            if subsampling_x {
                sum += i32::from(luma.get(luma_x + 1, luma_y));
            }
            if subsampling_y {
                sum += i32::from(luma.get(luma_x, luma_y + 1));
                if subsampling_x {
                    sum += i32::from(luma.get(luma_x + 1, luma_y + 1));
                }
            }
            ac[y * width + x] = (sum << shift) as i16;
        }
        for x in visible_width..width {
            ac[y * width + x] = ac[y * width + x - 1];
        }
    }
    for y in visible_height..height {
        ac.copy_within((y - 1) * width..y * width, y * width);
    }
    let log2_size = width.trailing_zeros() + height.trailing_zeros();
    let total: i32 = ac.iter().map(|&v| i32::from(v)).sum::<i32>() + ((1 << log2_size) >> 1);
    let mean = total >> log2_size;
    for value in &mut ac {
        *value = (i32::from(*value) - mean) as i16;
    }
    ac
}

/// Chroma-from-luma: DC prediction of `area` plus `alpha` (1/8 steps) times
/// `ac` from cfl_ac. dav1d only calls this when alpha is non-zero.
pub fn predict_cfl(
    plane: &mut PlaneBuf,
    context: &PlaneContext,
    area: Area,
    edges: EdgeFlags,
    ac: &[i16],
    alpha: i8,
) {
    let edges = EdgeFlags { have_top_right: false, have_bottom_left: false, ..edges };
    let (kernel, _) = choose_kernel(DC_PRED, 0, edges);
    let edge = gather_edges(plane, context, area, edges, kernel);
    let dc = dc_value(kernel, &edge, area, context.bit_depth);
    let pixel_max = context.pixel_max();
    fill_area(plane, area, |x, y| {
        let diff = i32::from(alpha) * i32::from(ac[y * area.width + x]);
        let scaled = (diff.abs() + 32) >> 6;
        (dc + if diff < 0 { -scaled } else { scaled }).clamp(0, pixel_max)
    });
}

/// Palette prediction: `indices` holds one palette index per sample of
/// `area`, row by row.
pub fn predict_palette(plane: &mut PlaneBuf, area: Area, palette: &[u16], indices: &[u8]) {
    fill_area(plane, area, |x, y| i32::from(palette[usize::from(indices[y * area.width + x])]));
}

/// dav1d_prepare_intra_edges' mode substitution; returns the kernel and,
/// for directional modes, the absolute angle in degrees.
fn choose_kernel(mode: usize, angle_delta: i32, edges: EdgeFlags) -> (Kernel, i32) {
    let EdgeFlags { have_left, have_top, .. } = edges;
    let kernel = match mode {
        DC_PRED | CFL_PRED => match (have_left, have_top) {
            (false, false) => Kernel::Dc128,
            (false, true) => Kernel::DcTop,
            (true, false) => Kernel::DcLeft,
            (true, true) => Kernel::Dc,
        },
        PAETH_PRED => match (have_left, have_top) {
            (false, false) => Kernel::Dc128,
            (false, true) => Kernel::Vertical,
            (true, false) => Kernel::Horizontal,
            (true, true) => Kernel::Paeth,
        },
        VERT_PRED..=VERT_LEFT_PRED => {
            let angle = BASE_ANGLES[mode - VERT_PRED] + ANGLE_STEP * angle_delta;
            let kernel = if angle <= ANGLE_VERTICAL {
                if angle < ANGLE_VERTICAL && have_top { Kernel::Z1 } else { Kernel::Vertical }
            } else if angle < ANGLE_HORIZONTAL {
                Kernel::Z2
            } else if angle > ANGLE_HORIZONTAL && have_left {
                Kernel::Z3
            } else {
                Kernel::Horizontal
            };
            return (kernel, angle);
        }
        SMOOTH_PRED => Kernel::Smooth,
        SMOOTH_V_PRED => Kernel::SmoothV,
        SMOOTH_H_PRED => Kernel::SmoothH,
        _ => unreachable!("intra mode {mode} cannot be decoded"),
    };
    (kernel, angle_delta)
}

/// dav1d_prepare_intra_edges' neighbour gathering, padding missing samples
/// the way the AV1 specification does.
fn gather_edges(
    plane: &PlaneBuf,
    context: &PlaneContext,
    area: Area,
    edges: EdgeFlags,
    kernel: Kernel,
) -> Edge {
    let needs = kernel.needs();
    let Area { x, y, width, height } = area;
    let middle = 1u16 << (context.bit_depth - 1);
    let mut s = [0u16; EDGE_LEN];

    if needs.left {
        if edges.have_left {
            let available = height.min(context.tile_bottom - y);
            for i in 0..available {
                s[TOP_LEFT - 1 - i] = plane.get(x - 1, y + i);
            }
            let last = s[TOP_LEFT - available];
            s[TOP_LEFT - height..TOP_LEFT - available].fill(last);
        } else {
            let fill = if edges.have_top { plane.get(x, y - 1) } else { middle + 1 };
            s[TOP_LEFT - height..TOP_LEFT].fill(fill);
        }
        if needs.bottom_left {
            let below = TOP_LEFT - height;
            let have_bottom_left =
                edges.have_left && y + height < context.tile_bottom && edges.have_bottom_left;
            if have_bottom_left {
                let available = height.min(context.tile_bottom - y - height);
                for i in 0..available {
                    s[below - 1 - i] = plane.get(x - 1, y + height + i);
                }
                let last = s[below - available];
                s[below - height..below - available].fill(last);
            } else {
                let last = s[below];
                s[below - height..below].fill(last);
            }
        }
    }

    if needs.top {
        if edges.have_top {
            let available = width.min(context.tile_right - x);
            for i in 0..available {
                s[TOP_LEFT + 1 + i] = plane.get(x + i, y - 1);
            }
            let last = s[TOP_LEFT + available];
            s[TOP_LEFT + 1 + available..=TOP_LEFT + width].fill(last);
        } else {
            let fill = if edges.have_left { plane.get(x - 1, y) } else { middle - 1 };
            s[TOP_LEFT + 1..=TOP_LEFT + width].fill(fill);
        }
        if needs.top_right {
            let beyond = TOP_LEFT + 1 + width;
            let have_top_right =
                edges.have_top && x + width < context.tile_right && edges.have_top_right;
            if have_top_right {
                let available = width.min(context.tile_right - x - width);
                for i in 0..available {
                    s[beyond + i] = plane.get(x + width + i, y - 1);
                }
                let last = s[beyond + available - 1];
                s[beyond + available..beyond + width].fill(last);
            } else {
                let last = s[beyond - 1];
                s[beyond..beyond + width].fill(last);
            }
        }
    }

    if needs.top_left {
        let corner = match (edges.have_left, edges.have_top) {
            (true, true) => plane.get(x - 1, y - 1),
            (true, false) => plane.get(x - 1, y),
            (false, true) => plane.get(x, y - 1),
            (false, false) => middle,
        };
        s[TOP_LEFT] = corner;
        if kernel == Kernel::Z2 && width + height >= Z2_TOP_LEFT_FILTER_SIZE && context.filter_edge
        {
            let sides = u32::from(s[TOP_LEFT - 1]) + u32::from(s[TOP_LEFT + 1]);
            s[TOP_LEFT] = ((sides * 5 + u32::from(corner) * 6 + 8) >> 4) as u16;
        }
    }
    Edge { samples: s }
}

fn fill_area(plane: &mut PlaneBuf, area: Area, mut value: impl FnMut(usize, usize) -> i32) {
    for y in 0..area.height {
        for x in 0..area.width {
            plane.set(area.x + x, area.y + y, value(x, y) as u16);
        }
    }
}

fn dc_value(kernel: Kernel, edge: &Edge, area: Area, bit_depth: u8) -> i32 {
    let (width, height) = (area.width, area.height);
    let top_sum = || (0..width).map(|i| edge.top(i) as u32).sum::<u32>();
    let left_sum = || (0..height).map(|i| edge.left(i) as u32).sum::<u32>();
    let dc = match kernel {
        Kernel::DcTop => (width as u32 / 2 + top_sum()) >> width.trailing_zeros(),
        Kernel::DcLeft => (height as u32 / 2 + left_sum()) >> height.trailing_zeros(),
        Kernel::Dc => {
            let total = (width + height) as u32 / 2 + top_sum() + left_sum();
            let mut dc = total >> (width + height).trailing_zeros();
            if width != height {
                let (one_to_two, one_to_four, shift) =
                    if bit_depth == 8 { DC_MULTIPLIER_8BIT } else { DC_MULTIPLIER_HIGH };
                let multiplier =
                    if width > height * 2 || height > width * 2 { one_to_four } else { one_to_two };
                dc = (dc * multiplier) >> shift;
            }
            dc
        }
        _ => 1 << (bit_depth - 1),
    };
    dc as i32
}

fn paeth(edge: &Edge, x: usize, y: usize) -> i32 {
    let (top_left, top, left) = (edge.top_left(), edge.top(x), edge.left(y));
    let base = left + top - top_left;
    let (left_diff, top_diff) = ((left - base).abs(), (top - base).abs());
    let top_left_diff = (top_left - base).abs();
    if left_diff <= top_diff && left_diff <= top_left_diff {
        left
    } else if top_diff <= top_left_diff {
        top
    } else {
        top_left
    }
}

fn predict_smooth(plane: &mut PlaneBuf, area: Area, edge: &Edge, kernel: Kernel) {
    let (width, height) = (area.width, area.height);
    let right = edge.top(width - 1);
    let bottom = edge.left(height - 1);
    fill_area(plane, area, |x, y| {
        let weight_x = i32::from(SM_WEIGHTS[width + x]);
        let weight_y = i32::from(SM_WEIGHTS[height + y]);
        let vertical = weight_y * edge.top(x) + (256 - weight_y) * bottom;
        let horizontal = weight_x * edge.left(y) + (256 - weight_x) * right;
        match kernel {
            Kernel::SmoothV => (vertical + 128) >> 8,
            Kernel::SmoothH => (horizontal + 128) >> 8,
            _ => (vertical + horizontal + 256) >> 9,
        }
    });
}

/// Strength (0..=3) of the intra edge filter for a block of `size` =
/// width + height whose angle is `angle` degrees off the edge's normal.
fn filter_strength(size: i32, angle: i32, smooth: bool) -> usize {
    if smooth {
        match size {
            ..=8 if angle >= 64 => 2,
            ..=8 if angle >= 40 => 1,
            ..=8 => 0,
            9..=16 if angle >= 48 => 2,
            9..=16 if angle >= 20 => 1,
            9..=16 => 0,
            17..=24 if angle >= 4 => 3,
            17..=24 => 0,
            _ => 3,
        }
    } else {
        match size {
            ..=8 if angle >= 56 => 1,
            ..=8 => 0,
            9..=16 if angle >= 40 => 1,
            9..=16 => 0,
            17..=24 if angle >= 32 => 3,
            17..=24 if angle >= 16 => 2,
            17..=24 if angle >= 8 => 1,
            17..=24 => 0,
            25..=32 if angle >= 32 => 3,
            25..=32 if angle >= 4 => 2,
            25..=32 => 1,
            _ => 3,
        }
    }
}

fn use_upsample(size: i32, angle: i32, smooth: bool) -> bool {
    angle < 40 && size <= 16 >> i32::from(smooth)
}

/// Smooths `size` edge samples into `out`; only positions in
/// lim_from..lim_to are filtered (dav1d's frame-limit quirk for Z2).
fn filter_edge(
    out: &mut [u16],
    size: i32,
    lim_from: i32,
    lim_to: i32,
    source: &EdgeSource,
    strength: usize,
) {
    let kernel = &EDGE_FILTER_KERNELS[strength - 1];
    for i in 0..size {
        out[i as usize] = if i < lim_from || i >= lim_to {
            source.get(i) as u16
        } else {
            let sum: i32 = (0..5).map(|j| source.get(i - 2 + j) * kernel[j as usize]).sum();
            ((sum + 8) >> 4) as u16
        };
    }
}

/// Doubles the resolution of `half_size` edge samples into `out`.
fn upsample_edge(out: &mut [u16], half_size: i32, source: &EdgeSource, pixel_max: i32) {
    for i in 0..half_size - 1 {
        out[2 * i as usize] = source.get(i) as u16;
        let sum: i32 =
            (0..4).map(|j| source.get(i + j - 1) * EDGE_UPSAMPLE_KERNEL[j as usize]).sum();
        out[2 * i as usize + 1] = ((sum + 8) >> 4).clamp(0, pixel_max) as u16;
    }
    out[2 * (half_size - 1) as usize] = source.get(half_size - 1) as u16;
}

fn directional_strength(settings: &Directional, size: i32, angle: i32) -> usize {
    if settings.filter_enabled {
        filter_strength(size, angle, settings.smooth_neighbour)
    } else {
        0
    }
}

fn directional_upsample(settings: &Directional, size: i32, angle: i32) -> bool {
    settings.filter_enabled && use_upsample(size, angle, settings.smooth_neighbour)
}

fn interpolate(first: u16, second: u16, fraction: i32) -> u16 {
    let value = i32::from(first) * (POSITION_ONE - fraction) + i32::from(second) * fraction;
    ((value + 32) >> POSITION_SHIFT) as u16
}

/// Angles below 90 degrees: projects onto the top and top-right edge.
fn predict_z1(plane: &mut PlaneBuf, area: Area, edge: &Edge, settings: &Directional) {
    let (width, height) = (area.width as i32, area.height as i32);
    let size = width + height;
    let angle = settings.angle;
    let mut dx = i32::from(DR_INTRA_DERIVATIVE[(angle >> 1) as usize]);
    let source = EdgeSource {
        samples: &edge.samples,
        origin: TOP_LEFT + 1,
        from: -1,
        to: width + width.min(height),
    };
    let mut prepared = [0u16; 2 * MAX_EDGE];
    let upsample = directional_upsample(settings, size, ANGLE_VERTICAL - angle);
    let strength = directional_strength(settings, size, ANGLE_VERTICAL - angle);
    let (top, max_base_x): (&[u16], i32) = if upsample {
        upsample_edge(&mut prepared, size, &source, settings.pixel_max);
        dx <<= 1;
        (&prepared, 2 * size - 2)
    } else if strength > 0 {
        filter_edge(&mut prepared, size, 0, size, &source, strength);
        (&prepared, size - 1)
    } else {
        (&edge.samples[TOP_LEFT + 1..], width + width.min(height) - 1)
    };
    let base_step = 1 + i32::from(upsample);
    for y in 0..height {
        let position = (y + 1) * dx;
        let fraction = position & FRACTION_MASK;
        let mut base = position >> POSITION_SHIFT;
        for x in 0..width {
            let value = if base < max_base_x {
                interpolate(top[base as usize], top[base as usize + 1], fraction)
            } else {
                top[max_base_x as usize]
            };
            plane.set(area.x + x as usize, area.y + y as usize, value);
            base += base_step;
        }
    }
}

/// Angles between 90 and 180 degrees: projects onto the top or left edge.
fn predict_z2(plane: &mut PlaneBuf, area: Area, edge: &Edge, settings: &Directional) {
    let (width, height) = (area.width as i32, area.height as i32);
    let size = width + height;
    let angle = settings.angle;
    let mut dy = i32::from(DR_INTRA_DERIVATIVE[((angle - ANGLE_VERTICAL) >> 1) as usize]);
    let mut dx = i32::from(DR_INTRA_DERIVATIVE[((ANGLE_HORIZONTAL - angle) >> 1) as usize]);
    let upsample_left = directional_upsample(settings, size, ANGLE_HORIZONTAL - angle);
    let upsample_above = directional_upsample(settings, size, angle - ANGLE_VERTICAL);
    let (w, h) = (area.width, area.height);
    let mut local = [0u16; EDGE_LEN];

    if upsample_above {
        let source =
            EdgeSource { samples: &edge.samples, origin: TOP_LEFT, from: 0, to: width + 1 };
        upsample_edge(&mut local[TOP_LEFT..], width + 1, &source, settings.pixel_max);
        dx <<= 1;
    } else {
        let strength = directional_strength(settings, size, angle - ANGLE_VERTICAL);
        if strength > 0 {
            let source =
                EdgeSource { samples: &edge.samples, origin: TOP_LEFT + 1, from: -1, to: width };
            let out = &mut local[TOP_LEFT + 1..];
            filter_edge(out, width, 0, settings.max_width, &source, strength);
        } else {
            local[TOP_LEFT + 1..=TOP_LEFT + w]
                .copy_from_slice(&edge.samples[TOP_LEFT + 1..=TOP_LEFT + w]);
        }
    }
    if upsample_left {
        let source =
            EdgeSource { samples: &edge.samples, origin: TOP_LEFT - h, from: 0, to: height + 1 };
        upsample_edge(&mut local[TOP_LEFT - 2 * h..], height + 1, &source, settings.pixel_max);
        dy <<= 1;
    } else {
        let strength = directional_strength(settings, size, ANGLE_HORIZONTAL - angle);
        if strength > 0 {
            let source = EdgeSource {
                samples: &edge.samples,
                origin: TOP_LEFT - h,
                from: 0,
                to: height + 1,
            };
            let lim_from = height - settings.max_height;
            filter_edge(&mut local[TOP_LEFT - h..], height, lim_from, height, &source, strength);
        } else {
            local[TOP_LEFT - h..TOP_LEFT].copy_from_slice(&edge.samples[TOP_LEFT - h..TOP_LEFT]);
        }
    }
    local[TOP_LEFT] = edge.samples[TOP_LEFT];

    let (above_step, left_shift) = (1 + i32::from(upsample_above), i32::from(upsample_left));
    let corner = TOP_LEFT as i32;
    let left_origin = corner - 1 - left_shift;
    for y in 0..height {
        let position_x = (above_step << POSITION_SHIFT) - dx * (y + 1);
        let fraction_x = position_x & FRACTION_MASK;
        let mut base_x = position_x >> POSITION_SHIFT;
        for x in 0..width {
            let value = if base_x >= 0 {
                let index = (corner + base_x) as usize;
                interpolate(local[index], local[index + 1], fraction_x)
            } else {
                let position_y = (y << (POSITION_SHIFT + left_shift)) - dy * (x + 1);
                let index = (left_origin - (position_y >> POSITION_SHIFT)) as usize;
                interpolate(local[index], local[index - 1], position_y & FRACTION_MASK)
            };
            plane.set(area.x + x as usize, area.y + y as usize, value);
            base_x += above_step;
        }
    }
}

/// Angles above 180 degrees: projects onto the left and bottom-left edge.
fn predict_z3(plane: &mut PlaneBuf, area: Area, edge: &Edge, settings: &Directional) {
    let (width, height) = (area.width as i32, area.height as i32);
    let size = width + height;
    let angle = settings.angle;
    let mut dy = i32::from(DR_INTRA_DERIVATIVE[((ANGLE_Z3_END - angle) >> 1) as usize]);
    let source = EdgeSource {
        samples: &edge.samples,
        origin: TOP_LEFT - size as usize,
        from: (width - height).max(0),
        to: size + 1,
    };
    let mut prepared = [0u16; 2 * MAX_EDGE];
    let upsample = directional_upsample(settings, size, angle - ANGLE_HORIZONTAL);
    let strength = directional_strength(settings, size, angle - ANGLE_HORIZONTAL);
    // The edge is read downwards from `origin`: sample k is left[origin - k].
    let (left, origin, max_base_y): (&[u16], i32, i32) = if upsample {
        upsample_edge(&mut prepared, size, &source, settings.pixel_max);
        dy <<= 1;
        (&prepared, 2 * size - 2, 2 * size - 2)
    } else if strength > 0 {
        filter_edge(&mut prepared, size, 0, size, &source, strength);
        (&prepared, size - 1, size - 1)
    } else {
        (&edge.samples, TOP_LEFT as i32 - 1, height + width.min(height) - 1)
    };
    let base_step = 1 + i32::from(upsample);
    for x in 0..width {
        let position = (x + 1) * dy;
        let fraction = position & FRACTION_MASK;
        let mut base = position >> POSITION_SHIFT;
        for y in 0..height {
            let value = if base < max_base_y {
                let index = (origin - base) as usize;
                interpolate(left[index], left[index - 1], fraction)
            } else {
                left[(origin - max_base_y) as usize]
            };
            plane.set(area.x + x as usize, area.y + y as usize, value);
            base += base_step;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::av1::types::{DIAG_DOWN_LEFT_PRED, HOR_PRED};

    const SIZE: usize = 16;
    const AT: usize = 4;

    fn context() -> PlaneContext {
        PlaneContext {
            tile_right: SIZE,
            tile_bottom: SIZE,
            frame_width: SIZE,
            frame_height: SIZE,
            bit_depth: 8,
            filter_edge: false,
        }
    }

    fn block(width: usize, height: usize) -> Area {
        Area { x: AT, y: AT, width, height }
    }

    fn all_edges() -> EdgeFlags {
        EdgeFlags { have_left: true, have_top: true, have_top_right: true, have_bottom_left: true }
    }

    /// A plane whose row above the block holds `top` (from x = AT - 1, the
    /// corner) and whose column left of it holds `left` (from y = AT).
    fn bordered(top: &[u16], left: &[u16]) -> PlaneBuf {
        let mut plane = PlaneBuf::new(SIZE, SIZE);
        for (i, &v) in top.iter().enumerate() {
            plane.set(AT - 1 + i, AT - 1, v);
        }
        for (i, &v) in left.iter().enumerate() {
            plane.set(AT - 1, AT + i, v);
        }
        plane
    }

    fn rows(plane: &PlaneBuf, area: Area) -> Vec<Vec<u16>> {
        (0..area.height)
            .map(|y| (0..area.width).map(|x| plane.get(area.x + x, area.y + y)).collect())
            .collect()
    }

    #[test]
    fn dc_averages_both_edges() {
        let mut plane = bordered(&[0, 10, 20, 30, 40], &[50, 60, 70, 80]);
        predict_intra(&mut plane, &context(), block(4, 4), all_edges(), DC_PRED, 0, false);
        assert_eq!(rows(&plane, block(4, 4)), vec![vec![45; 4]; 4]);
    }

    #[test]
    fn dc_without_neighbours_is_mid_grey() {
        let mut plane = PlaneBuf::new(SIZE, SIZE);
        predict_intra(&mut plane, &context(), block(8, 4), EdgeFlags::default(), DC_PRED, 0, false);
        assert_eq!(rows(&plane, block(8, 4)), vec![vec![128; 8]; 4]);
    }

    #[test]
    fn vertical_and_horizontal_copy_edges() {
        let mut plane = bordered(&[9, 1, 2, 3, 4], &[5, 6, 7, 8]);
        predict_intra(&mut plane, &context(), block(4, 4), all_edges(), VERT_PRED, 0, false);
        assert_eq!(rows(&plane, block(4, 4)), vec![vec![1, 2, 3, 4]; 4]);
        predict_intra(&mut plane, &context(), block(4, 4), all_edges(), HOR_PRED, 0, false);
        let expected: Vec<Vec<u16>> = [5, 6, 7, 8].iter().map(|&v| vec![v; 4]).collect();
        assert_eq!(rows(&plane, block(4, 4)), expected);
    }

    #[test]
    fn paeth_picks_nearest_neighbour() {
        let mut plane = bordered(&[20, 10, 30, 20, 25], &[40, 15, 20, 5]);
        predict_intra(&mut plane, &context(), block(4, 4), all_edges(), PAETH_PRED, 0, false);
        let expected = vec![
            vec![40, 40, 40, 40],
            vec![10, 30, 15, 20],
            vec![10, 30, 20, 25],
            vec![5, 20, 5, 5],
        ];
        assert_eq!(rows(&plane, block(4, 4)), expected);
    }

    #[test]
    fn z1_at_45_degrees_shifts_the_top_row() {
        let top = [0, 1, 2, 3, 4, 5, 6, 7, 8];
        for filter_edge in [false, true] {
            let context = PlaneContext { filter_edge, ..context() };
            let mut plane = bordered(&top, &[0; 4]);
            predict_intra(
                &mut plane,
                &context,
                block(4, 4),
                all_edges(),
                DIAG_DOWN_LEFT_PRED,
                0,
                false,
            );
            let expected: Vec<Vec<u16>> = (0..4).map(|y| (y + 2..y + 6).collect()).collect();
            assert_eq!(rows(&plane, block(4, 4)), expected);
        }
    }

    #[test]
    fn z1_pads_a_missing_top_right() {
        let mut plane = bordered(&[0, 1, 2, 3, 4, 5, 6, 7, 8], &[0; 4]);
        let edges = EdgeFlags { have_top_right: false, ..all_edges() };
        predict_intra(&mut plane, &context(), block(4, 4), edges, DIAG_DOWN_LEFT_PRED, 0, false);
        let expected: Vec<Vec<u16>> =
            (0..4).map(|y| (y + 2..y + 6).map(|v| v.min(4)).collect()).collect();
        assert_eq!(rows(&plane, block(4, 4)), expected);
    }

    #[test]
    fn flat_edges_stay_flat() {
        for mode in [SMOOTH_PRED, SMOOTH_V_PRED, SMOOTH_H_PRED] {
            let mut plane = bordered(&[77; 9], &[77; 8]);
            predict_intra(&mut plane, &context(), block(8, 4), all_edges(), mode, 0, false);
            assert_eq!(rows(&plane, block(8, 4)), vec![vec![77; 8]; 4]);
        }
        for filter_mode in 0..5 {
            let mut plane = bordered(&[77; 9], &[77; 8]);
            predict_filter_intra(&mut plane, &context(), block(8, 4), all_edges(), filter_mode);
            assert_eq!(rows(&plane, block(8, 4)), vec![vec![77; 8]; 4]);
        }
    }

    #[test]
    fn directional_modes_keep_flat_edges_flat() {
        let large = 80;
        let context = PlaneContext {
            tile_right: large,
            tile_bottom: large,
            frame_width: large,
            frame_height: large,
            bit_depth: 10,
            filter_edge: true,
        };
        for (width, height) in [(4, 4), (8, 16), (16, 8), (32, 32), (8, 32)] {
            let area = Area { x: 8, y: 8, width, height };
            for mode in VERT_PRED..=VERT_LEFT_PRED {
                for (delta, smooth) in (-3..=3).zip([false, true].into_iter().cycle()) {
                    let mut plane = PlaneBuf::new(large, large);
                    plane.data.fill(700);
                    predict_intra(&mut plane, &context, area, all_edges(), mode, delta, smooth);
                    assert_eq!(rows(&plane, area), vec![vec![700; width]; height]);
                }
            }
        }
    }

    #[test]
    fn cfl_of_flat_luma_is_dc() {
        let mut luma = PlaneBuf::new(SIZE, SIZE);
        luma.data.fill(200);
        let chroma_area = Area { x: 2, y: 2, width: 4, height: 4 };
        let ac = cfl_ac(&luma, chroma_area, 0, 0, true, true);
        assert!(ac.iter().all(|&v| v == 0));
        let mut chroma = PlaneBuf::new(SIZE, SIZE);
        predict_cfl(&mut chroma, &context(), chroma_area, EdgeFlags::default(), &ac, 5);
        assert_eq!(rows(&chroma, chroma_area), vec![vec![128; 4]; 4]);
    }

    #[test]
    fn palette_maps_indices() {
        let mut plane = PlaneBuf::new(SIZE, SIZE);
        let area = Area { x: 0, y: 0, width: 2, height: 2 };
        predict_palette(&mut plane, area, &[10, 20, 30], &[0, 1, 2, 1]);
        assert_eq!(rows(&plane, area), vec![vec![10, 20], vec![30, 20]]);
    }
}
