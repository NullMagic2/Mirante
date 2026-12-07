//! Module: mirante_format_avif::av1::transform
//! Purpose: Inverse transforms (DCT, ADST, identity, Walsh-Hadamard) added onto
//! the predicted samples of one transform block.
//! Created: 2026-12-06
//! Architecture: Bit-exact port of dav1d's itx_1d.c kernels and the C driver in
//! itx_tmpl.c: row pass, rounding shift with clipping, column pass, then
//! (x + 8) >> 4 into the samples. Coefficients are natural row-major (row =
//! vertical frequency); dav1d's column-major storage only changes the gather.

use super::types::{DCT_DCT, TX_DIMENSIONS, TX_SIZES, WHT_WHT};

/// Largest transform side in samples.
const MAX_SIDE: usize = 64;
/// Only the lowest 32 frequencies of a 64-sample side can be coded.
const MAX_CODED_SIDE: usize = 32;
/// 1/sqrt(2) in Q8: scales 2:1 rectangles and the DC of every DCT.
const INV_SQRT2_Q8: i32 = 181;
const Q8_SHIFT: u32 = 8;
/// sqrt(2) - 1 in Q12, the fractional gain of the 4- and 16-point identities.
const SQRT2_MINUS_ONE_Q12: i32 = 1697;
/// Rounding shift from the column pass to the residual.
const OUTPUT_SHIFT: u32 = 4;
/// dav1d drops the two low bits of lossless (Walsh-Hadamard) coefficients.
const WHT_INPUT_SHIFT: u32 = 2;
/// Bits of the 8-bit intermediates, and how many more than the sample depth
/// the higher depths keep after the row pass and in the column pass.
const INTERMEDIATE_BITS_8BIT: u32 = 15;
const ROW_EXTRA_BITS: u32 = 7;
const COLUMN_EXTRA_BITS: u32 = 5;

/// Rounding shift between the two passes, by transform size (itx_tmpl.c).
const INTERMEDIATE_SHIFT: [u32; TX_SIZES] =
    [0, 1, 2, 2, 2, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind1d {
    Dct,
    Adst,
    FlipAdst,
    Identity,
}

/// (horizontal, vertical) kinds by transform type; in a type's name the first
/// word is the vertical transform, and V_/H_ name the non-identity direction.
const TYPE_KINDS: [(Kind1d, Kind1d); WHT_WHT] = {
    use Kind1d::{Adst, Dct, FlipAdst, Identity};
    [
        (Dct, Dct),
        (Dct, Adst),
        (Adst, Dct),
        (Adst, Adst),
        (Dct, FlipAdst),
        (FlipAdst, Dct),
        (FlipAdst, FlipAdst),
        (FlipAdst, Adst),
        (Adst, FlipAdst),
        (Identity, Identity),
        (Identity, Dct),
        (Dct, Identity),
        (Identity, Adst),
        (Adst, Identity),
        (Identity, FlipAdst),
        (FlipAdst, Identity),
    ]
};

/// Inclusive clipping range of the intermediate values of one pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bounds {
    min: i32,
    max: i32,
}

impl Bounds {
    fn signed_bits(bits: u32) -> Self {
        Self { min: -(1 << bits), max: (1 << bits) - 1 }
    }

    /// dav1d's row_clip and col_clip ranges for one bit depth.
    fn for_depth(bit_depth: u8) -> (Self, Self) {
        if bit_depth == 8 {
            let bounds = Self::signed_bits(INTERMEDIATE_BITS_8BIT);
            (bounds, bounds)
        } else {
            let depth = u32::from(bit_depth);
            (
                Self::signed_bits(depth + ROW_EXTRA_BITS),
                Self::signed_bits(depth + COLUMN_EXTRA_BITS),
            )
        }
    }
}

/// A 1-D inverse transform over `c[0]`, `c[stride]`, ... in place.
type Transform1d = fn(&mut [i32], usize, Bounds);

/// Size facts of one transform block that both passes need.
struct Shape {
    width: usize,
    height: usize,
    coded_width: usize,
    coded_height: usize,
    is_rect2: bool,
    shift: u32,
}

impl Shape {
    fn new(tx_size: usize) -> Self {
        let info = TX_DIMENSIONS[tx_size];
        let width = 4 * usize::from(info.w);
        let height = 4 * usize::from(info.h);
        Self {
            width,
            height,
            coded_width: width.min(MAX_CODED_SIDE),
            coded_height: height.min(MAX_CODED_SIDE),
            is_rect2: width == 2 * height || height == 2 * width,
            shift: INTERMEDIATE_SHIFT[tx_size],
        }
    }

    fn rounding(&self) -> i32 {
        (1 << self.shift) >> 1
    }
}

/// Adds the inverse transform of row-major `coefficients` (true transform size)
/// to the block at the start of `dst`, clipped to the sample range. `tx_type`
/// must be allowed for `tx_size`; `coefficients` may be left overwritten.
pub fn inverse_transform_add(
    dst: &mut [u16],
    stride: usize,
    coefficients: &mut [i32],
    tx_size: usize,
    tx_type: usize,
    bit_depth: u8,
) {
    let pixel_max = pixel_max_for(bit_depth);
    if tx_type == WHT_WHT {
        walsh_hadamard_add(dst, stride, coefficients, pixel_max);
        return;
    }
    let shape = Shape::new(tx_size);
    let Some(last_row) = last_nonzero_row(coefficients, &shape) else {
        return;
    };
    let dc_only =
        last_row == 0 && coefficients[1..shape.coded_width].iter().all(|&value| value == 0);
    if tx_type == DCT_DCT && dc_only {
        dc_only_add(dst, stride, coefficients[0], &shape, pixel_max);
    } else {
        let rows = last_row + 1;
        two_pass_add(dst, stride, coefficients, &shape, TYPE_KINDS[tx_type], rows, bit_depth);
    }
}

fn pixel_max_for(bit_depth: u8) -> i32 {
    (1 << bit_depth) - 1
}

/// Index of the last coefficient row holding a non-zero value; rows past it
/// transform to zero, so the row pass can skip them as dav1d does.
fn last_nonzero_row(coefficients: &[i32], shape: &Shape) -> Option<usize> {
    (0..shape.coded_height).rev().find(|&row| {
        let start = row * shape.width;
        coefficients[start..start + shape.coded_width].iter().any(|&value| value != 0)
    })
}

fn scale_inv_sqrt2(value: i32) -> i32 {
    (value * INV_SQRT2_Q8 + (1 << (Q8_SHIFT - 1))) >> Q8_SHIFT
}

/// dav1d's DC-only shortcut: every DCT output equals the DC scaled by
/// 1/sqrt(2), so both passes collapse to a single flat residual.
fn dc_only_add(dst: &mut [u16], stride: usize, dc: i32, shape: &Shape, pixel_max: i32) {
    let mut value = dc;
    if shape.is_rect2 {
        value = scale_inv_sqrt2(value);
    }
    value = scale_inv_sqrt2(value);
    value = (value + shape.rounding()) >> shape.shift;
    // The column pass's 1/sqrt(2) and the output rounding fused into one shift.
    let output_rounding = (1 << (Q8_SHIFT - 1)) + (1 << (Q8_SHIFT + OUTPUT_SHIFT - 1));
    let residual = (value * INV_SQRT2_Q8 + output_rounding) >> (Q8_SHIFT + OUTPUT_SHIFT);
    add_clipped(dst, stride, shape.width, shape.height, pixel_max, |_, _| residual);
}

fn two_pass_add(
    dst: &mut [u16],
    stride: usize,
    coefficients: &[i32],
    shape: &Shape,
    (horizontal, vertical): (Kind1d, Kind1d),
    rows: usize,
    bit_depth: u8,
) {
    let row_transform = select_1d(horizontal, shape.width);
    let column_transform = select_1d(vertical, shape.height);
    let (row_bounds, column_bounds) = Bounds::for_depth(bit_depth);
    let width = shape.width;

    let mut buffer = [0i32; MAX_SIDE * MAX_SIDE];
    let block = &mut buffer[..width * shape.height];
    for (row, source) in block.chunks_exact_mut(width).zip(coefficients.chunks(width)).take(rows) {
        for (value, &coefficient) in row.iter_mut().zip(&source[..shape.coded_width]) {
            *value = if shape.is_rect2 { scale_inv_sqrt2(coefficient) } else { coefficient };
        }
        row_transform(row, 1, row_bounds);
    }
    let rounding = shape.rounding();
    for value in &mut block[..rows * width] {
        *value = ((*value + rounding) >> shape.shift).clamp(column_bounds.min, column_bounds.max);
    }
    for column in 0..width {
        column_transform(&mut block[column..], width, column_bounds);
    }
    let output_rounding = 1 << (OUTPUT_SHIFT - 1);
    add_clipped(dst, stride, width, shape.height, pixel_max_for(bit_depth), |x, y| {
        (block[y * width + x] + output_rounding) >> OUTPUT_SHIFT
    });
}

/// The 4x4 lossless transform; dav1d applies no clipping or final shift here.
fn walsh_hadamard_add(dst: &mut [u16], stride: usize, coefficients: &[i32], pixel_max: i32) {
    const SIDE: usize = 4;
    let mut block = [0i32; SIDE * SIDE];
    for (value, &coefficient) in block.iter_mut().zip(coefficients) {
        *value = coefficient >> WHT_INPUT_SHIFT;
    }
    for row in block.chunks_exact_mut(SIDE) {
        walsh_hadamard4(row, 1);
    }
    for column in 0..SIDE {
        walsh_hadamard4(&mut block[column..], SIDE);
    }
    add_clipped(dst, stride, SIDE, SIDE, pixel_max, |x, y| block[y * SIDE + x]);
}

fn add_clipped(
    dst: &mut [u16],
    stride: usize,
    width: usize,
    height: usize,
    pixel_max: i32,
    residual: impl Fn(usize, usize) -> i32,
) {
    for (y, row) in dst.chunks_mut(stride).take(height).enumerate() {
        for (x, sample) in row[..width].iter_mut().enumerate() {
            *sample = (i32::from(*sample) + residual(x, y)).clamp(0, pixel_max) as u16;
        }
    }
}

/// The 1-D transform of `kind` over `length` samples. The bitstream's type
/// selection never pairs ADST with 32 or 64, nor identity with 64.
fn select_1d(kind: Kind1d, length: usize) -> Transform1d {
    match (kind, length) {
        (Kind1d::Dct, 4) => dct4,
        (Kind1d::Dct, 8) => dct8,
        (Kind1d::Dct, 16) => dct16,
        (Kind1d::Dct, 32) => dct32,
        (Kind1d::Dct, 64) => dct64,
        (Kind1d::Adst, 4) => |c, stride, bounds| run_adst(c, stride, bounds, false, adst4),
        (Kind1d::Adst, 8) => |c, stride, bounds| run_adst(c, stride, bounds, false, adst8),
        (Kind1d::Adst, 16) => |c, stride, bounds| run_adst(c, stride, bounds, false, adst16),
        (Kind1d::FlipAdst, 4) => |c, stride, bounds| run_adst(c, stride, bounds, true, adst4),
        (Kind1d::FlipAdst, 8) => |c, stride, bounds| run_adst(c, stride, bounds, true, adst8),
        (Kind1d::FlipAdst, 16) => |c, stride, bounds| run_adst(c, stride, bounds, true, adst16),
        (Kind1d::Identity, 4) => identity4,
        (Kind1d::Identity, 8) => identity8,
        (Kind1d::Identity, 16) => identity16,
        (Kind1d::Identity, 32) => identity32,
        _ => panic!("AV1 has no {kind:?} transform of {length} samples"),
    }
}

// The kernels below follow itx_1d.c statement by statement, keeping its names.
// Pairs like `in1 * (3784 - 4096) ... + in1` are dav1d's rewrite that keeps
// 12-bit intermediates inside i32.

fn dct4(c: &mut [i32], stride: usize, bounds: Bounds) {
    dct4_internal(c, stride, bounds, false);
}

fn dct8(c: &mut [i32], stride: usize, bounds: Bounds) {
    dct8_internal(c, stride, bounds, false);
}

fn dct16(c: &mut [i32], stride: usize, bounds: Bounds) {
    dct16_internal(c, stride, bounds, false);
}

fn dct32(c: &mut [i32], stride: usize, bounds: Bounds) {
    dct32_internal(c, stride, bounds, false);
}

/// `upper_half_zero` is set inside a 64-point DCT: frequencies past 32 are never
/// coded, so the upper half of every inner transform's input is zero.
fn dct4_internal(c: &mut [i32], stride: usize, bounds: Bounds, upper_half_zero: bool) {
    let clip = |value: i32| value.clamp(bounds.min, bounds.max);
    let in0 = c[0];
    let in1 = c[stride];

    let (t0, t1, t2, t3) = if upper_half_zero {
        (
            (in0 * 181 + 128) >> 8,
            (in0 * 181 + 128) >> 8,
            (in1 * 1567 + 2048) >> 12,
            (in1 * 3784 + 2048) >> 12,
        )
    } else {
        let in2 = c[2 * stride];
        let in3 = c[3 * stride];
        (
            ((in0 + in2) * 181 + 128) >> 8,
            ((in0 - in2) * 181 + 128) >> 8,
            ((in1 * 1567 - in3 * (3784 - 4096) + 2048) >> 12) - in3,
            ((in1 * (3784 - 4096) + in3 * 1567 + 2048) >> 12) + in1,
        )
    };

    c[0] = clip(t0 + t3);
    c[stride] = clip(t1 + t2);
    c[2 * stride] = clip(t1 - t2);
    c[3 * stride] = clip(t0 - t3);
}

fn dct8_internal(c: &mut [i32], stride: usize, bounds: Bounds, upper_half_zero: bool) {
    let clip = |value: i32| value.clamp(bounds.min, bounds.max);
    dct4_internal(c, stride * 2, bounds, upper_half_zero);

    let in1 = c[stride];
    let in3 = c[3 * stride];

    let (t4a, t5a, t6a, t7a) = if upper_half_zero {
        (
            (in1 * 799 + 2048) >> 12,
            (in3 * -2276 + 2048) >> 12,
            (in3 * 3406 + 2048) >> 12,
            (in1 * 4017 + 2048) >> 12,
        )
    } else {
        let in5 = c[5 * stride];
        let in7 = c[7 * stride];
        (
            ((in1 * 799 - in7 * (4017 - 4096) + 2048) >> 12) - in7,
            (in5 * 1703 - in3 * 1138 + 1024) >> 11,
            (in5 * 1138 + in3 * 1703 + 1024) >> 11,
            ((in1 * (4017 - 4096) + in7 * 799 + 2048) >> 12) + in1,
        )
    };

    let t4 = clip(t4a + t5a);
    let t5a = clip(t4a - t5a);
    let t7 = clip(t7a + t6a);
    let t6a = clip(t7a - t6a);

    let t5 = ((t6a - t5a) * 181 + 128) >> 8;
    let t6 = ((t6a + t5a) * 181 + 128) >> 8;

    let t0 = c[0];
    let t1 = c[2 * stride];
    let t2 = c[4 * stride];
    let t3 = c[6 * stride];

    c[0] = clip(t0 + t7);
    c[stride] = clip(t1 + t6);
    c[2 * stride] = clip(t2 + t5);
    c[3 * stride] = clip(t3 + t4);
    c[4 * stride] = clip(t3 - t4);
    c[5 * stride] = clip(t2 - t5);
    c[6 * stride] = clip(t1 - t6);
    c[7 * stride] = clip(t0 - t7);
}

fn dct16_internal(c: &mut [i32], stride: usize, bounds: Bounds, upper_half_zero: bool) {
    let clip = |value: i32| value.clamp(bounds.min, bounds.max);
    dct8_internal(c, stride * 2, bounds, upper_half_zero);

    let in1 = c[stride];
    let in3 = c[3 * stride];
    let in5 = c[5 * stride];
    let in7 = c[7 * stride];

    let (t8a, t9a, t10a, t11a, t12a, t13a, t14a, t15a) = if upper_half_zero {
        (
            (in1 * 401 + 2048) >> 12,
            (in7 * -2598 + 2048) >> 12,
            (in5 * 1931 + 2048) >> 12,
            (in3 * -1189 + 2048) >> 12,
            (in3 * 3920 + 2048) >> 12,
            (in5 * 3612 + 2048) >> 12,
            (in7 * 3166 + 2048) >> 12,
            (in1 * 4076 + 2048) >> 12,
        )
    } else {
        let in9 = c[9 * stride];
        let in11 = c[11 * stride];
        let in13 = c[13 * stride];
        let in15 = c[15 * stride];
        (
            ((in1 * 401 - in15 * (4076 - 4096) + 2048) >> 12) - in15,
            (in9 * 1583 - in7 * 1299 + 1024) >> 11,
            ((in5 * 1931 - in11 * (3612 - 4096) + 2048) >> 12) - in11,
            ((in13 * (3920 - 4096) - in3 * 1189 + 2048) >> 12) + in13,
            ((in13 * 1189 + in3 * (3920 - 4096) + 2048) >> 12) + in3,
            ((in5 * (3612 - 4096) + in11 * 1931 + 2048) >> 12) + in5,
            (in9 * 1299 + in7 * 1583 + 1024) >> 11,
            ((in1 * (4076 - 4096) + in15 * 401 + 2048) >> 12) + in1,
        )
    };

    let t8 = clip(t8a + t9a);
    let t9 = clip(t8a - t9a);
    let t10 = clip(t11a - t10a);
    let t11 = clip(t11a + t10a);
    let t12 = clip(t12a + t13a);
    let t13 = clip(t12a - t13a);
    let t14 = clip(t15a - t14a);
    let t15 = clip(t15a + t14a);

    let t9a = ((t14 * 1567 - t9 * (3784 - 4096) + 2048) >> 12) - t9;
    let t14a = ((t14 * (3784 - 4096) + t9 * 1567 + 2048) >> 12) + t14;
    let t10a = ((-(t13 * (3784 - 4096) + t10 * 1567) + 2048) >> 12) - t13;
    let t13a = ((t13 * 1567 - t10 * (3784 - 4096) + 2048) >> 12) - t10;

    let t8a = clip(t8 + t11);
    let t9 = clip(t9a + t10a);
    let t10 = clip(t9a - t10a);
    let t11a = clip(t8 - t11);
    let t12a = clip(t15 - t12);
    let t13 = clip(t14a - t13a);
    let t14 = clip(t14a + t13a);
    let t15a = clip(t15 + t12);

    let t10a = ((t13 - t10) * 181 + 128) >> 8;
    let t13a = ((t13 + t10) * 181 + 128) >> 8;
    let t11 = ((t12a - t11a) * 181 + 128) >> 8;
    let t12 = ((t12a + t11a) * 181 + 128) >> 8;

    let t0 = c[0];
    let t1 = c[2 * stride];
    let t2 = c[4 * stride];
    let t3 = c[6 * stride];
    let t4 = c[8 * stride];
    let t5 = c[10 * stride];
    let t6 = c[12 * stride];
    let t7 = c[14 * stride];

    c[0] = clip(t0 + t15a);
    c[stride] = clip(t1 + t14);
    c[2 * stride] = clip(t2 + t13a);
    c[3 * stride] = clip(t3 + t12);
    c[4 * stride] = clip(t4 + t11);
    c[5 * stride] = clip(t5 + t10a);
    c[6 * stride] = clip(t6 + t9);
    c[7 * stride] = clip(t7 + t8a);
    c[8 * stride] = clip(t7 - t8a);
    c[9 * stride] = clip(t6 - t9);
    c[10 * stride] = clip(t5 - t10a);
    c[11 * stride] = clip(t4 - t11);
    c[12 * stride] = clip(t3 - t12);
    c[13 * stride] = clip(t2 - t13a);
    c[14 * stride] = clip(t1 - t14);
    c[15 * stride] = clip(t0 - t15a);
}

fn dct32_internal(c: &mut [i32], stride: usize, bounds: Bounds, upper_half_zero: bool) {
    let clip = |value: i32| value.clamp(bounds.min, bounds.max);
    dct16_internal(c, stride * 2, bounds, upper_half_zero);

    let in1 = c[stride];
    let in3 = c[3 * stride];
    let in5 = c[5 * stride];
    let in7 = c[7 * stride];
    let in9 = c[9 * stride];
    let in11 = c[11 * stride];
    let in13 = c[13 * stride];
    let in15 = c[15 * stride];

    let (
        t16a,
        t17a,
        t18a,
        t19a,
        t20a,
        t21a,
        t22a,
        t23a,
        t24a,
        t25a,
        t26a,
        t27a,
        t28a,
        t29a,
        t30a,
        t31a,
    ) = if upper_half_zero {
        (
            (in1 * 201 + 2048) >> 12,
            (in15 * -2751 + 2048) >> 12,
            (in9 * 1751 + 2048) >> 12,
            (in7 * -1380 + 2048) >> 12,
            (in5 * 995 + 2048) >> 12,
            (in11 * -2106 + 2048) >> 12,
            (in13 * 2440 + 2048) >> 12,
            (in3 * -601 + 2048) >> 12,
            (in3 * 4052 + 2048) >> 12,
            (in13 * 3290 + 2048) >> 12,
            (in11 * 3513 + 2048) >> 12,
            (in5 * 3973 + 2048) >> 12,
            (in7 * 3857 + 2048) >> 12,
            (in9 * 3703 + 2048) >> 12,
            (in15 * 3035 + 2048) >> 12,
            (in1 * 4091 + 2048) >> 12,
        )
    } else {
        let in17 = c[17 * stride];
        let in19 = c[19 * stride];
        let in21 = c[21 * stride];
        let in23 = c[23 * stride];
        let in25 = c[25 * stride];
        let in27 = c[27 * stride];
        let in29 = c[29 * stride];
        let in31 = c[31 * stride];
        (
            ((in1 * 201 - in31 * (4091 - 4096) + 2048) >> 12) - in31,
            ((in17 * (3035 - 4096) - in15 * 2751 + 2048) >> 12) + in17,
            ((in9 * 1751 - in23 * (3703 - 4096) + 2048) >> 12) - in23,
            ((in25 * (3857 - 4096) - in7 * 1380 + 2048) >> 12) + in25,
            ((in5 * 995 - in27 * (3973 - 4096) + 2048) >> 12) - in27,
            ((in21 * (3513 - 4096) - in11 * 2106 + 2048) >> 12) + in21,
            (in13 * 1220 - in19 * 1645 + 1024) >> 11,
            ((in29 * (4052 - 4096) - in3 * 601 + 2048) >> 12) + in29,
            ((in29 * 601 + in3 * (4052 - 4096) + 2048) >> 12) + in3,
            (in13 * 1645 + in19 * 1220 + 1024) >> 11,
            ((in21 * 2106 + in11 * (3513 - 4096) + 2048) >> 12) + in11,
            ((in5 * (3973 - 4096) + in27 * 995 + 2048) >> 12) + in5,
            ((in25 * 1380 + in7 * (3857 - 4096) + 2048) >> 12) + in7,
            ((in9 * (3703 - 4096) + in23 * 1751 + 2048) >> 12) + in9,
            ((in17 * 2751 + in15 * (3035 - 4096) + 2048) >> 12) + in15,
            ((in1 * (4091 - 4096) + in31 * 201 + 2048) >> 12) + in1,
        )
    };

    let t16 = clip(t16a + t17a);
    let t17 = clip(t16a - t17a);
    let t18 = clip(t19a - t18a);
    let t19 = clip(t19a + t18a);
    let t20 = clip(t20a + t21a);
    let t21 = clip(t20a - t21a);
    let t22 = clip(t23a - t22a);
    let t23 = clip(t23a + t22a);
    let t24 = clip(t24a + t25a);
    let t25 = clip(t24a - t25a);
    let t26 = clip(t27a - t26a);
    let t27 = clip(t27a + t26a);
    let t28 = clip(t28a + t29a);
    let t29 = clip(t28a - t29a);
    let t30 = clip(t31a - t30a);
    let t31 = clip(t31a + t30a);

    let t17a = ((t30 * 799 - t17 * (4017 - 4096) + 2048) >> 12) - t17;
    let t30a = ((t30 * (4017 - 4096) + t17 * 799 + 2048) >> 12) + t30;
    let t18a = ((-(t29 * (4017 - 4096) + t18 * 799) + 2048) >> 12) - t29;
    let t29a = ((t29 * 799 - t18 * (4017 - 4096) + 2048) >> 12) - t18;
    let t21a = (t26 * 1703 - t21 * 1138 + 1024) >> 11;
    let t26a = (t26 * 1138 + t21 * 1703 + 1024) >> 11;
    let t22a = (-(t25 * 1138 + t22 * 1703) + 1024) >> 11;
    let t25a = (t25 * 1703 - t22 * 1138 + 1024) >> 11;

    let t16a = clip(t16 + t19);
    let t17 = clip(t17a + t18a);
    let t18 = clip(t17a - t18a);
    let t19a = clip(t16 - t19);
    let t20a = clip(t23 - t20);
    let t21 = clip(t22a - t21a);
    let t22 = clip(t22a + t21a);
    let t23a = clip(t23 + t20);
    let t24a = clip(t24 + t27);
    let t25 = clip(t25a + t26a);
    let t26 = clip(t25a - t26a);
    let t27a = clip(t24 - t27);
    let t28a = clip(t31 - t28);
    let t29 = clip(t30a - t29a);
    let t30 = clip(t30a + t29a);
    let t31a = clip(t31 + t28);

    let t18a = ((t29 * 1567 - t18 * (3784 - 4096) + 2048) >> 12) - t18;
    let t29a = ((t29 * (3784 - 4096) + t18 * 1567 + 2048) >> 12) + t29;
    let t19 = ((t28a * 1567 - t19a * (3784 - 4096) + 2048) >> 12) - t19a;
    let t28 = ((t28a * (3784 - 4096) + t19a * 1567 + 2048) >> 12) + t28a;
    let t20 = ((-(t27a * (3784 - 4096) + t20a * 1567) + 2048) >> 12) - t27a;
    let t27 = ((t27a * 1567 - t20a * (3784 - 4096) + 2048) >> 12) - t20a;
    let t21a = ((-(t26 * (3784 - 4096) + t21 * 1567) + 2048) >> 12) - t26;
    let t26a = ((t26 * 1567 - t21 * (3784 - 4096) + 2048) >> 12) - t21;

    let t16 = clip(t16a + t23a);
    let t17a = clip(t17 + t22);
    let t18 = clip(t18a + t21a);
    let t19a = clip(t19 + t20);
    let t20a = clip(t19 - t20);
    let t21 = clip(t18a - t21a);
    let t22a = clip(t17 - t22);
    let t23 = clip(t16a - t23a);
    let t24 = clip(t31a - t24a);
    let t25a = clip(t30 - t25);
    let t26 = clip(t29a - t26a);
    let t27a = clip(t28 - t27);
    let t28a = clip(t28 + t27);
    let t29 = clip(t29a + t26a);
    let t30a = clip(t30 + t25);
    let t31 = clip(t31a + t24a);

    let t20 = ((t27a - t20a) * 181 + 128) >> 8;
    let t27 = ((t27a + t20a) * 181 + 128) >> 8;
    let t21a = ((t26 - t21) * 181 + 128) >> 8;
    let t26a = ((t26 + t21) * 181 + 128) >> 8;
    let t22 = ((t25a - t22a) * 181 + 128) >> 8;
    let t25 = ((t25a + t22a) * 181 + 128) >> 8;
    let t23a = ((t24 - t23) * 181 + 128) >> 8;
    let t24a = ((t24 + t23) * 181 + 128) >> 8;

    let t0 = c[0];
    let t1 = c[2 * stride];
    let t2 = c[4 * stride];
    let t3 = c[6 * stride];
    let t4 = c[8 * stride];
    let t5 = c[10 * stride];
    let t6 = c[12 * stride];
    let t7 = c[14 * stride];
    let t8 = c[16 * stride];
    let t9 = c[18 * stride];
    let t10 = c[20 * stride];
    let t11 = c[22 * stride];
    let t12 = c[24 * stride];
    let t13 = c[26 * stride];
    let t14 = c[28 * stride];
    let t15 = c[30 * stride];

    c[0] = clip(t0 + t31);
    c[stride] = clip(t1 + t30a);
    c[2 * stride] = clip(t2 + t29);
    c[3 * stride] = clip(t3 + t28a);
    c[4 * stride] = clip(t4 + t27);
    c[5 * stride] = clip(t5 + t26a);
    c[6 * stride] = clip(t6 + t25);
    c[7 * stride] = clip(t7 + t24a);
    c[8 * stride] = clip(t8 + t23a);
    c[9 * stride] = clip(t9 + t22);
    c[10 * stride] = clip(t10 + t21a);
    c[11 * stride] = clip(t11 + t20);
    c[12 * stride] = clip(t12 + t19a);
    c[13 * stride] = clip(t13 + t18);
    c[14 * stride] = clip(t14 + t17a);
    c[15 * stride] = clip(t15 + t16);
    c[16 * stride] = clip(t15 - t16);
    c[17 * stride] = clip(t14 - t17a);
    c[18 * stride] = clip(t13 - t18);
    c[19 * stride] = clip(t12 - t19a);
    c[20 * stride] = clip(t11 - t20);
    c[21 * stride] = clip(t10 - t21a);
    c[22 * stride] = clip(t9 - t22);
    c[23 * stride] = clip(t8 - t23a);
    c[24 * stride] = clip(t7 - t24a);
    c[25 * stride] = clip(t6 - t25);
    c[26 * stride] = clip(t5 - t26a);
    c[27 * stride] = clip(t4 - t27);
    c[28 * stride] = clip(t3 - t28a);
    c[29 * stride] = clip(t2 - t29);
    c[30 * stride] = clip(t1 - t30a);
    c[31 * stride] = clip(t0 - t31);
}

fn dct64(c: &mut [i32], stride: usize, bounds: Bounds) {
    let clip = |value: i32| value.clamp(bounds.min, bounds.max);
    dct32_internal(c, stride * 2, bounds, true);

    let in1 = c[stride];
    let in3 = c[3 * stride];
    let in5 = c[5 * stride];
    let in7 = c[7 * stride];
    let in9 = c[9 * stride];
    let in11 = c[11 * stride];
    let in13 = c[13 * stride];
    let in15 = c[15 * stride];
    let in17 = c[17 * stride];
    let in19 = c[19 * stride];
    let in21 = c[21 * stride];
    let in23 = c[23 * stride];
    let in25 = c[25 * stride];
    let in27 = c[27 * stride];
    let in29 = c[29 * stride];
    let in31 = c[31 * stride];

    let t32a = (in1 * 101 + 2048) >> 12;
    let t33a = (in31 * -2824 + 2048) >> 12;
    let t34a = (in17 * 1660 + 2048) >> 12;
    let t35a = (in15 * -1474 + 2048) >> 12;
    let t36a = (in9 * 897 + 2048) >> 12;
    let t37a = (in23 * -2191 + 2048) >> 12;
    let t38a = (in25 * 2359 + 2048) >> 12;
    let t39a = (in7 * -700 + 2048) >> 12;
    let t40a = (in5 * 501 + 2048) >> 12;
    let t41a = (in27 * -2520 + 2048) >> 12;
    let t42a = (in21 * 2019 + 2048) >> 12;
    let t43a = (in11 * -1092 + 2048) >> 12;
    let t44a = (in13 * 1285 + 2048) >> 12;
    let t45a = (in19 * -1842 + 2048) >> 12;
    let t46a = (in29 * 2675 + 2048) >> 12;
    let t47a = (in3 * -301 + 2048) >> 12;
    let t48a = (in3 * 4085 + 2048) >> 12;
    let t49a = (in29 * 3102 + 2048) >> 12;
    let t50a = (in19 * 3659 + 2048) >> 12;
    let t51a = (in13 * 3889 + 2048) >> 12;
    let t52a = (in11 * 3948 + 2048) >> 12;
    let t53a = (in21 * 3564 + 2048) >> 12;
    let t54a = (in27 * 3229 + 2048) >> 12;
    let t55a = (in5 * 4065 + 2048) >> 12;
    let t56a = (in7 * 4036 + 2048) >> 12;
    let t57a = (in25 * 3349 + 2048) >> 12;
    let t58a = (in23 * 3461 + 2048) >> 12;
    let t59a = (in9 * 3996 + 2048) >> 12;
    let t60a = (in15 * 3822 + 2048) >> 12;
    let t61a = (in17 * 3745 + 2048) >> 12;
    let t62a = (in31 * 2967 + 2048) >> 12;
    let t63a = (in1 * 4095 + 2048) >> 12;

    let t32 = clip(t32a + t33a);
    let t33 = clip(t32a - t33a);
    let t34 = clip(t35a - t34a);
    let t35 = clip(t35a + t34a);
    let t36 = clip(t36a + t37a);
    let t37 = clip(t36a - t37a);
    let t38 = clip(t39a - t38a);
    let t39 = clip(t39a + t38a);
    let t40 = clip(t40a + t41a);
    let t41 = clip(t40a - t41a);
    let t42 = clip(t43a - t42a);
    let t43 = clip(t43a + t42a);
    let t44 = clip(t44a + t45a);
    let t45 = clip(t44a - t45a);
    let t46 = clip(t47a - t46a);
    let t47 = clip(t47a + t46a);
    let t48 = clip(t48a + t49a);
    let t49 = clip(t48a - t49a);
    let t50 = clip(t51a - t50a);
    let t51 = clip(t51a + t50a);
    let t52 = clip(t52a + t53a);
    let t53 = clip(t52a - t53a);
    let t54 = clip(t55a - t54a);
    let t55 = clip(t55a + t54a);
    let t56 = clip(t56a + t57a);
    let t57 = clip(t56a - t57a);
    let t58 = clip(t59a - t58a);
    let t59 = clip(t59a + t58a);
    let t60 = clip(t60a + t61a);
    let t61 = clip(t60a - t61a);
    let t62 = clip(t63a - t62a);
    let t63 = clip(t63a + t62a);

    let t33a = ((t33 * (4096 - 4076) + t62 * 401 + 2048) >> 12) - t33;
    let t34a = ((t34 * -401 + t61 * (4096 - 4076) + 2048) >> 12) - t61;
    let t37a = (t37 * -1299 + t58 * 1583 + 1024) >> 11;
    let t38a = (t38 * -1583 + t57 * -1299 + 1024) >> 11;
    let t41a = ((t41 * (4096 - 3612) + t54 * 1931 + 2048) >> 12) - t41;
    let t42a = ((t42 * -1931 + t53 * (4096 - 3612) + 2048) >> 12) - t53;
    let t45a = ((t45 * -1189 + t50 * (3920 - 4096) + 2048) >> 12) + t50;
    let t46a = ((t46 * (4096 - 3920) + t49 * -1189 + 2048) >> 12) - t46;
    let t49a = ((t46 * -1189 + t49 * (3920 - 4096) + 2048) >> 12) + t49;
    let t50a = ((t45 * (3920 - 4096) + t50 * 1189 + 2048) >> 12) + t45;
    let t53a = ((t42 * (4096 - 3612) + t53 * 1931 + 2048) >> 12) - t42;
    let t54a = ((t41 * 1931 + t54 * (3612 - 4096) + 2048) >> 12) + t54;
    let t57a = (t38 * -1299 + t57 * 1583 + 1024) >> 11;
    let t58a = (t37 * 1583 + t58 * 1299 + 1024) >> 11;
    let t61a = ((t34 * (4096 - 4076) + t61 * 401 + 2048) >> 12) - t34;
    let t62a = ((t33 * 401 + t62 * (4076 - 4096) + 2048) >> 12) + t62;

    let t32a = clip(t32 + t35);
    let t33 = clip(t33a + t34a);
    let t34 = clip(t33a - t34a);
    let t35a = clip(t32 - t35);
    let t36a = clip(t39 - t36);
    let t37 = clip(t38a - t37a);
    let t38 = clip(t38a + t37a);
    let t39a = clip(t39 + t36);
    let t40a = clip(t40 + t43);
    let t41 = clip(t41a + t42a);
    let t42 = clip(t41a - t42a);
    let t43a = clip(t40 - t43);
    let t44a = clip(t47 - t44);
    let t45 = clip(t46a - t45a);
    let t46 = clip(t46a + t45a);
    let t47a = clip(t47 + t44);
    let t48a = clip(t48 + t51);
    let t49 = clip(t49a + t50a);
    let t50 = clip(t49a - t50a);
    let t51a = clip(t48 - t51);
    let t52a = clip(t55 - t52);
    let t53 = clip(t54a - t53a);
    let t54 = clip(t54a + t53a);
    let t55a = clip(t55 + t52);
    let t56a = clip(t56 + t59);
    let t57 = clip(t57a + t58a);
    let t58 = clip(t57a - t58a);
    let t59a = clip(t56 - t59);
    let t60a = clip(t63 - t60);
    let t61 = clip(t62a - t61a);
    let t62 = clip(t62a + t61a);
    let t63a = clip(t63 + t60);

    let t34a = ((t34 * (4096 - 4017) + t61 * 799 + 2048) >> 12) - t34;
    let t35 = ((t35a * (4096 - 4017) + t60a * 799 + 2048) >> 12) - t35a;
    let t36 = ((t36a * -799 + t59a * (4096 - 4017) + 2048) >> 12) - t59a;
    let t37a = ((t37 * -799 + t58 * (4096 - 4017) + 2048) >> 12) - t58;
    let t42a = (t42 * -1138 + t53 * 1703 + 1024) >> 11;
    let t43 = (t43a * -1138 + t52a * 1703 + 1024) >> 11;
    let t44 = (t44a * -1703 + t51a * -1138 + 1024) >> 11;
    let t45a = (t45 * -1703 + t50 * -1138 + 1024) >> 11;
    let t50a = (t45 * -1138 + t50 * 1703 + 1024) >> 11;
    let t51 = (t44a * -1138 + t51a * 1703 + 1024) >> 11;
    let t52 = (t43a * 1703 + t52a * 1138 + 1024) >> 11;
    let t53a = (t42 * 1703 + t53 * 1138 + 1024) >> 11;
    let t58a = ((t37 * (4096 - 4017) + t58 * 799 + 2048) >> 12) - t37;
    let t59 = ((t36a * (4096 - 4017) + t59a * 799 + 2048) >> 12) - t36a;
    let t60 = ((t35a * 799 + t60a * (4017 - 4096) + 2048) >> 12) + t60a;
    let t61a = ((t34 * 799 + t61 * (4017 - 4096) + 2048) >> 12) + t61;

    let t32 = clip(t32a + t39a);
    let t33a = clip(t33 + t38);
    let t34 = clip(t34a + t37a);
    let t35a = clip(t35 + t36);
    let t36a = clip(t35 - t36);
    let t37 = clip(t34a - t37a);
    let t38a = clip(t33 - t38);
    let t39 = clip(t32a - t39a);
    let t40 = clip(t47a - t40a);
    let t41a = clip(t46 - t41);
    let t42 = clip(t45a - t42a);
    let t43a = clip(t44 - t43);
    let t44a = clip(t44 + t43);
    let t45 = clip(t45a + t42a);
    let t46a = clip(t46 + t41);
    let t47 = clip(t47a + t40a);
    let t48 = clip(t48a + t55a);
    let t49a = clip(t49 + t54);
    let t50 = clip(t50a + t53a);
    let t51a = clip(t51 + t52);
    let t52a = clip(t51 - t52);
    let t53 = clip(t50a - t53a);
    let t54a = clip(t49 - t54);
    let t55 = clip(t48a - t55a);
    let t56 = clip(t63a - t56a);
    let t57a = clip(t62 - t57);
    let t58 = clip(t61a - t58a);
    let t59a = clip(t60 - t59);
    let t60a = clip(t60 + t59);
    let t61 = clip(t61a + t58a);
    let t62a = clip(t62 + t57);
    let t63 = clip(t63a + t56a);

    let t36 = ((t36a * (4096 - 3784) + t59a * 1567 + 2048) >> 12) - t36a;
    let t37a = ((t37 * (4096 - 3784) + t58 * 1567 + 2048) >> 12) - t37;
    let t38 = ((t38a * (4096 - 3784) + t57a * 1567 + 2048) >> 12) - t38a;
    let t39a = ((t39 * (4096 - 3784) + t56 * 1567 + 2048) >> 12) - t39;
    let t40a = ((t40 * -1567 + t55 * (4096 - 3784) + 2048) >> 12) - t55;
    let t41 = ((t41a * -1567 + t54a * (4096 - 3784) + 2048) >> 12) - t54a;
    let t42a = ((t42 * -1567 + t53 * (4096 - 3784) + 2048) >> 12) - t53;
    let t43 = ((t43a * -1567 + t52a * (4096 - 3784) + 2048) >> 12) - t52a;
    let t52 = ((t43a * (4096 - 3784) + t52a * 1567 + 2048) >> 12) - t43a;
    let t53a = ((t42 * (4096 - 3784) + t53 * 1567 + 2048) >> 12) - t42;
    let t54 = ((t41a * (4096 - 3784) + t54a * 1567 + 2048) >> 12) - t41a;
    let t55a = ((t40 * (4096 - 3784) + t55 * 1567 + 2048) >> 12) - t40;
    let t56a = ((t39 * 1567 + t56 * (3784 - 4096) + 2048) >> 12) + t56;
    let t57 = ((t38a * 1567 + t57a * (3784 - 4096) + 2048) >> 12) + t57a;
    let t58a = ((t37 * 1567 + t58 * (3784 - 4096) + 2048) >> 12) + t58;
    let t59 = ((t36a * 1567 + t59a * (3784 - 4096) + 2048) >> 12) + t59a;

    let t32a = clip(t32 + t47);
    let t33 = clip(t33a + t46a);
    let t34a = clip(t34 + t45);
    let t35 = clip(t35a + t44a);
    let t36a = clip(t36 + t43);
    let t37 = clip(t37a + t42a);
    let t38a = clip(t38 + t41);
    let t39 = clip(t39a + t40a);
    let t40 = clip(t39a - t40a);
    let t41a = clip(t38 - t41);
    let t42 = clip(t37a - t42a);
    let t43a = clip(t36 - t43);
    let t44 = clip(t35a - t44a);
    let t45a = clip(t34 - t45);
    let t46 = clip(t33a - t46a);
    let t47a = clip(t32 - t47);
    let t48a = clip(t63 - t48);
    let t49 = clip(t62a - t49a);
    let t50a = clip(t61 - t50);
    let t51 = clip(t60a - t51a);
    let t52a = clip(t59 - t52);
    let t53 = clip(t58a - t53a);
    let t54a = clip(t57 - t54);
    let t55 = clip(t56a - t55a);
    let t56 = clip(t56a + t55a);
    let t57a = clip(t57 + t54);
    let t58 = clip(t58a + t53a);
    let t59a = clip(t59 + t52);
    let t60 = clip(t60a + t51a);
    let t61a = clip(t61 + t50);
    let t62 = clip(t62a + t49a);
    let t63a = clip(t63 + t48);

    let t40a = ((t55 - t40) * 181 + 128) >> 8;
    let t41 = ((t54a - t41a) * 181 + 128) >> 8;
    let t42a = ((t53 - t42) * 181 + 128) >> 8;
    let t43 = ((t52a - t43a) * 181 + 128) >> 8;
    let t44a = ((t51 - t44) * 181 + 128) >> 8;
    let t45 = ((t50a - t45a) * 181 + 128) >> 8;
    let t46a = ((t49 - t46) * 181 + 128) >> 8;
    let t47 = ((t48a - t47a) * 181 + 128) >> 8;
    let t48 = ((t47a + t48a) * 181 + 128) >> 8;
    let t49a = ((t46 + t49) * 181 + 128) >> 8;
    let t50 = ((t45a + t50a) * 181 + 128) >> 8;
    let t51a = ((t44 + t51) * 181 + 128) >> 8;
    let t52 = ((t43a + t52a) * 181 + 128) >> 8;
    let t53a = ((t42 + t53) * 181 + 128) >> 8;
    let t54 = ((t41a + t54a) * 181 + 128) >> 8;
    let t55a = ((t40 + t55) * 181 + 128) >> 8;

    let t0 = c[0];
    let t1 = c[2 * stride];
    let t2 = c[4 * stride];
    let t3 = c[6 * stride];
    let t4 = c[8 * stride];
    let t5 = c[10 * stride];
    let t6 = c[12 * stride];
    let t7 = c[14 * stride];
    let t8 = c[16 * stride];
    let t9 = c[18 * stride];
    let t10 = c[20 * stride];
    let t11 = c[22 * stride];
    let t12 = c[24 * stride];
    let t13 = c[26 * stride];
    let t14 = c[28 * stride];
    let t15 = c[30 * stride];
    let t16 = c[32 * stride];
    let t17 = c[34 * stride];
    let t18 = c[36 * stride];
    let t19 = c[38 * stride];
    let t20 = c[40 * stride];
    let t21 = c[42 * stride];
    let t22 = c[44 * stride];
    let t23 = c[46 * stride];
    let t24 = c[48 * stride];
    let t25 = c[50 * stride];
    let t26 = c[52 * stride];
    let t27 = c[54 * stride];
    let t28 = c[56 * stride];
    let t29 = c[58 * stride];
    let t30 = c[60 * stride];
    let t31 = c[62 * stride];

    c[0] = clip(t0 + t63a);
    c[stride] = clip(t1 + t62);
    c[2 * stride] = clip(t2 + t61a);
    c[3 * stride] = clip(t3 + t60);
    c[4 * stride] = clip(t4 + t59a);
    c[5 * stride] = clip(t5 + t58);
    c[6 * stride] = clip(t6 + t57a);
    c[7 * stride] = clip(t7 + t56);
    c[8 * stride] = clip(t8 + t55a);
    c[9 * stride] = clip(t9 + t54);
    c[10 * stride] = clip(t10 + t53a);
    c[11 * stride] = clip(t11 + t52);
    c[12 * stride] = clip(t12 + t51a);
    c[13 * stride] = clip(t13 + t50);
    c[14 * stride] = clip(t14 + t49a);
    c[15 * stride] = clip(t15 + t48);
    c[16 * stride] = clip(t16 + t47);
    c[17 * stride] = clip(t17 + t46a);
    c[18 * stride] = clip(t18 + t45);
    c[19 * stride] = clip(t19 + t44a);
    c[20 * stride] = clip(t20 + t43);
    c[21 * stride] = clip(t21 + t42a);
    c[22 * stride] = clip(t22 + t41);
    c[23 * stride] = clip(t23 + t40a);
    c[24 * stride] = clip(t24 + t39);
    c[25 * stride] = clip(t25 + t38a);
    c[26 * stride] = clip(t26 + t37);
    c[27 * stride] = clip(t27 + t36a);
    c[28 * stride] = clip(t28 + t35);
    c[29 * stride] = clip(t29 + t34a);
    c[30 * stride] = clip(t30 + t33);
    c[31 * stride] = clip(t31 + t32a);
    c[32 * stride] = clip(t31 - t32a);
    c[33 * stride] = clip(t30 - t33);
    c[34 * stride] = clip(t29 - t34a);
    c[35 * stride] = clip(t28 - t35);
    c[36 * stride] = clip(t27 - t36a);
    c[37 * stride] = clip(t26 - t37);
    c[38 * stride] = clip(t25 - t38a);
    c[39 * stride] = clip(t24 - t39);
    c[40 * stride] = clip(t23 - t40a);
    c[41 * stride] = clip(t22 - t41);
    c[42 * stride] = clip(t21 - t42a);
    c[43 * stride] = clip(t20 - t43);
    c[44 * stride] = clip(t19 - t44a);
    c[45 * stride] = clip(t18 - t45);
    c[46 * stride] = clip(t17 - t46a);
    c[47 * stride] = clip(t16 - t47);
    c[48 * stride] = clip(t15 - t48);
    c[49 * stride] = clip(t14 - t49a);
    c[50 * stride] = clip(t13 - t50);
    c[51 * stride] = clip(t12 - t51a);
    c[52 * stride] = clip(t11 - t52);
    c[53 * stride] = clip(t10 - t53a);
    c[54 * stride] = clip(t9 - t54);
    c[55 * stride] = clip(t8 - t55a);
    c[56 * stride] = clip(t7 - t56);
    c[57 * stride] = clip(t6 - t57a);
    c[58 * stride] = clip(t5 - t58);
    c[59 * stride] = clip(t4 - t59a);
    c[60 * stride] = clip(t3 - t60);
    c[61 * stride] = clip(t2 - t61a);
    c[62 * stride] = clip(t1 - t62);
    c[63 * stride] = clip(t0 - t63a);
}

/// Gathers one vector, runs an ADST kernel and stores it, reversed for FLIPADST.
fn run_adst<const N: usize>(
    c: &mut [i32],
    stride: usize,
    bounds: Bounds,
    flip: bool,
    kernel: fn(&[i32; N], Bounds) -> [i32; N],
) {
    let input: [i32; N] = std::array::from_fn(|index| c[index * stride]);
    for (index, value) in kernel(&input, bounds).into_iter().enumerate() {
        let position = if flip { N - 1 - index } else { index };
        c[position * stride] = value;
    }
}

fn adst4(input: &[i32; 4], _bounds: Bounds) -> [i32; 4] {
    let mut out = [0; 4];
    let in0 = input[0];
    let in1 = input[1];
    let in2 = input[2];
    let in3 = input[3];

    out[0] =
        ((1321 * in0 + (3803 - 4096) * in2 + (2482 - 4096) * in3 + (3344 - 4096) * in1 + 2048)
            >> 12)
            + in2
            + in3
            + in1;
    out[1] =
        (((2482 - 4096) * in0 - 1321 * in2 - (3803 - 4096) * in3 + (3344 - 4096) * in1 + 2048)
            >> 12)
            + in0
            - in3
            + in1;
    out[2] = (209 * (in0 - in2 + in3) + 128) >> 8;
    out[3] = (((3803 - 4096) * in0 + (2482 - 4096) * in2 - 1321 * in3 - (3344 - 4096) * in1
        + 2048)
        >> 12)
        + in0
        + in2
        - in1;
    out
}

fn adst8(input: &[i32; 8], bounds: Bounds) -> [i32; 8] {
    let clip = |value: i32| value.clamp(bounds.min, bounds.max);
    let mut out = [0; 8];
    let in0 = input[0];
    let in1 = input[1];
    let in2 = input[2];
    let in3 = input[3];
    let in4 = input[4];
    let in5 = input[5];
    let in6 = input[6];
    let in7 = input[7];

    let t0a = (((4076 - 4096) * in7 + 401 * in0 + 2048) >> 12) + in7;
    let t1a = ((401 * in7 - (4076 - 4096) * in0 + 2048) >> 12) - in0;
    let t2a = (((3612 - 4096) * in5 + 1931 * in2 + 2048) >> 12) + in5;
    let t3a = ((1931 * in5 - (3612 - 4096) * in2 + 2048) >> 12) - in2;
    let t4a = (1299 * in3 + 1583 * in4 + 1024) >> 11;
    let t5a = (1583 * in3 - 1299 * in4 + 1024) >> 11;
    let t6a = ((1189 * in1 + (3920 - 4096) * in6 + 2048) >> 12) + in6;
    let t7a = (((3920 - 4096) * in1 - 1189 * in6 + 2048) >> 12) + in1;

    let t0 = clip(t0a + t4a);
    let t1 = clip(t1a + t5a);
    let t2 = clip(t2a + t6a);
    let t3 = clip(t3a + t7a);
    let t4 = clip(t0a - t4a);
    let t5 = clip(t1a - t5a);
    let t6 = clip(t2a - t6a);
    let t7 = clip(t3a - t7a);

    let t4a = (((3784 - 4096) * t4 + 1567 * t5 + 2048) >> 12) + t4;
    let t5a = ((1567 * t4 - (3784 - 4096) * t5 + 2048) >> 12) - t5;
    let t6a = (((3784 - 4096) * t7 - 1567 * t6 + 2048) >> 12) + t7;
    let t7a = ((1567 * t7 + (3784 - 4096) * t6 + 2048) >> 12) + t6;

    out[0] = clip(t0 + t2);
    out[7] = -clip(t1 + t3);
    let t2 = clip(t0 - t2);
    let t3 = clip(t1 - t3);
    out[1] = -clip(t4a + t6a);
    out[6] = clip(t5a + t7a);
    let t6 = clip(t4a - t6a);
    let t7 = clip(t5a - t7a);

    out[3] = -(((t2 + t3) * 181 + 128) >> 8);
    out[4] = ((t2 - t3) * 181 + 128) >> 8;
    out[2] = ((t6 + t7) * 181 + 128) >> 8;
    out[5] = -(((t6 - t7) * 181 + 128) >> 8);
    out
}

fn adst16(input: &[i32; 16], bounds: Bounds) -> [i32; 16] {
    let clip = |value: i32| value.clamp(bounds.min, bounds.max);
    let mut out = [0; 16];
    let in0 = input[0];
    let in1 = input[1];
    let in2 = input[2];
    let in3 = input[3];
    let in4 = input[4];
    let in5 = input[5];
    let in6 = input[6];
    let in7 = input[7];
    let in8 = input[8];
    let in9 = input[9];
    let in10 = input[10];
    let in11 = input[11];
    let in12 = input[12];
    let in13 = input[13];
    let in14 = input[14];
    let in15 = input[15];

    let t0 = ((in15 * (4091 - 4096) + in0 * 201 + 2048) >> 12) + in15;
    let t1 = ((in15 * 201 - in0 * (4091 - 4096) + 2048) >> 12) - in0;
    let t2 = ((in13 * (3973 - 4096) + in2 * 995 + 2048) >> 12) + in13;
    let t3 = ((in13 * 995 - in2 * (3973 - 4096) + 2048) >> 12) - in2;
    let t4 = ((in11 * (3703 - 4096) + in4 * 1751 + 2048) >> 12) + in11;
    let t5 = ((in11 * 1751 - in4 * (3703 - 4096) + 2048) >> 12) - in4;
    let t6 = (in9 * 1645 + in6 * 1220 + 1024) >> 11;
    let t7 = (in9 * 1220 - in6 * 1645 + 1024) >> 11;
    let t8 = ((in7 * 2751 + in8 * (3035 - 4096) + 2048) >> 12) + in8;
    let t9 = ((in7 * (3035 - 4096) - in8 * 2751 + 2048) >> 12) + in7;
    let t10 = ((in5 * 2106 + in10 * (3513 - 4096) + 2048) >> 12) + in10;
    let t11 = ((in5 * (3513 - 4096) - in10 * 2106 + 2048) >> 12) + in5;
    let t12 = ((in3 * 1380 + in12 * (3857 - 4096) + 2048) >> 12) + in12;
    let t13 = ((in3 * (3857 - 4096) - in12 * 1380 + 2048) >> 12) + in3;
    let t14 = ((in1 * 601 + in14 * (4052 - 4096) + 2048) >> 12) + in14;
    let t15 = ((in1 * (4052 - 4096) - in14 * 601 + 2048) >> 12) + in1;

    let t0a = clip(t0 + t8);
    let t1a = clip(t1 + t9);
    let t2a = clip(t2 + t10);
    let t3a = clip(t3 + t11);
    let t4a = clip(t4 + t12);
    let t5a = clip(t5 + t13);
    let t6a = clip(t6 + t14);
    let t7a = clip(t7 + t15);
    let t8a = clip(t0 - t8);
    let t9a = clip(t1 - t9);
    let t10a = clip(t2 - t10);
    let t11a = clip(t3 - t11);
    let t12a = clip(t4 - t12);
    let t13a = clip(t5 - t13);
    let t14a = clip(t6 - t14);
    let t15a = clip(t7 - t15);

    let t8 = ((t8a * (4017 - 4096) + t9a * 799 + 2048) >> 12) + t8a;
    let t9 = ((t8a * 799 - t9a * (4017 - 4096) + 2048) >> 12) - t9a;
    let t10 = ((t10a * 2276 + t11a * (3406 - 4096) + 2048) >> 12) + t11a;
    let t11 = ((t10a * (3406 - 4096) - t11a * 2276 + 2048) >> 12) + t10a;
    let t12 = ((t13a * (4017 - 4096) - t12a * 799 + 2048) >> 12) + t13a;
    let t13 = ((t13a * 799 + t12a * (4017 - 4096) + 2048) >> 12) + t12a;
    let t14 = ((t15a * 2276 - t14a * (3406 - 4096) + 2048) >> 12) - t14a;
    let t15 = ((t15a * (3406 - 4096) + t14a * 2276 + 2048) >> 12) + t15a;

    let t0 = clip(t0a + t4a);
    let t1 = clip(t1a + t5a);
    let t2 = clip(t2a + t6a);
    let t3 = clip(t3a + t7a);
    let t4 = clip(t0a - t4a);
    let t5 = clip(t1a - t5a);
    let t6 = clip(t2a - t6a);
    let t7 = clip(t3a - t7a);
    let t8a = clip(t8 + t12);
    let t9a = clip(t9 + t13);
    let t10a = clip(t10 + t14);
    let t11a = clip(t11 + t15);
    let t12a = clip(t8 - t12);
    let t13a = clip(t9 - t13);
    let t14a = clip(t10 - t14);
    let t15a = clip(t11 - t15);

    let t4a = ((t4 * (3784 - 4096) + t5 * 1567 + 2048) >> 12) + t4;
    let t5a = ((t4 * 1567 - t5 * (3784 - 4096) + 2048) >> 12) - t5;
    let t6a = ((t7 * (3784 - 4096) - t6 * 1567 + 2048) >> 12) + t7;
    let t7a = ((t7 * 1567 + t6 * (3784 - 4096) + 2048) >> 12) + t6;
    let t12 = ((t12a * (3784 - 4096) + t13a * 1567 + 2048) >> 12) + t12a;
    let t13 = ((t12a * 1567 - t13a * (3784 - 4096) + 2048) >> 12) - t13a;
    let t14 = ((t15a * (3784 - 4096) - t14a * 1567 + 2048) >> 12) + t15a;
    let t15 = ((t15a * 1567 + t14a * (3784 - 4096) + 2048) >> 12) + t14a;

    out[0] = clip(t0 + t2);
    out[15] = -clip(t1 + t3);
    let t2a = clip(t0 - t2);
    let t3a = clip(t1 - t3);
    out[3] = -clip(t4a + t6a);
    out[12] = clip(t5a + t7a);
    let t6 = clip(t4a - t6a);
    let t7 = clip(t5a - t7a);
    out[1] = -clip(t8a + t10a);
    out[14] = clip(t9a + t11a);
    let t10 = clip(t8a - t10a);
    let t11 = clip(t9a - t11a);
    out[2] = clip(t12 + t14);
    out[13] = -clip(t13 + t15);
    let t14a = clip(t12 - t14);
    let t15a = clip(t13 - t15);

    out[7] = -(((t2a + t3a) * 181 + 128) >> 8);
    out[8] = ((t2a - t3a) * 181 + 128) >> 8;
    out[4] = ((t6 + t7) * 181 + 128) >> 8;
    out[11] = -(((t6 - t7) * 181 + 128) >> 8);
    out[6] = ((t10 + t11) * 181 + 128) >> 8;
    out[9] = -(((t10 - t11) * 181 + 128) >> 8);
    out[5] = -(((t14a + t15a) * 181 + 128) >> 8);
    out[10] = ((t14a - t15a) * 181 + 128) >> 8;
    out
}

/// Identities never clip in dav1d, so their bounds are unused.
fn identity4(c: &mut [i32], stride: usize, _bounds: Bounds) {
    for index in 0..4 {
        let value = c[index * stride];
        c[index * stride] = value + ((value * SQRT2_MINUS_ONE_Q12 + 2048) >> 12);
    }
}

fn identity8(c: &mut [i32], stride: usize, _bounds: Bounds) {
    for index in 0..8 {
        c[index * stride] *= 2;
    }
}

fn identity16(c: &mut [i32], stride: usize, _bounds: Bounds) {
    for index in 0..16 {
        let value = c[index * stride];
        c[index * stride] = 2 * value + ((value * SQRT2_MINUS_ONE_Q12 + 1024) >> 11);
    }
}

fn identity32(c: &mut [i32], stride: usize, _bounds: Bounds) {
    for index in 0..32 {
        c[index * stride] *= 4;
    }
}

fn walsh_hadamard4(c: &mut [i32], stride: usize) {
    let in0 = c[0];
    let in1 = c[stride];
    let in2 = c[2 * stride];
    let in3 = c[3 * stride];

    let t0 = in0 + in1;
    let t2 = in2 - in3;
    let t4 = (t0 - t2) >> 1;
    let t3 = t4 - in3;
    let t1 = t4 - in1;

    c[0] = t0 - t3;
    c[stride] = t3;
    c[2 * stride] = t1;
    c[3 * stride] = t2 + t1;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::av1::types::{IDTX, RTX_16X8, TX_4X4, TX_8X8, TX_64X64, V_DCT};
    use std::f64::consts::PI;

    const WIDE: Bounds = Bounds { min: -(1 << 24), max: (1 << 24) - 1 };

    /// Real-valued definitions the integer kernels approximate.
    fn reference(kind: Kind1d, length: usize, frequency: usize, position: usize) -> f64 {
        let (n, k, size) = (position as f64, frequency as f64, length as f64);
        match kind {
            Kind1d::Dct if frequency == 0 => 0.5f64.sqrt(),
            Kind1d::Dct => (PI * (2.0 * n + 1.0) * k / (2.0 * size)).cos(),
            Kind1d::Adst if length == 4 => {
                2.0 * 2f64.sqrt() / 3.0 * (PI * (n + 1.0) * (2.0 * k + 1.0) / 9.0).sin()
            }
            Kind1d::Adst => (PI * (2.0 * n + 1.0) * (2.0 * k + 1.0) / (4.0 * size)).sin(),
            Kind1d::FlipAdst => reference(Kind1d::Adst, length, frequency, length - 1 - position),
            Kind1d::Identity if frequency == position => match length {
                4 => 2f64.sqrt(),
                8 => 2.0,
                16 => 2.0 * 2f64.sqrt(),
                _ => 4.0,
            },
            Kind1d::Identity => 0.0,
        }
    }

    #[test]
    fn kernels_approximate_their_definitions() {
        const AMPLITUDE: i32 = 1 << 12;
        let kinds = [Kind1d::Dct, Kind1d::Adst, Kind1d::FlipAdst, Kind1d::Identity];
        for kind in kinds {
            for length in [4, 8, 16, 32, 64] {
                let adst_like = matches!(kind, Kind1d::Adst | Kind1d::FlipAdst);
                if (adst_like && length > 16) || (kind == Kind1d::Identity && length == 64) {
                    continue;
                }
                for frequency in 0..length.min(MAX_CODED_SIDE) {
                    let mut c = vec![0; length];
                    c[frequency] = AMPLITUDE;
                    select_1d(kind, length)(&mut c, 1, WIDE);
                    for (position, &value) in c.iter().enumerate() {
                        let expected = reference(kind, length, frequency, position);
                        let error = (f64::from(value) - expected * f64::from(AMPLITUDE)).abs();
                        assert!(
                            error <= 6.0,
                            "{kind:?}{length} k={frequency} n={position}: {value} vs {expected}"
                        );
                    }
                }
            }
        }
    }

    /// Runs the public entry point on a block filled with `start`.
    fn apply(
        tx_size: usize,
        tx_type: usize,
        bit_depth: u8,
        start: u16,
        set: &[(usize, i32)],
    ) -> Vec<u16> {
        let shape = Shape::new(tx_size);
        let mut coefficients = vec![0; shape.width * shape.height];
        for &(index, value) in set {
            coefficients[index] = value;
        }
        let mut dst = vec![start; shape.width * shape.height];
        inverse_transform_add(
            &mut dst,
            shape.width,
            &mut coefficients,
            tx_size,
            tx_type,
            bit_depth,
        );
        dst
    }

    #[test]
    fn dc_only_blocks_are_flat_with_the_driver_formula() {
        // 1000 * 181/256 = 707, then >> shift, then * 181/256 and (x + 8) >> 4.
        for (tx_size, expected_residual) in [(TX_4X4, 31), (TX_8X8, 16), (TX_64X64, 8)] {
            let dst = apply(tx_size, DCT_DCT, 8, 100, &[(0, 1000)]);
            assert!(dst.iter().all(|&sample| sample == 100 + expected_residual), "size {tx_size}");
        }
    }

    #[test]
    fn dc_shortcut_matches_both_passes_for_every_size() {
        for tx_size in 0..TX_SIZES {
            let shape = Shape::new(tx_size);
            let mut coefficients = vec![0; shape.width * shape.height];
            coefficients[0] = -2345;
            let mut shortcut = vec![512u16; shape.width * shape.height];
            let mut full = shortcut.clone();
            dc_only_add(&mut shortcut, shape.width, coefficients[0], &shape, pixel_max_for(10));
            two_pass_add(&mut full, shape.width, &coefficients, &shape, TYPE_KINDS[DCT_DCT], 1, 10);
            assert_eq!(shortcut, full, "size {tx_size}");
        }
    }

    #[test]
    fn identity_keeps_each_coefficient_in_place() {
        // Row 1, column 2: 100 * sqrt(2) = 141, again 199, then (199 + 8) >> 4.
        let dst = apply(TX_4X4, IDTX, 8, 100, &[(4 + 2, 100)]);
        for (index, &sample) in dst.iter().enumerate() {
            assert_eq!(sample, if index == 6 { 112 } else { 100 });
        }
    }

    #[test]
    fn vertical_types_transform_columns() {
        // A vertical frequency under V_DCT varies down column 0 and nowhere else.
        let dst = apply(RTX_16X8, V_DCT, 8, 128, &[(16, 800)]);
        let column: Vec<u16> = dst.iter().step_by(16).copied().collect();
        assert!(
            column[0] > 128 && column[7] < 128 && column.windows(2).all(|pair| pair[0] >= pair[1])
        );
        assert!(dst.iter().enumerate().all(|(index, &sample)| index % 16 == 0 || sample == 128));
    }

    #[test]
    fn walsh_hadamard_splits_a_horizontal_frequency() {
        // 16 >> 2 = 4 at horizontal frequency 1: +1 on the left half, -1 on the right.
        let dst = apply(TX_4X4, WHT_WHT, 8, 50, &[(1, 16)]);
        for row in dst.chunks(4) {
            assert_eq!(row, [51, 51, 49, 49]);
        }
    }

    #[test]
    fn results_clip_to_the_sample_range() {
        assert!(
            apply(TX_8X8, DCT_DCT, 10, 1020, &[(0, 4000)]).iter().all(|&sample| sample == 1023)
        );
        assert!(apply(TX_8X8, DCT_DCT, 12, 3, &[(0, -4000)]).iter().all(|&sample| sample == 0));
    }
}
