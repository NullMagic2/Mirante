//! Module: mirante_format_webp::vp8::encode::analysis
//! Purpose: Sorts macroblocks into up to four segments by how much detail
//! they have, so smooth areas can get finer quantizers than busy ones.
//! Created: 2026-12-07
//! Architecture: Ported from libwebp's enc/analysis_enc.c (BSD-3-Clause).
//! Each macroblock's "susceptibility" comes from the spread of its residual
//! DCT coefficients, predicted from source pixels; k-means over the values
//! picks the segments.

use super::transform::forward_dct;
use crate::vp8::YuvFrame;
use crate::vp8::predict::{
    self, BPS, DC_PRED, Edges, SCRATCH_SIZE, TM_PRED, U_OFFSET, V_OFFSET, Y_OFFSET,
};

pub const NUM_SEGMENTS: usize = 4;
const MAX_ALPHA: usize = 255;
/// Coefficient magnitudes above this (after dividing by 8) share one bin.
const MAX_COEFF_BIN: usize = 31;
const K_MEANS_ITERATIONS: usize = 6;
/// The middle of the useful chroma susceptibility range and its span.
const MID_UV_ALPHA: i32 = 64;
const UV_ALPHA_RANGE: (i32, i32) = (30, 100);
/// The chroma AC quantizer delta stays within libwebp's safe range.
const UV_AC_DELTA_RANGE: (i32, i32) = (-4, 6);

/// The analysis result: a segment per macroblock and, per segment, how much
/// to deviate from the base quantizer (alpha) and filter (beta).
pub struct Segments {
    pub map: Vec<u8>,
    pub alpha: [i32; NUM_SEGMENTS],
    pub beta: [i32; NUM_SEGMENTS],
    /// The chroma AC quantizer delta for the whole frame.
    pub uv_ac_delta: i32,
}

/// alpha = 2 * 255 * last_bin / most_common_count: large when coefficients
/// spread far relative to how concentrated they are.
fn histogram_alpha(src: &[u8], prediction: &[u8], blocks: &[usize]) -> i32 {
    let mut bins = [0i32; MAX_COEFF_BIN + 1];
    for &at in blocks {
        for coeff in forward_dct(src, prediction, at) {
            bins[(usize::from(coeff.unsigned_abs()) >> 3).min(MAX_COEFF_BIN)] += 1;
        }
    }
    let max_value = bins.iter().copied().max().unwrap_or(0);
    let last = bins.iter().rposition(|&count| count > 0).unwrap_or(1).max(1) as i32;
    if max_value > 1 { 2 * MAX_ALPHA as i32 * last / max_value } else { 0 }
}

/// The source macroblock with source neighbours as its borders, as if the
/// reconstruction were perfect; borders off the frame use the decoder's values.
fn load_source(frame: &YuvFrame, mb_x: usize, mb_y: usize, block: &mut [u8]) {
    let planes = [
        (&frame.y, frame.y_stride, Y_OFFSET, 16),
        (&frame.u, frame.uv_stride, U_OFFSET, 8),
        (&frame.v, frame.uv_stride, V_OFFSET, 8),
    ];
    for (plane, stride, offset, size) in planes {
        let (x0, y0) = (mb_x * size, mb_y * size);
        for j in 0..size {
            let from = (y0 + j) * stride + x0;
            block[offset + j * BPS..offset + j * BPS + size]
                .copy_from_slice(&plane[from..from + size]);
            block[offset + j * BPS - 1] = if mb_x > 0 { plane[from - 1] } else { 129 };
        }
        let top = offset - BPS;
        if mb_y > 0 {
            let from = (y0 - 1) * stride + x0;
            block[top..top + size].copy_from_slice(&plane[from..from + size]);
            block[top - 1] = if mb_x > 0 { plane[from - 1] } else { 129 };
        } else {
            block[top - 1..top + size].fill(127);
        }
    }
}

/// The susceptibility of every macroblock (0 = busy, 255 = smooth) and the
/// average chroma one.
fn susceptibilities(frame: &YuvFrame) -> (Vec<u8>, i32) {
    let (mb_w, mb_h) = (frame.width.div_ceil(16), frame.height.div_ceil(16));
    let luma_blocks: Vec<usize> =
        (0..16).map(|n| Y_OFFSET + (n / 4) * 4 * BPS + (n % 4) * 4).collect();
    let chroma_blocks: Vec<usize> = [U_OFFSET, V_OFFSET]
        .into_iter()
        .flat_map(|offset| [0, 4, 4 * BPS, 4 * BPS + 4].map(|d| offset + d))
        .collect();
    let mut src = vec![0u8; SCRATCH_SIZE];
    let mut alphas = Vec::with_capacity(mb_w * mb_h);
    let mut uv_total = 0i64;
    for mb_y in 0..mb_h {
        for mb_x in 0..mb_w {
            load_source(frame, mb_x, mb_y, &mut src);
            let edges = Edges::at(mb_x, mb_y);
            let mut luma = -1;
            let mut chroma = -1;
            for mode in [DC_PRED, TM_PRED] {
                let mut prediction = src.clone();
                predict::predict_block(&mut prediction, Y_OFFSET, 16, mode, edges);
                predict::predict_block(&mut prediction, U_OFFSET, 8, mode, edges);
                predict::predict_block(&mut prediction, V_OFFSET, 8, mode, edges);
                luma = luma.max(histogram_alpha(&src, &prediction, &luma_blocks));
                chroma = chroma.max(histogram_alpha(&src, &prediction, &chroma_blocks));
            }
            let mixed = (3 * luma + chroma + 2) >> 2;
            alphas.push((MAX_ALPHA as i32 - mixed).clamp(0, MAX_ALPHA as i32) as u8);
            uv_total += i64::from(chroma);
        }
    }
    let uv_average = (uv_total / alphas.len() as i64) as i32;
    (alphas, uv_average)
}

/// Clusters the susceptibilities into `NUM_SEGMENTS` (AssignSegments).
pub fn analyse(frame: &YuvFrame) -> Segments {
    let (alphas, uv_alpha) = susceptibilities(frame);
    let mut histogram = [0i64; MAX_ALPHA + 1];
    for &alpha in &alphas {
        histogram[usize::from(alpha)] += 1;
    }
    let min_a = histogram.iter().position(|&n| n > 0).unwrap_or(0);
    let max_a = histogram.iter().rposition(|&n| n > 0).unwrap_or(min_a);
    let range = (max_a - min_a) as i64;
    let mut centers: [i64; NUM_SEGMENTS] = std::array::from_fn(|k| {
        min_a as i64 + (2 * k as i64 + 1) * range / (2 * NUM_SEGMENTS as i64)
    });
    let mut map = [0u8; MAX_ALPHA + 1];
    let mut weighted_average = 0;
    for _ in 0..K_MEANS_ITERATIONS {
        let mut sums = [0i64; NUM_SEGMENTS];
        let mut counts = [0i64; NUM_SEGMENTS];
        let mut nearest = 0;
        for a in min_a..=max_a {
            if histogram[a] == 0 {
                continue;
            }
            let distance = |k: usize| (a as i64 - centers[k]).abs();
            while nearest + 1 < NUM_SEGMENTS && distance(nearest + 1) < distance(nearest) {
                nearest += 1;
            }
            map[a] = nearest as u8;
            sums[nearest] += a as i64 * histogram[a];
            counts[nearest] += histogram[a];
        }
        let mut displaced = 0;
        let (mut total, mut weight) = (0, 0);
        for k in 0..NUM_SEGMENTS {
            if counts[k] > 0 {
                let center = (sums[k] + counts[k] / 2) / counts[k];
                displaced += (centers[k] - center).abs();
                centers[k] = center;
                total += center * counts[k];
                weight += counts[k];
            }
        }
        weighted_average = (total + weight / 2) / weight;
        if displaced < 5 {
            break;
        }
    }

    let min = *centers.iter().min().expect("four centers");
    let mut max = *centers.iter().max().expect("four centers");
    if max == min {
        max = min + 1;
    }
    let scale = |value: i64| (255 * value / (max - min)) as i32;
    let uv_ac_delta = (uv_alpha - MID_UV_ALPHA) * (UV_AC_DELTA_RANGE.1 - UV_AC_DELTA_RANGE.0)
        / (UV_ALPHA_RANGE.1 - UV_ALPHA_RANGE.0);
    Segments {
        map: alphas.iter().map(|&alpha| map[usize::from(alpha)]).collect(),
        alpha: centers.map(|c| scale(c - weighted_average).clamp(-127, 127)),
        beta: centers.map(|c| scale(c - min).clamp(0, 255)),
        uv_ac_delta: (uv_ac_delta * super::quant::SNS_STRENGTH / 100)
            .clamp(UV_AC_DELTA_RANGE.0, UV_AC_DELTA_RANGE.1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooth_and_busy_areas_land_in_different_segments() {
        // Left half flat grey, right half noise.
        let (width, height) = (64, 32);
        let mut state = 7u32;
        let mut y = vec![128u8; width * height];
        for row in 0..height {
            for x in width / 2..width {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
                y[row * width + x] = (state >> 24) as u8;
            }
        }
        let frame = YuvFrame {
            width,
            height,
            y,
            u: vec![128; width * height / 4],
            v: vec![128; width * height / 4],
            y_stride: width,
            uv_stride: width / 2,
        };
        let segments = analyse(&frame);
        let (flat, busy) = (segments.map[0], segments.map[3]);
        assert_ne!(flat, busy);
        assert!(segments.alpha[usize::from(flat)] > segments.alpha[usize::from(busy)]);
    }
}
