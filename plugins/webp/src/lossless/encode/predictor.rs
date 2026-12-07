//! Module: mirante_format_webp::lossless::encode::predictor
//! Purpose: Chooses a predictor mode per tile and computes the residual image.
//! Created: 2026-12-07
//! Architecture: Tiles are visited in raster order; each of the 14 modes is
//! scored by the entropy its residuals add to the residuals chosen so far, with
//! a bonus for small residuals and for repeating a neighbour tile's mode. The
//! residual histograms of each row of tiles are gathered in parallel. The
//! predictors are transform.rs's, shared with the decoder; ported from libwebp's
//! predictor_enc (BSD-3-Clause).

use super::entropy::combined_shannon_entropy;
use crate::lossless::transform::{
    ARGB_BLACK, NUM_PREDICTOR_MODES, predict_residuals, subsample_size,
};

const CHANNEL_VALUES: usize = 256;
const HISTOGRAM_SIZE: usize = 4 * CHANNEL_VALUES;
/// Bits credited for using the mode of the tile to the left or above.
const SAME_MODE_BONUS: f64 = 15.0;
/// Weight of the residuals near zero in `small_residual_bonus` (percent), its
/// decay per step away from zero, the residuals it covers and its scale.
const SPATIAL_BONUS_START: f64 = 94.0;
const BONUS_DECAY: f64 = 0.6;
const BONUS_RESIDUALS: usize = 16;
const BONUS_SCALE: f64 = 0.1;

/// Bits credited to a residual histogram for values close to zero (counting
/// both signs), weighted by `zero_weight` at zero and decaying away from it.
pub fn small_residual_bonus(counts: &[u32], zero_weight: f64, start: f64) -> f64 {
    let mut weight = start / 100.0;
    let mut bits = zero_weight * f64::from(counts[0]);
    for i in 1..BONUS_RESIDUALS {
        bits += weight * f64::from(counts[i] + counts[CHANNEL_VALUES - i]);
        weight *= BONUS_DECAY;
    }
    -bits * BONUS_SCALE
}

fn add_to_histogram(histogram: &mut [u32], pixels: &[u32]) {
    for &argb in pixels {
        let [alpha, red, green, blue] = argb.to_be_bytes().map(usize::from);
        histogram[alpha] += 1;
        histogram[CHANNEL_VALUES + red] += 1;
        histogram[2 * CHANNEL_VALUES + green] += 1;
        histogram[3 * CHANNEL_VALUES + blue] += 1;
    }
}

/// Picks a mode for each tile of `2^bits` pixels; returns the modes (in the
/// green channel, as the transform image stores them) and the residuals.
pub fn residual_image(
    pixels: &[u32],
    width: usize,
    height: usize,
    bits: u32,
) -> (Vec<u32>, Vec<u32>) {
    let tiles_wide = subsample_size(width, bits);
    let tiles_high = subsample_size(height, bits);
    let tile_size = 1 << bits;
    let mut modes = vec![0u32; tiles_wide * tiles_high];
    let mut accumulated = vec![0u32; HISTOGRAM_SIZE];
    let tile_histograms = NUM_PREDICTOR_MODES as usize * HISTOGRAM_SIZE;
    let mut histograms = vec![0u32; tiles_wide * tile_histograms];
    let threads = std::thread::available_parallelism().map_or(1, |count| count.get());
    let tiles_per_thread = tiles_wide.div_ceil(threads);

    for tile_y in 0..tiles_high {
        // The residual histograms of a row of tiles do not depend on the modes
        // chosen so far, so they are gathered in parallel.
        histograms.fill(0);
        std::thread::scope(|scope| {
            let parts = histograms.chunks_mut(tiles_per_thread * tile_histograms);
            for (part_index, part) in parts.enumerate() {
                scope.spawn(move || {
                    let mut residuals = vec![0u32; tile_size];
                    for (offset, tile) in part.chunks_exact_mut(tile_histograms).enumerate() {
                        let x0 = (part_index * tiles_per_thread + offset) << bits;
                        let row = &mut residuals[..tile_size.min(width - x0)];
                        let rows = tile_y << bits..((tile_y + 1) << bits).min(height);
                        for (mode, histogram) in tile.chunks_exact_mut(HISTOGRAM_SIZE).enumerate() {
                            for y in rows.clone() {
                                predict_residuals(pixels, width, y, x0, mode as u32, row);
                                add_to_histogram(histogram, row);
                            }
                        }
                    }
                });
            }
        });

        for tile_x in 0..tiles_wide {
            let tile = &histograms[tile_x * tile_histograms..][..tile_histograms];
            let mode_of = |index: usize| (modes[index] >> 8) & 0xff;
            let left = (tile_x > 0).then(|| mode_of(tile_y * tiles_wide + tile_x - 1));
            let above = (tile_y > 0).then(|| mode_of((tile_y - 1) * tiles_wide + tile_x));
            let mut best = (0, f64::INFINITY);
            for (mode, histogram) in tile.chunks_exact(HISTOGRAM_SIZE).enumerate() {
                let mut cost = 0.0;
                for (channel, total) in histogram
                    .chunks_exact(CHANNEL_VALUES)
                    .zip(accumulated.chunks_exact(CHANNEL_VALUES))
                {
                    cost += small_residual_bonus(channel, 1.0, SPATIAL_BONUS_START);
                    cost += combined_shannon_entropy(channel, total);
                }
                let mode = mode as u32;
                cost -= SAME_MODE_BONUS * f64::from(u8::from(left == Some(mode)));
                cost -= SAME_MODE_BONUS * f64::from(u8::from(above == Some(mode)));
                if cost < best.1 {
                    best = (mode, cost);
                }
            }
            let chosen = &tile[best.0 as usize * HISTOGRAM_SIZE..][..HISTOGRAM_SIZE];
            accumulated.iter_mut().zip(chosen).for_each(|(total, count)| *total += count);
            modes[tile_y * tiles_wide + tile_x] = ARGB_BLACK | (best.0 << 8);
        }
    }

    let mut output = vec![0u32; pixels.len()];
    for (y, row) in output.chunks_exact_mut(width).enumerate() {
        for (tile_x, segment) in row.chunks_mut(tile_size).enumerate() {
            let mode = (modes[(y >> bits) * tiles_wide + tile_x] >> 8) & 0xff;
            predict_residuals(pixels, width, y, tile_x << bits, mode, segment);
        }
    }
    (modes, output)
}
