//! Module: mirante_format_avif::av1::restoration
//! Purpose: Loop restoration (Wiener and self-guided filters), the last
//! in-loop filter of a key frame: its per-unit syntax and the filtering.
//! Created: 2026-12-06
//! Architecture: Follows the AV1 spec (5.11.57, 7.17) and is bit-exact with
//! dav1d's decode.c, looprestoration_tmpl.c and lr_apply_tmpl.c (BSD-2-Clause).
//! Every stripe of every unit is gathered into a padded window that already
//! applies the spec's edge and stripe rules, so the kernels have no edge cases.

use super::cdf_tables::ModeCdf;
use super::msac::Msac;
use super::types::PlaneBuf;
use mirante_core::DecodeError;
use std::ops::Range;

/// Smallest and largest restoration unit, in samples of its plane.
pub const MIN_UNIT_SIZE: usize = 32;
pub const MAX_UNIT_SIZE: usize = 256;
/// Stripe height and upward offset of the stripe grid, in luma rows.
const STRIPE_HEIGHT: usize = 64;
const STRIPE_OFFSET: usize = 8;
/// Rows of the deblocked frame a stripe may see past its top or bottom.
const STRIPE_CONTEXT: isize = 2;
/// Samples of context every filter reads on each side of its region.
const BORDER: usize = 3;

/// Bounds and the reference start value of the three outer Wiener taps.
pub const WIENER_TAPS_MIN: [i16; 3] = [-5, -23, -17];
pub const WIENER_TAPS_MAX: [i16; 3] = [10, 8, 46];
pub const WIENER_TAPS_MID: [i16; 3] = [3, -7, 15];
const WIENER_TAP_COUNT: usize = 7;
const FILTER_BITS: u32 = 7;
const WIENER_ROUND_HORIZONTAL: u32 = 3;
const WIENER_ROUND_VERTICAL: u32 = 11;
/// 12-bit samples move this much rounding from the vertical pass to the
/// horizontal one so the intermediate values keep fitting in 16 bits.
const WIENER_ROUND_SHIFT_12_BIT: u32 = 2;

/// Bounds and the reference start value of the self-guided weights.
pub const SGR_WEIGHTS_MIN: [i16; 2] = [-96, -32];
pub const SGR_WEIGHTS_MAX: [i16; 2] = [31, 95];
pub const SGR_WEIGHTS_MID: [i16; 2] = [-32, 31];
/// dav1d_sgr_params: per set, the strength `s` of the radius-2 (5x5) pass and
/// of the radius-1 (3x3) pass, precomputed from the spec's Sgr_Params radius
/// and epsilon. Zero means that pass is off and its weight is not coded.
pub const SGR_PARAMS: [[u16; 2]; 16] = [
    [140, 3236],
    [112, 2158],
    [93, 1618],
    [80, 1438],
    [70, 1295],
    [58, 1177],
    [47, 1079],
    [37, 996],
    [30, 925],
    [25, 863],
    [0, 2589],
    [0, 1618],
    [0, 1177],
    [0, 925],
    [56, 0],
    [22, 0],
];
const SGR_RADIUS_LARGE: usize = 2;
const SGR_RADIUS_SMALL: usize = 1;
const SGRPROJ_RST_BITS: u32 = 4;
const SGRPROJ_PRJ_BITS: u32 = 7;
const SGRPROJ_SGR_BITS: u32 = 8;
const SGRPROJ_MTABLE_BITS: u32 = 20;
const SGRPROJ_RECIP_BITS: u32 = 12;
const SGR_Z_SATURATION: i64 = 255;

/// The filter chosen for one restoration unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnitFilter {
    None,
    /// The spec's LrWiener[plane][unit][pass]: [0] vertical (dav1d filter_v),
    /// [1] horizontal (filter_h). Each holds taps 0..2 of a symmetric 7-tap
    /// filter, outermost first; the centre tap is 128 minus twice their sum.
    Wiener {
        coefficients: [[i16; 3]; 2],
    },
    /// `set` indexes SGR_PARAMS; `weights` is the spec's LrSgrXqd (dav1d's
    /// sgr_weights) after the decoder filled in the uncoded ones: 0 for the
    /// first when the 5x5 pass is off, 95 for the second when 3x3 is off.
    SelfGuided {
        set: u8,
        weights: [i16; 2],
    },
}

/// The restoration units of one plane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaneRestoration {
    /// Unit width and height in samples of this plane (32 to 256).
    pub unit_size: usize,
    /// Raster order, `unit_grid(width, height, unit_size)` columns by rows.
    pub units: Vec<UnitFilter>,
}

/// The spec's count_units_in_frame: units of `unit_size` along `plane_size`
/// samples, where a last partial unit under half a unit joins its neighbour.
pub fn unit_count(plane_size: usize, unit_size: usize) -> usize {
    ((plane_size + (unit_size >> 1)) / unit_size).max(1)
}

/// Unit columns and rows of a plane of `plane_width` by `plane_height`
/// samples, that is Round2(UpscaledWidth, subX) by Round2(FrameHeight, subY).
pub fn unit_grid(plane_width: usize, plane_height: usize, unit_size: usize) -> (usize, usize) {
    (unit_count(plane_width, unit_size), unit_count(plane_height, unit_size))
}

/// Filters `planes` (the CDEF output, possibly padded) in place.
/// `deblocked` is the same frame before CDEF; `plane_sizes` holds each
/// plane's picture width and height (luma rounded up by the subsampling).
pub fn restore(
    planes: &mut [PlaneBuf],
    deblocked: &[PlaneBuf],
    plane_sizes: &[(usize, usize)],
    subsampling_y: bool,
    bit_depth: u8,
    restoration: &[Option<PlaneRestoration>; 3],
) -> Result<(), DecodeError> {
    if deblocked.len() != planes.len() || plane_sizes.len() != planes.len() {
        return Err(corrupt("plane count"));
    }
    if planes.len() > restoration.len() || restoration[planes.len()..].iter().any(Option::is_some) {
        return Err(corrupt("plane count"));
    }
    if !matches!(bit_depth, 8 | 10 | 12) {
        return Err(corrupt("bit depth"));
    }
    for (index, plane_restoration) in restoration.iter().enumerate().take(planes.len()) {
        let Some(plane_restoration) = plane_restoration else { continue };
        let shift_y = u32::from(index > 0 && subsampling_y);
        let geometry = PlaneGeometry {
            width: plane_sizes[index].0,
            height: plane_sizes[index].1,
            shift_y,
            bit_depth: u32::from(bit_depth),
        };
        restore_plane(&mut planes[index], &deblocked[index], &geometry, plane_restoration)?;
    }
    Ok(())
}

/// frame_restoration_type as coded and as obu.rs stores it, which is also
/// dav1d's Dav1dRestorationType (the spec remaps it to its own numbering).
pub const RESTORATION_NONE: u32 = 0;
pub const RESTORATION_SWITCHABLE: u32 = 1;
pub const RESTORATION_WIENER: u32 = 2;
pub const RESTORATION_SGRPROJ: u32 = 3;
/// Symbols of restore_switchable: none, Wiener, self-guided.
const SWITCHABLE_WIENER: usize = 1;
const SWITCHABLE_SGRPROJ: usize = 2;
/// Bits of the coded SGR parameter set index.
const SGR_SET_BITS: u32 = 4;
/// Subexponential code parameters (range, k) of each Wiener tap and weight.
const WIENER_TAP_CODES: [(i32, u32); 3] = [(16, 1), (32, 2), (64, 3)];
const SGR_WEIGHT_CODE: (i32, u32) = (128, 4);
/// Weight the decoder assumes for the 3x3 pass when the set disables it.
const SGR_WEIGHT_SMALL_OFF: i16 = 95;
/// Superblock side in luma 4x4 units for 64x64 and 128x128 superblocks.
const SUPERBLOCK_4X4: usize = 16;
const SUPERBLOCK_128_4X4: usize = 32;
const MI_SIZE: usize = 4;

/// Per-tile reference values that the next coded unit is predicted from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestorationRefs {
    wiener: [[[i16; 3]; 2]; 3],
    sgr_weights: [[i16; 2]; 3],
}

impl RestorationRefs {
    /// dav1d's setup_tile reset, done at the start of every tile.
    pub fn new() -> Self {
        Self { wiener: [[WIENER_TAPS_MID; 2]; 3], sgr_weights: [SGR_WEIGHTS_MID; 3] }
    }
}

impl Default for RestorationRefs {
    fn default() -> Self {
        Self::new()
    }
}

/// dav1d's read_restoration_info: one unit of `plane` in a frame whose
/// coded restoration type for that plane is `frame_type`.
pub fn read_unit(
    msac: &mut Msac,
    cdf: &mut ModeCdf,
    refs: &mut RestorationRefs,
    plane: usize,
    frame_type: u32,
) -> UnitFilter {
    let unit_type = match frame_type {
        RESTORATION_SWITCHABLE => match msac.symbol(&mut cdf.restore_switchable, 2) {
            SWITCHABLE_WIENER => RESTORATION_WIENER,
            SWITCHABLE_SGRPROJ => RESTORATION_SGRPROJ,
            _ => RESTORATION_NONE,
        },
        RESTORATION_WIENER if msac.bool_adapt(&mut cdf.restore_wiener) => RESTORATION_WIENER,
        RESTORATION_SGRPROJ if msac.bool_adapt(&mut cdf.restore_sgrproj) => RESTORATION_SGRPROJ,
        _ => RESTORATION_NONE,
    };
    match unit_type {
        RESTORATION_WIENER => {
            let mut coefficients = refs.wiener[plane];
            for pass in &mut coefficients {
                for (tap, value) in pass.iter_mut().enumerate() {
                    // Chroma filters have only five taps.
                    *value = if tap == 0 && plane > 0 {
                        0
                    } else {
                        let (range, k) = WIENER_TAP_CODES[tap];
                        let low = i32::from(WIENER_TAPS_MIN[tap]);
                        (msac.subexp(i32::from(*value) - low, range, k) + low) as i16
                    };
                }
            }
            refs.wiener[plane] = coefficients;
            UnitFilter::Wiener { coefficients }
        }
        RESTORATION_SGRPROJ => {
            let set = msac.bools(SGR_SET_BITS) as u8;
            let [strength_large, strength_small] = SGR_PARAMS[usize::from(set)];
            let reference = refs.sgr_weights[plane];
            let mut read_weight = |index: usize| {
                let (range, k) = SGR_WEIGHT_CODE;
                let low = i32::from(SGR_WEIGHTS_MIN[index]);
                (msac.subexp(i32::from(reference[index]) - low, range, k) + low) as i16
            };
            let first = if strength_large != 0 { read_weight(0) } else { 0 };
            let second = if strength_small != 0 { read_weight(1) } else { SGR_WEIGHT_SMALL_OFF };
            let weights = [first, second];
            refs.sgr_weights[plane] = weights;
            UnitFilter::SelfGuided { set, weights }
        }
        _ => UnitFilter::None,
    }
}

/// The restoration units of a frame while its tiles are parsed: `planes`
/// starts with every unit at None and is passed to `restore` afterwards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameRestoration {
    pub planes: [Option<PlaneRestoration>; 3],
    frame_types: [u32; 3],
    plane_sizes: [(usize, usize); 3],
    shifts: [(u32, u32); 3],
}

impl FrameRestoration {
    /// `frame_types` and `unit_log2` (log2 of the unit size in samples of
    /// luma, then chroma) come from the frame header; `plane_sizes` are the
    /// picture sizes of the planes present, as for `restore`.
    pub fn new(
        frame_types: [u32; 3],
        unit_log2: [u32; 2],
        plane_sizes: &[(usize, usize)],
        subsampling_x: bool,
        subsampling_y: bool,
    ) -> Result<Self, DecodeError> {
        let mut frame = Self {
            planes: [None, None, None],
            frame_types: [RESTORATION_NONE; 3],
            plane_sizes: [(0, 0); 3],
            shifts: [(0, 0); 3],
        };
        for (plane, &size) in plane_sizes.iter().enumerate().take(3) {
            frame.plane_sizes[plane] = size;
            if plane > 0 {
                frame.shifts[plane] = (u32::from(subsampling_x), u32::from(subsampling_y));
            }
            if frame_types[plane] == RESTORATION_NONE {
                continue;
            }
            let log2 = unit_log2[usize::from(plane > 0)];
            let unit_size = 1usize.checked_shl(log2).unwrap_or(0);
            if !(MIN_UNIT_SIZE..=MAX_UNIT_SIZE).contains(&unit_size) {
                return Err(corrupt("unit size"));
            }
            let (columns, rows) = unit_grid(size.0, size.1, unit_size);
            frame.frame_types[plane] = frame_types[plane];
            frame.planes[plane] =
                Some(PlaneRestoration { unit_size, units: vec![UnitFilter::None; columns * rows] });
        }
        Ok(frame)
    }

    /// The spec's read_lr: reads the units that start inside the superblock
    /// whose top-left luma 4x4 position is (`mi_row`, `mi_col`). Call it for
    /// every superblock right before its partition is decoded (decode_sb).
    pub fn read_superblock(
        &mut self,
        msac: &mut Msac,
        cdf: &mut ModeCdf,
        refs: &mut RestorationRefs,
        mi_row: usize,
        mi_col: usize,
        sb128: bool,
    ) {
        for plane in 0..3 {
            let (rows, columns) = self.superblock_units(plane, mi_row, mi_col, sb128);
            let frame_type = self.frame_types[plane];
            let Some(restoration) = &mut self.planes[plane] else { continue };
            let width = unit_count(self.plane_sizes[plane].0, restoration.unit_size);
            for row in rows {
                for column in columns.clone() {
                    let unit = read_unit(msac, cdf, refs, plane, frame_type);
                    restoration.units[row * width + column] = unit;
                }
            }
        }
    }

    /// Unit rows and columns whose top-left sample lies in the superblock;
    /// without super-resolution, as the header parser rejects it.
    fn superblock_units(
        &self,
        plane: usize,
        mi_row: usize,
        mi_col: usize,
        sb128: bool,
    ) -> (Range<usize>, Range<usize>) {
        let Some(restoration) = &self.planes[plane] else { return (0..0, 0..0) };
        let unit_size = restoration.unit_size;
        let (width, height) = self.plane_sizes[plane];
        let (columns, rows) = unit_grid(width, height, unit_size);
        let (shift_x, shift_y) = self.shifts[plane];
        let side = if sb128 { SUPERBLOCK_128_4X4 } else { SUPERBLOCK_4X4 };
        let span = |start: usize, shift: u32, count: usize| {
            let step = MI_SIZE >> shift;
            let first = (start * step).div_ceil(unit_size);
            let end = ((start + side) * step).div_ceil(unit_size).min(count);
            first..end.max(first)
        };
        (span(mi_row, shift_y, rows), span(mi_col, shift_x, columns))
    }
}

fn corrupt(what: &str) -> DecodeError {
    DecodeError::corrupt(format!("AV1 loop restoration {what}"))
}

/// Picture size, vertical subsampling and depth of one plane.
struct PlaneGeometry {
    width: usize,
    height: usize,
    shift_y: u32,
    bit_depth: u32,
}

/// A rectangle of samples that share one unit and one stripe.
struct Region {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

fn restore_plane(
    plane: &mut PlaneBuf,
    deblocked: &PlaneBuf,
    geometry: &PlaneGeometry,
    restoration: &PlaneRestoration,
) -> Result<(), DecodeError> {
    let unit_size = restoration.unit_size;
    if !unit_size.is_power_of_two() || !(MIN_UNIT_SIZE..=MAX_UNIT_SIZE).contains(&unit_size) {
        return Err(corrupt("unit size"));
    }
    let (width, height) = (geometry.width, geometry.height);
    let (columns, rows) = unit_grid(width, height, unit_size);
    if restoration.units.len() != columns * rows {
        return Err(corrupt("unit count"));
    }
    if width == 0
        || height == 0
        || !covers(plane, width, height)
        || !covers(deblocked, width, height)
    {
        return Err(corrupt("plane size"));
    }
    restoration.units.iter().try_for_each(validate_unit)?;
    if restoration.units.iter().all(|unit| *unit == UnitFilter::None) {
        return Ok(());
    }

    let cdef = plane.clone();
    let stripe_height = STRIPE_HEIGHT >> geometry.shift_y;
    let stripe_offset = STRIPE_OFFSET >> geometry.shift_y;
    let mut stripe_top = -(stripe_offset as isize);
    while stripe_top < height as isize {
        let stripe_end = (stripe_top + stripe_height as isize) as usize;
        let stripe = Stripe {
            cdef: &cdef,
            deblocked,
            width,
            height,
            top: stripe_top,
            bottom: stripe_end as isize - 1,
        };
        // Unit rows share the stripes' offset; only a unit shorter than a
        // stripe (luma 32, which the spec never signals) splits a stripe.
        let mut y = stripe_top.max(0) as usize;
        let end = stripe_end.min(height);
        while y < end {
            let unit_row = ((y + stripe_offset) / unit_size).min(rows - 1);
            let band_end = if unit_row + 1 < rows {
                end.min((unit_row + 1) * unit_size - stripe_offset)
            } else {
                end
            };
            for unit_column in 0..columns {
                let x = unit_column * unit_size;
                let region_width = if unit_column + 1 < columns { unit_size } else { width - x };
                let region = Region { x, y, width: region_width, height: band_end - y };
                let unit = restoration.units[unit_row * columns + unit_column];
                filter_region(plane, &stripe, &region, unit, geometry.bit_depth);
            }
            y = band_end;
        }
        stripe_top += stripe_height as isize;
    }
    Ok(())
}

fn covers(buffer: &PlaneBuf, width: usize, height: usize) -> bool {
    buffer.width >= width
        && buffer.height >= height
        && buffer.stride >= buffer.width
        && buffer.data.len() >= buffer.stride * buffer.height
}

/// Out-of-range values would overflow the 32-bit sums dav1d relies on.
fn validate_unit(unit: &UnitFilter) -> Result<(), DecodeError> {
    let valid = match unit {
        UnitFilter::None => true,
        UnitFilter::Wiener { coefficients } => coefficients.iter().all(|pass| {
            (0..3).all(|i| (WIENER_TAPS_MIN[i]..=WIENER_TAPS_MAX[i]).contains(&pass[i]))
        }),
        UnitFilter::SelfGuided { set, weights } => {
            usize::from(*set) < SGR_PARAMS.len()
                && (0..2).all(|i| (SGR_WEIGHTS_MIN[i]..=SGR_WEIGHTS_MAX[i]).contains(&weights[i]))
        }
    };
    if valid { Ok(()) } else { Err(corrupt("unit parameters")) }
}

fn filter_region(
    plane: &mut PlaneBuf,
    stripe: &Stripe,
    region: &Region,
    unit: UnitFilter,
    bit_depth: u32,
) {
    match unit {
        UnitFilter::None => {}
        UnitFilter::Wiener { coefficients } => {
            let window = Window::gather(stripe, region);
            wiener(&window, region, &coefficients, bit_depth, plane);
        }
        UnitFilter::SelfGuided { set, weights } => {
            let window = Window::gather(stripe, region);
            self_guided(&window, region, usize::from(set), weights, bit_depth, plane);
        }
    }
}

/// The spec's get_source_sample for one stripe: rows inside the stripe come
/// from the CDEF output, at most two rows beyond it from the deblocked frame.
struct Stripe<'a> {
    cdef: &'a PlaneBuf,
    deblocked: &'a PlaneBuf,
    width: usize,
    height: usize,
    top: isize,
    bottom: isize,
}

impl Stripe<'_> {
    fn sample(&self, x: isize, y: isize) -> i32 {
        let x = x.clamp(0, self.width as isize - 1) as usize;
        let y = y.clamp(0, self.height as isize - 1);
        let value = if y < self.top {
            self.deblocked.get(x, y.max(self.top - STRIPE_CONTEXT) as usize)
        } else if y > self.bottom {
            self.deblocked.get(x, y.min(self.bottom + STRIPE_CONTEXT) as usize)
        } else {
            self.cdef.get(x, y as usize)
        };
        i32::from(value)
    }
}

/// A region's source samples plus BORDER samples of context on every side.
struct Window {
    samples: Vec<i32>,
    stride: usize,
}

impl Window {
    fn gather(stripe: &Stripe, region: &Region) -> Self {
        let stride = region.width + 2 * BORDER;
        let rows = region.height + 2 * BORDER;
        let mut samples = Vec::with_capacity(stride * rows);
        for row in 0..rows {
            let y = (region.y + row) as isize - BORDER as isize;
            for column in 0..stride {
                samples.push(stripe.sample((region.x + column) as isize - BORDER as isize, y));
            }
        }
        Self { samples, stride }
    }

    /// The sample at window coordinates; region sample (0, 0) is (BORDER, BORDER).
    fn at(&self, column: usize, row: usize) -> i64 {
        i64::from(self.samples[row * self.stride + column])
    }
}

/// The spec's Round2 with an arithmetic shift, as dav1d computes it.
fn round2(value: i64, bits: u32) -> i64 {
    if bits == 0 { value } else { (value + (1 << (bits - 1))) >> bits }
}

fn store(plane: &mut PlaneBuf, x: usize, y: usize, value: i64, bit_depth: u32) {
    plane.set(x, y, value.clamp(0, (1 << bit_depth) - 1) as u16);
}

fn wiener_taps(outer: [i16; 3]) -> [i64; WIENER_TAP_COUNT] {
    let [a, b, c] = outer.map(i64::from);
    [a, b, c, (1 << FILTER_BITS) - 2 * (a + b + c), c, b, a]
}

fn wiener(
    window: &Window,
    region: &Region,
    coefficients: &[[i16; 3]; 2],
    bit_depth: u32,
    plane: &mut PlaneBuf,
) {
    let vertical = wiener_taps(coefficients[0]);
    let horizontal = wiener_taps(coefficients[1]);
    let (round_horizontal, round_vertical) = if bit_depth == 12 {
        (
            WIENER_ROUND_HORIZONTAL + WIENER_ROUND_SHIFT_12_BIT,
            WIENER_ROUND_VERTICAL - WIENER_ROUND_SHIFT_12_BIT,
        )
    } else {
        (WIENER_ROUND_HORIZONTAL, WIENER_ROUND_VERTICAL)
    };
    let offset = 1i64 << (bit_depth + FILTER_BITS - round_horizontal - 1);
    let limit = (1i64 << (bit_depth + 1 + FILTER_BITS - round_horizontal)) - 1;

    let width = region.width;
    let rows = region.height + 2 * BORDER;
    let mut intermediate = vec![0i64; rows * width];
    for row in 0..rows {
        for column in 0..width {
            let sum: i64 = horizontal
                .iter()
                .enumerate()
                .map(|(t, tap)| tap * window.at(column + t, row))
                .sum();
            intermediate[row * width + column] =
                round2(sum, round_horizontal).clamp(-offset, limit - offset);
        }
    }
    for row in 0..region.height {
        for column in 0..width {
            let sum: i64 = vertical
                .iter()
                .enumerate()
                .map(|(t, tap)| tap * intermediate[(row + t) * width + column])
                .sum();
            let value = round2(sum, round_vertical);
            store(plane, region.x + column, region.y + row, value, bit_depth);
        }
    }
}

fn self_guided(
    window: &Window,
    region: &Region,
    set: usize,
    weights: [i16; 2],
    bit_depth: u32,
    plane: &mut PlaneBuf,
) {
    let [strength_large, strength_small] = SGR_PARAMS[set].map(i64::from);
    let large = (strength_large != 0)
        .then(|| box_filter(window, region, SGR_RADIUS_LARGE, strength_large, bit_depth));
    let small = (strength_small != 0)
        .then(|| box_filter(window, region, SGR_RADIUS_SMALL, strength_small, bit_depth));
    // The source keeps the remaining weight: the spec's w1 * u term.
    let weight_large = i64::from(weights[0]);
    let weight_small = (1 << SGRPROJ_PRJ_BITS) - i64::from(weights[0]) - i64::from(weights[1]);
    for row in 0..region.height {
        for column in 0..region.width {
            let index = row * region.width + column;
            let source = window.at(column + BORDER, row + BORDER) << SGRPROJ_RST_BITS;
            let mut value = source << SGRPROJ_PRJ_BITS;
            if let Some(filtered) = &large {
                value += weight_large * (filtered[index] - source);
            }
            if let Some(filtered) = &small {
                value += weight_small * (filtered[index] - source);
            }
            let value = round2(value, SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS);
            store(plane, region.x + column, region.y + row, value, bit_depth);
        }
    }
}

/// The spec's box_filter: one self-guided pass over a region, returning the
/// filtered samples (scaled by 1 << SGRPROJ_RST_BITS) in raster order.
fn box_filter(
    window: &Window,
    region: &Region,
    radius: usize,
    strength: i64,
    bit_depth: u32,
) -> Vec<i64> {
    let (scale_a, scale_b) = box_coefficients(window, region, radius, strength, bit_depth);
    let grid_width = region.width + 2;
    let grid = |values: &[i64], column: usize, row: usize| values[row * grid_width + column];
    let mut filtered = Vec::with_capacity(region.width * region.height);
    for row in 0..region.height {
        // The radius-2 pass only has coefficients on odd rows; even rows
        // average the odd rows around them, which doubles the weight sum.
        let odd = (region.y + row) & 1 == 1;
        for column in 0..region.width {
            let (center, middle) = (row + 1, column + 1);
            let (a, b, weight_bits) = if radius == SGR_RADIUS_LARGE && odd {
                let sum = |values: &[i64]| {
                    6 * grid(values, middle, center)
                        + 5 * (grid(values, middle - 1, center) + grid(values, middle + 1, center))
                };
                (sum(&scale_a), sum(&scale_b), 4)
            } else if radius == SGR_RADIUS_LARGE {
                let sum = |values: &[i64]| {
                    [center - 1, center + 1]
                        .iter()
                        .map(|&r| {
                            6 * grid(values, middle, r)
                                + 5 * (grid(values, middle - 1, r) + grid(values, middle + 1, r))
                        })
                        .sum::<i64>()
                };
                (sum(&scale_a), sum(&scale_b), 5)
            } else {
                let sum = |values: &[i64]| {
                    let cross = grid(values, middle, center - 1)
                        + grid(values, middle - 1, center)
                        + grid(values, middle, center)
                        + grid(values, middle + 1, center)
                        + grid(values, middle, center + 1);
                    let corners = grid(values, middle - 1, center - 1)
                        + grid(values, middle + 1, center - 1)
                        + grid(values, middle - 1, center + 1)
                        + grid(values, middle + 1, center + 1);
                    4 * cross + 3 * corners
                };
                (sum(&scale_a), sum(&scale_b), 5)
            };
            let source = window.at(column + BORDER, row + BORDER);
            let shift = SGRPROJ_SGR_BITS + weight_bits - SGRPROJ_RST_BITS;
            filtered.push(round2(a * source + b, shift));
        }
    }
    filtered
}

/// The spec's A and B arrays of box_filter for every sample of the region
/// and a one-sample ring around it, as two grids of (width + 2) columns.
fn box_coefficients(
    window: &Window,
    region: &Region,
    radius: usize,
    strength: i64,
    bit_depth: u32,
) -> (Vec<i64>, Vec<i64>) {
    let diameter = 2 * radius + 1;
    let count = (diameter * diameter) as i64;
    let one_over_count = ((1 << SGRPROJ_RECIP_BITS) + count / 2) / count;
    let extra_bits = bit_depth - 8;
    let grid_width = region.width + 2;
    let grid_height = region.height + 2;
    // Grid sample (0, 0) is region sample (-1, -1), window sample (2, 2).
    let first = BORDER - 1 - radius;

    let window_rows = grid_height + 2 * radius;
    let mut row_sums = vec![0i64; window_rows * grid_width];
    let mut row_squares = vec![0i64; window_rows * grid_width];
    for row in 0..window_rows {
        for column in 0..grid_width {
            let (sum, squares) = (0..diameter).fold((0, 0), |(sum, squares), dx| {
                let sample = window.at(first + column + dx, first + row);
                (sum + sample, squares + sample * sample)
            });
            row_sums[row * grid_width + column] = sum;
            row_squares[row * grid_width + column] = squares;
        }
    }

    let mut scale_a = Vec::with_capacity(grid_width * grid_height);
    let mut scale_b = Vec::with_capacity(grid_width * grid_height);
    for row in 0..grid_height {
        for column in 0..grid_width {
            let (sum, squares) = (row..row + diameter).fold((0, 0), |(sum, squares), r| {
                let index = r * grid_width + column;
                (sum + row_sums[index], squares + row_squares[index])
            });
            let mean_square = round2(squares, 2 * extra_bits);
            let mean = round2(sum, extra_bits);
            let variance = (mean_square * count - mean * mean).max(0);
            let z = round2(variance * strength, SGRPROJ_MTABLE_BITS);
            let a = if z >= SGR_Z_SATURATION {
                1 << SGRPROJ_SGR_BITS
            } else if z == 0 {
                1
            } else {
                ((z << SGRPROJ_SGR_BITS) + z / 2) / (z + 1)
            };
            let b = ((1 << SGRPROJ_SGR_BITS) - a) * sum * one_over_count;
            scale_a.push(a);
            scale_b.push(round2(b, SGRPROJ_RECIP_BITS));
        }
    }
    (scale_a, scale_b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_plane(width: usize, height: usize, value: u16) -> PlaneBuf {
        let mut plane = PlaneBuf::new(width, height);
        plane.data.fill(value);
        plane
    }

    fn uniform(unit_size: usize, size: (usize, usize), unit: UnitFilter) -> PlaneRestoration {
        let (columns, rows) = unit_grid(size.0, size.1, unit_size);
        PlaneRestoration { unit_size, units: vec![unit; columns * rows] }
    }

    /// Restores a flat 4:2:0 frame and checks every plane is unchanged.
    fn assert_flat_unchanged(unit: UnitFilter, bit_depth: u8, value: u16) {
        let sizes = [(150, 140), (75, 70), (75, 70)];
        let mut planes = sizes.map(|(w, h)| flat_plane(w + 5, h + 3, value));
        let deblocked = planes.clone();
        let restoration = [
            Some(uniform(64, sizes[0], unit)),
            Some(uniform(32, sizes[1], unit)),
            Some(uniform(32, sizes[2], unit)),
        ];
        restore(&mut planes, &deblocked, &sizes, true, bit_depth, &restoration).unwrap();
        assert_eq!(planes, deblocked, "{unit:?} at {bit_depth} bits");
    }

    #[test]
    fn unit_counts_follow_the_spec_rounding() {
        assert_eq!(unit_count(10, 64), 1);
        assert_eq!(unit_count(95, 64), 1);
        assert_eq!(unit_count(96, 64), 2);
        assert_eq!(unit_count(300, 128), 2);
        assert_eq!(unit_count(320, 128), 3);
        assert_eq!(unit_grid(1920, 1080, 256), (8, 4));
        assert_eq!(unit_grid(960, 540, 128), (8, 4));
    }

    #[test]
    fn wiener_keeps_a_flat_plane_flat() {
        let taps = [WIENER_TAPS_MID, WIENER_TAPS_MIN, WIENER_TAPS_MAX, [0, 0, 0]];
        for (bit_depth, value) in [(8, 255), (10, 700), (12, 4095)] {
            for vertical in taps {
                for horizontal in taps {
                    let coefficients = [vertical, horizontal];
                    assert_flat_unchanged(UnitFilter::Wiener { coefficients }, bit_depth, value);
                }
            }
        }
    }

    #[test]
    fn self_guided_keeps_a_flat_plane_flat() {
        // The rounded 1/n of box_filter makes bright flat areas drift by one
        // step under strong weights (dav1d agrees), so test moderate values.
        for (bit_depth, value) in [(8, 128), (10, 512), (12, 512)] {
            for set in 0..SGR_PARAMS.len() as u8 {
                let unit = UnitFilter::SelfGuided { set, weights: SGR_WEIGHTS_MID };
                assert_flat_unchanged(unit, bit_depth, value);
            }
        }
    }

    #[test]
    fn rows_beyond_a_stripe_come_from_the_deblocked_frame() {
        let size = (16, 128);
        let mut planes = [flat_plane(size.0, size.1, 100)];
        let deblocked = [flat_plane(size.0, size.1, 200)];
        let coefficients = [[0, 0, 40], [0, 0, 0]];
        let restoration =
            [Some(uniform(64, size, UnitFilter::Wiener { coefficients })), None, None];
        restore(&mut planes, &deblocked, &[size], false, 8, &restoration).unwrap();
        // Stripe 0 covers rows 0..=55 and stripe 1 rows 56..=119; the taps
        // reach one row away, so only rows next to a stripe edge change.
        let changed: Vec<usize> = (0..size.1).filter(|&y| planes[0].get(5, y) != 100).collect();
        assert_eq!(changed, [55, 56, 119, 120]);
    }
    #[test]
    fn superblocks_read_every_unit_once_in_raster_order() {
        let layouts = [(false, false), (true, false), (true, true)];
        for (width, height) in [(64, 64), (100, 37), (1000, 700), (333, 1500)] {
            for (subsampling_x, subsampling_y) in layouts {
                for (sb128, unit_log2) in [(false, [6, 5]), (false, [8, 7]), (true, [7, 6])] {
                    let chroma = (
                        (width + usize::from(subsampling_x)) >> u32::from(subsampling_x),
                        (height + usize::from(subsampling_y)) >> u32::from(subsampling_y),
                    );
                    let sizes = [(width, height), chroma, chroma];
                    let types = [RESTORATION_WIENER, RESTORATION_SGRPROJ, RESTORATION_SWITCHABLE];
                    let frame = FrameRestoration::new(
                        types,
                        unit_log2,
                        &sizes,
                        subsampling_x,
                        subsampling_y,
                    )
                    .unwrap();
                    let side = if sb128 { SUPERBLOCK_128_4X4 } else { SUPERBLOCK_4X4 };
                    let mut read = [vec![], vec![], vec![]];
                    for mi_row in (0..height.div_ceil(MI_SIZE)).step_by(side) {
                        let mut row_reads = [vec![], vec![], vec![]];
                        for mi_col in (0..width.div_ceil(MI_SIZE)).step_by(side) {
                            for (plane, reads) in row_reads.iter_mut().enumerate() {
                                let (rows, columns) =
                                    frame.superblock_units(plane, mi_row, mi_col, sb128);
                                reads.extend(
                                    rows.flat_map(|r| columns.clone().map(move |c| (r, c))),
                                );
                            }
                        }
                        // Within a superblock row, units come row by row.
                        for (plane, mut reads) in row_reads.into_iter().enumerate() {
                            reads.sort_unstable();
                            read[plane].extend(reads);
                        }
                    }
                    for (plane, reads) in read.iter().enumerate() {
                        let restoration = frame.planes[plane].as_ref().unwrap();
                        let (columns, rows) =
                            unit_grid(sizes[plane].0, sizes[plane].1, restoration.unit_size);
                        let expected: Vec<_> =
                            (0..rows).flat_map(|r| (0..columns).map(move |c| (r, c))).collect();
                        assert_eq!(*reads, expected, "{width}x{height} plane {plane}");
                    }
                }
            }
        }
    }

    #[test]
    fn monochrome_frames_have_only_a_luma_plane() {
        let types = [RESTORATION_WIENER, RESTORATION_NONE, RESTORATION_NONE];
        let frame = FrameRestoration::new(types, [6, 6], &[(200, 100)], false, false).unwrap();
        let luma = frame.planes[0].as_ref().unwrap();
        assert_eq!((luma.unit_size, luma.units.len()), (64, 6));
        assert!(frame.planes[1].is_none() && frame.planes[2].is_none());
    }
}
