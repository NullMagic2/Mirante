//! Module: mirante_format_webp::vp8::predict
//! Purpose: Intra prediction and the inverse transforms that add residuals.
//! Created: 2026-12-07
//! Architecture: Ported from libwebp's dsp/dec.c (BSD-3-Clause). Everything
//! works in one scratch block of stride BPS that holds a macroblock's Y, U
//! and V with a border row above and a border column to the left, so the
//! predictors read their neighbours at fixed negative offsets.

/// Stride of the scratch block.
pub const BPS: usize = 32;
/// Scratch block size: 17 rows for luma, 9 for both chroma planes side by side.
pub const SCRATCH_SIZE: usize = BPS * 17 + BPS * 9;
pub const Y_OFFSET: usize = BPS + 8;
pub const U_OFFSET: usize = Y_OFFSET + BPS * 16 + BPS;
pub const V_OFFSET: usize = U_OFFSET + 16;

// Prediction modes, numbered as the bitstream codes them.
pub const DC_PRED: u8 = 0;
pub const TM_PRED: u8 = 1;
pub const V_PRED: u8 = 2;
pub const H_PRED: u8 = 3;
pub const RD_PRED: u8 = 4;
pub const VR_PRED: u8 = 5;
pub const LD_PRED: u8 = 6;
pub const VL_PRED: u8 = 7;
pub const HD_PRED: u8 = 8;
pub const HU_PRED: u8 = 9;

/// Where a DC prediction finds neighbours: on the frame's top or left edge
/// there are none, and DC averages only what exists.
#[derive(Clone, Copy)]
pub enum Edges {
    Both,
    NoTop,
    NoLeft,
    Neither,
}

impl Edges {
    pub fn at(mb_x: usize, mb_y: usize) -> Self {
        match (mb_x == 0, mb_y == 0) {
            (false, false) => Self::Both,
            (false, true) => Self::NoTop,
            (true, false) => Self::NoLeft,
            (true, true) => Self::Neither,
        }
    }
}

fn clip_8b(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

fn avg3(a: u8, b: u8, c: u8) -> u8 {
    ((u32::from(a) + 2 * u32::from(b) + u32::from(c) + 2) >> 2) as u8
}

fn avg2(a: u8, b: u8) -> u8 {
    ((u32::from(a) + u32::from(b) + 1) >> 1) as u8
}

fn fill(block: &mut [u8], at: usize, size: usize, value: u8) {
    for row in 0..size {
        block[at + row * BPS..at + row * BPS + size].fill(value);
    }
}

fn true_motion(block: &mut [u8], at: usize, size: usize) {
    let top_left = i32::from(block[at - BPS - 1]);
    for row in 0..size {
        let left = i32::from(block[at + row * BPS - 1]) - top_left;
        for column in 0..size {
            let top = i32::from(block[at - BPS + column]);
            block[at + row * BPS + column] = clip_8b(top + left);
        }
    }
}

fn vertical(block: &mut [u8], at: usize, size: usize) {
    for row in 0..size {
        block.copy_within(at - BPS..at - BPS + size, at + row * BPS);
    }
}

fn horizontal(block: &mut [u8], at: usize, size: usize) {
    for row in 0..size {
        let left = block[at + row * BPS - 1];
        block[at + row * BPS..at + row * BPS + size].fill(left);
    }
}

/// DC over `size` samples on each available side, rounded.
fn dc(block: &mut [u8], at: usize, size: usize, edges: Edges) {
    let top = || (0..size).map(|i| u32::from(block[at - BPS + i])).sum::<u32>();
    let left = || (0..size).map(|i| u32::from(block[at + i * BPS - 1])).sum::<u32>();
    let shift = size.trailing_zeros();
    let value = match edges {
        Edges::Both => (top() + left() + size as u32) >> (shift + 1),
        Edges::NoTop => (left() + (size as u32 >> 1)) >> shift,
        Edges::NoLeft => (top() + (size as u32 >> 1)) >> shift,
        Edges::Neither => 0x80,
    };
    fill(block, at, size, value as u8);
}

/// Predicts a 16x16 luma block or an 8x8 chroma block.
pub fn predict_block(block: &mut [u8], at: usize, size: usize, mode: u8, edges: Edges) {
    match mode {
        TM_PRED => true_motion(block, at, size),
        V_PRED => vertical(block, at, size),
        H_PRED => horizontal(block, at, size),
        _ => dc(block, at, size, edges),
    }
}

/// Predicts one 4x4 luma sub-block; its top-right neighbours sit at
/// columns 4..8 of the row above.
pub fn predict_4x4(block: &mut [u8], at: usize, mode: u8) {
    let top = |i: usize| block[at - BPS + i];
    let left = |i: usize| block[at + i * BPS - 1];
    let corner = block[at - BPS - 1];
    let mut out = [[0u8; 4]; 4];
    match mode {
        TM_PRED => return true_motion(block, at, 4),
        V_PRED => {
            let row = [
                avg3(corner, top(0), top(1)),
                avg3(top(0), top(1), top(2)),
                avg3(top(1), top(2), top(3)),
                avg3(top(2), top(3), top(4)),
            ];
            out = [row; 4];
        }
        H_PRED => {
            let (a, b, c, d, e) = (corner, left(0), left(1), left(2), left(3));
            out = [[avg3(a, b, c); 4], [avg3(b, c, d); 4], [avg3(c, d, e); 4], [avg3(d, e, e); 4]];
        }
        RD_PRED => {
            let (i, j, k, l) = (left(0), left(1), left(2), left(3));
            let (x, a, b, c, d) = (corner, top(0), top(1), top(2), top(3));
            // Each down-right diagonal holds one value, from bottom-left up.
            let diagonals = [
                avg3(j, k, l),
                avg3(i, j, k),
                avg3(x, i, j),
                avg3(a, x, i),
                avg3(b, a, x),
                avg3(c, b, a),
                avg3(d, c, b),
            ];
            for (y, row) in out.iter_mut().enumerate() {
                for (x, value) in row.iter_mut().enumerate() {
                    *value = diagonals[3 + x - y];
                }
            }
        }
        LD_PRED => {
            let t: [u8; 8] = std::array::from_fn(top);
            for (y, row) in out.iter_mut().enumerate() {
                for (x, value) in row.iter_mut().enumerate() {
                    let n = x + y;
                    *value = avg3(t[n], t[n + 1], t[(n + 2).min(7)]);
                }
            }
        }
        VR_PRED => {
            let (i, j, k) = (left(0), left(1), left(2));
            let (x, a, b, c, d) = (corner, top(0), top(1), top(2), top(3));
            out = [
                [avg2(x, a), avg2(a, b), avg2(b, c), avg2(c, d)],
                [avg3(i, x, a), avg3(x, a, b), avg3(a, b, c), avg3(b, c, d)],
                [avg3(j, i, x), avg2(x, a), avg2(a, b), avg2(b, c)],
                [avg3(k, j, i), avg3(i, x, a), avg3(x, a, b), avg3(a, b, c)],
            ];
        }
        VL_PRED => {
            let t: [u8; 8] = std::array::from_fn(top);
            out = [
                [avg2(t[0], t[1]), avg2(t[1], t[2]), avg2(t[2], t[3]), avg2(t[3], t[4])],
                [
                    avg3(t[0], t[1], t[2]),
                    avg3(t[1], t[2], t[3]),
                    avg3(t[2], t[3], t[4]),
                    avg3(t[3], t[4], t[5]),
                ],
                [avg2(t[1], t[2]), avg2(t[2], t[3]), avg2(t[3], t[4]), avg3(t[4], t[5], t[6])],
                [
                    avg3(t[1], t[2], t[3]),
                    avg3(t[2], t[3], t[4]),
                    avg3(t[3], t[4], t[5]),
                    avg3(t[5], t[6], t[7]),
                ],
            ];
        }
        HD_PRED => {
            let (i, j, k, l) = (left(0), left(1), left(2), left(3));
            let (x, a, b, c) = (corner, top(0), top(1), top(2));
            out = [
                [avg2(i, x), avg3(i, x, a), avg3(x, a, b), avg3(a, b, c)],
                [avg2(j, i), avg3(j, i, x), avg2(i, x), avg3(i, x, a)],
                [avg2(k, j), avg3(k, j, i), avg2(j, i), avg3(j, i, x)],
                [avg2(l, k), avg3(l, k, j), avg2(k, j), avg3(k, j, i)],
            ];
        }
        HU_PRED => {
            let (i, j, k, l) = (left(0), left(1), left(2), left(3));
            out = [
                [avg2(i, j), avg3(i, j, k), avg2(j, k), avg3(j, k, l)],
                [avg2(j, k), avg3(j, k, l), avg2(k, l), avg3(k, l, l)],
                [avg2(k, l), avg3(k, l, l), l, l],
                [l; 4],
            ];
        }
        _ => {
            let sum: u32 = (0..4).map(|i| u32::from(top(i)) + u32::from(left(i))).sum();
            out = [[((sum + 4) >> 3) as u8; 4]; 4];
        }
    }
    for (y, row) in out.iter().enumerate() {
        block[at + y * BPS..at + y * BPS + 4].copy_from_slice(row);
    }
}

fn mul1(a: i32) -> i32 {
    ((a * 20091) >> 16) + a
}

fn mul2(a: i32) -> i32 {
    (a * 35468) >> 16
}

fn store(block: &mut [u8], at: usize, value: i32) {
    block[at] = clip_8b(i32::from(block[at]) + (value >> 3));
}

/// Adds the full inverse DCT of `coeffs` to the 4x4 block at `at`.
pub fn transform(coeffs: &[i16], block: &mut [u8], at: usize) {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let c = |n: usize| i32::from(coeffs[i + n]);
        let a = c(0) + c(8);
        let b = c(0) - c(8);
        let cc = mul2(c(4)) - mul1(c(12));
        let d = mul1(c(4)) + mul2(c(12));
        tmp[i * 4..i * 4 + 4].copy_from_slice(&[a + d, b + cc, b - cc, a - d]);
    }
    for i in 0..4 {
        let t = |n: usize| tmp[i + n];
        let dc = t(0) + 4;
        let a = dc + t(8);
        let b = dc - t(8);
        let c = mul2(t(4)) - mul1(t(12));
        let d = mul1(t(4)) + mul2(t(12));
        let row = at + i * BPS;
        store(block, row, a + d);
        store(block, row + 1, b + c);
        store(block, row + 2, b - c);
        store(block, row + 3, a - d);
    }
}

/// The transform when only coefficients 0, 1 and 4 can be non-zero.
pub fn transform_ac3(coeffs: &[i16], block: &mut [u8], at: usize) {
    let a = i32::from(coeffs[0]) + 4;
    let (c4, d4) = (mul2(i32::from(coeffs[4])), mul1(i32::from(coeffs[4])));
    let (c1, d1) = (mul2(i32::from(coeffs[1])), mul1(i32::from(coeffs[1])));
    for (row, dc) in [a + d4, a + c4, a - c4, a - d4].into_iter().enumerate() {
        let at = at + row * BPS;
        store(block, at, dc + d1);
        store(block, at + 1, dc + c1);
        store(block, at + 2, dc - c1);
        store(block, at + 3, dc - d1);
    }
}

/// The transform when only the DC coefficient is non-zero.
pub fn transform_dc(coeffs: &[i16], block: &mut [u8], at: usize) {
    let dc = i32::from(coeffs[0]) + 4;
    for row in 0..4 {
        for column in 0..4 {
            store(block, at + row * BPS + column, dc);
        }
    }
}

/// The inverse Walsh-Hadamard transform that spreads the second-order luma
/// DC block into the DC coefficient of each of the 16 luma blocks.
pub fn transform_wht(input: &[i16; 16], out: &mut [i16]) {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let c = |n: usize| i32::from(input[n + i]);
        let a0 = c(0) + c(12);
        let a1 = c(4) + c(8);
        let a2 = c(4) - c(8);
        let a3 = c(0) - c(12);
        tmp[i] = a0 + a1;
        tmp[8 + i] = a0 - a1;
        tmp[4 + i] = a3 + a2;
        tmp[12 + i] = a3 - a2;
    }
    for i in 0..4 {
        let t = |n: usize| tmp[n + i * 4];
        let dc = t(0) + 3;
        let a0 = dc + t(3);
        let a1 = t(1) + t(2);
        let a2 = t(1) - t(2);
        let a3 = dc - t(3);
        let base = i * 64;
        out[base] = ((a0 + a1) >> 3) as i16;
        out[base + 16] = ((a3 + a2) >> 3) as i16;
        out[base + 32] = ((a0 - a1) >> 3) as i16;
        out[base + 48] = ((a3 - a2) >> 3) as i16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dc_without_neighbours_is_mid_grey() {
        let mut block = vec![7u8; SCRATCH_SIZE];
        predict_block(&mut block, Y_OFFSET, 16, DC_PRED, Edges::Neither);
        assert!(block[Y_OFFSET..Y_OFFSET + 16].iter().all(|&v| v == 0x80));
    }

    #[test]
    fn dc_only_transform_adds_rounded_eighth() {
        let mut block = vec![100u8; SCRATCH_SIZE];
        let mut coeffs = [0i16; 16];
        coeffs[0] = 80;
        transform_dc(&coeffs, &mut block, Y_OFFSET);
        assert_eq!(block[Y_OFFSET], 110);
        let mut full = vec![100u8; SCRATCH_SIZE];
        transform(&coeffs, &mut full, Y_OFFSET);
        assert_eq!(full[Y_OFFSET + 3 * BPS + 3], 110);
    }
}
