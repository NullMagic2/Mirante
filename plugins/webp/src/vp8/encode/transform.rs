//! Module: mirante_format_webp::vp8::encode::transform
//! Purpose: The forward transforms and the distortion measures the encoder
//! scores its choices with.
//! Created: 2026-12-07
//! Architecture: Ported from libwebp's dsp/enc.c (BSD-3-Clause). Blocks are
//! read at an offset in a buffer of stride BPS, the scratch layout of
//! predict.rs; the inverse transforms are the decoder's own.

use crate::vp8::predict::BPS;

/// Forward DCT of `src - prediction` for the 4x4 block at `at`.
pub fn forward_dct(src: &[u8], prediction: &[u8], at: usize) -> [i16; 16] {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let row = at + i * BPS;
        let d = |x: usize| i32::from(src[row + x]) - i32::from(prediction[row + x]);
        let a0 = d(0) + d(3);
        let a1 = d(1) + d(2);
        let a2 = d(1) - d(2);
        let a3 = d(0) - d(3);
        tmp[i * 4] = (a0 + a1) * 8;
        tmp[1 + i * 4] = (a2 * 2217 + a3 * 5352 + 1812) >> 9;
        tmp[2 + i * 4] = (a0 - a1) * 8;
        tmp[3 + i * 4] = (a3 * 2217 - a2 * 5352 + 937) >> 9;
    }
    let mut out = [0i16; 16];
    for i in 0..4 {
        let a0 = tmp[i] + tmp[12 + i];
        let a1 = tmp[4 + i] + tmp[8 + i];
        let a2 = tmp[4 + i] - tmp[8 + i];
        let a3 = tmp[i] - tmp[12 + i];
        out[i] = ((a0 + a1 + 7) >> 4) as i16;
        out[4 + i] = (((a2 * 2217 + a3 * 5352 + 12000) >> 16) + i32::from(a3 != 0)) as i16;
        out[8 + i] = ((a0 - a1 + 7) >> 4) as i16;
        out[12 + i] = ((a3 * 2217 - a2 * 5352 + 51000) >> 16) as i16;
    }
    out
}

/// Forward Walsh-Hadamard transform of the sixteen luma DC coefficients,
/// `dcs[n]` being block n's in raster order.
pub fn forward_wht(dcs: &[i16; 16]) -> [i16; 16] {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let c = |x: usize| i32::from(dcs[i * 4 + x]);
        let a0 = c(0) + c(2);
        let a1 = c(1) + c(3);
        let a2 = c(1) - c(3);
        let a3 = c(0) - c(2);
        tmp[i * 4] = a0 + a1;
        tmp[1 + i * 4] = a3 + a2;
        tmp[2 + i * 4] = a3 - a2;
        tmp[3 + i * 4] = a0 - a1;
    }
    let mut out = [0i16; 16];
    for i in 0..4 {
        let a0 = tmp[i] + tmp[8 + i];
        let a1 = tmp[4 + i] + tmp[12 + i];
        let a2 = tmp[4 + i] - tmp[12 + i];
        let a3 = tmp[i] - tmp[8 + i];
        out[i] = ((a0 + a1) >> 1) as i16;
        out[4 + i] = ((a3 + a2) >> 1) as i16;
        out[8 + i] = ((a3 - a2) >> 1) as i16;
        out[12 + i] = ((a0 - a1) >> 1) as i16;
    }
    out
}

/// Sum of squared differences over a `width` x `height` area at `at`.
pub fn sse(a: &[u8], b: &[u8], at: usize, width: usize, height: usize) -> u32 {
    let mut sum = 0;
    for row in 0..height {
        let start = at + row * BPS;
        for (x, y) in a[start..start + width].iter().zip(&b[start..start + width]) {
            let diff = i32::from(*x) - i32::from(*y);
            sum += (diff * diff) as u32;
        }
    }
    sum
}

/// Weights of the spectral distortion, favouring low frequencies.
const TEXTURE_WEIGHTS: [i32; 16] = [38, 32, 20, 9, 32, 28, 17, 7, 20, 17, 10, 4, 9, 7, 4, 2];

/// Weighted sum of a 4x4 block's absolute Hadamard coefficients.
fn texture(samples: &[u8], at: usize) -> i32 {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let row = at + i * BPS;
        let s = |x: usize| i32::from(samples[row + x]);
        let a0 = s(0) + s(2);
        let a1 = s(1) + s(3);
        let a2 = s(1) - s(3);
        let a3 = s(0) - s(2);
        tmp[i * 4] = a0 + a1;
        tmp[1 + i * 4] = a3 + a2;
        tmp[2 + i * 4] = a3 - a2;
        tmp[3 + i * 4] = a0 - a1;
    }
    let mut sum = 0;
    for i in 0..4 {
        let a0 = tmp[i] + tmp[8 + i];
        let a1 = tmp[4 + i] + tmp[12 + i];
        let a2 = tmp[4 + i] - tmp[12 + i];
        let a3 = tmp[i] - tmp[8 + i];
        sum += TEXTURE_WEIGHTS[i] * (a0 + a1).abs();
        sum += TEXTURE_WEIGHTS[4 + i] * (a3 + a2).abs();
        sum += TEXTURE_WEIGHTS[8 + i] * (a3 - a2).abs();
        sum += TEXTURE_WEIGHTS[12 + i] * (a0 - a1).abs();
    }
    sum
}

/// How much a 4x4 block's texture differs between source and reconstruction;
/// pure SSE would favour blurring detail away.
pub fn texture_distortion_4x4(a: &[u8], b: &[u8], at: usize) -> u32 {
    ((texture(b, at) - texture(a, at)).abs() >> 5) as u32
}

pub fn texture_distortion_16x16(a: &[u8], b: &[u8], at: usize) -> u32 {
    (0..16).map(|n| texture_distortion_4x4(a, b, at + (n / 4) * 4 * BPS + (n % 4) * 4)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vp8::predict::{SCRATCH_SIZE, Y_OFFSET, transform};

    #[test]
    fn inverse_transform_undoes_the_forward_one() {
        let mut src = vec![0u8; SCRATCH_SIZE];
        let prediction = vec![100u8; SCRATCH_SIZE];
        for (i, value) in [97u8, 120, 101, 88, 99, 100, 140, 102, 60, 99, 100, 105, 101, 98, 97, 96]
            .into_iter()
            .enumerate()
        {
            src[Y_OFFSET + (i / 4) * BPS + i % 4] = value;
        }
        let coeffs = forward_dct(&src, &prediction, Y_OFFSET);
        let mut out = prediction.clone();
        transform(&coeffs, &mut out, Y_OFFSET);
        assert!(sse(&src, &out, Y_OFFSET, 4, 4) <= 16);
    }

    #[test]
    fn hadamard_of_a_flat_block_is_its_sum() {
        let dcs = [8i16; 16];
        let out = forward_wht(&dcs);
        assert_eq!(out[0], 64);
        assert!(out[1..].iter().all(|&c| c == 0));
    }
}
