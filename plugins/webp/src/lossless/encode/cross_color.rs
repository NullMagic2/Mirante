//! Module: mirante_format_webp::lossless::encode::cross_color
//! Purpose: Chooses the cross-colour multipliers per tile and applies them.
//! Created: 2026-12-07
//! Architecture: Tiles in raster order; green-to-red is found by a binary-like
//! search, then green-to-blue and red-to-blue together by a shrinking search
//! over eight directions. Candidates are scored by entropy against the pixels
//! transformed so far, favouring small values and the neighbours' multipliers;
//! ported from libwebp's predictor_enc (BSD-3-Clause).

use super::entropy::combined_shannon_entropy;
use super::predictor::small_residual_bonus;
use crate::lossless::transform::{
    ARGB_BLACK, subsample_size, transform_blue, transform_color, transform_red,
};

const CHANNEL_VALUES: usize = 256;
/// Bits credited for a multiplier that is zero or repeats a neighbour's.
const REUSE_BONUS: f64 = 3.0;
const ZERO_WEIGHT: f64 = 3.0;
const BONUS_START: f64 = 240.0;
/// Halving steps for green-to-red (libwebp's count for quality 75).
const RED_ITERATIONS: u32 = 6;
const RED_FIRST_STEP: i32 = 32;
const BLUE_STEPS: [i32; 7] = [16, 16, 8, 4, 2, 2, 2];
/// At the finest step, a search still at zero stops.
const MIN_BLUE_STEP: i32 = 2;
const BLUE_DIRECTIONS: [(i32, i32); 8] =
    [(0, -1), (0, 1), (-1, 0), (1, 0), (-1, -1), (-1, 1), (1, -1), (1, 1)];

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Multipliers {
    green_to_red: u8,
    green_to_blue: u8,
    red_to_blue: u8,
}

impl Multipliers {
    fn from_code(code: u32) -> Self {
        let [green_to_red, green_to_blue, red_to_blue, _] = code.to_le_bytes();
        Self { green_to_red, green_to_blue, red_to_blue }
    }

    fn code(self) -> u32 {
        ARGB_BLACK
            | (u32::from(self.red_to_blue) << 16)
            | (u32::from(self.green_to_blue) << 8)
            | u32::from(self.green_to_red)
    }
}

/// The pixels of one tile, copied together since every candidate reads them.
struct Tile {
    pixels: Vec<u32>,
}

impl Tile {
    fn histogram(&self, channel: impl Fn(u32) -> u8) -> [u32; CHANNEL_VALUES] {
        let mut histogram = [0u32; CHANNEL_VALUES];
        self.pixels.iter().for_each(|&argb| histogram[usize::from(channel(argb))] += 1);
        histogram
    }
}

fn channel_cost(histogram: &[u32], accumulated: &[u32]) -> f64 {
    combined_shannon_entropy(histogram, accumulated)
        + small_residual_bonus(histogram, ZERO_WEIGHT, BONUS_START)
}

fn reuse_bonus(value: u8, neighbours: [u8; 2], candidate: i32) -> f64 {
    let matches = neighbours.iter().filter(|&&neighbour| neighbour == value).count();
    REUSE_BONUS * (matches as f64 + f64::from(u8::from(candidate == 0)))
}

fn best_green_to_red(tile: &Tile, previous: [Multipliers; 2], accumulated: &[u32]) -> u8 {
    let cost = |candidate: i32| {
        let value = candidate as u8;
        let histogram = tile.histogram(|argb| transform_red(value, argb));
        let neighbours = previous.map(|m| m.green_to_red);
        channel_cost(&histogram, accumulated) - reuse_bonus(value, neighbours, candidate)
    };
    let mut best = (0, cost(0));
    for iteration in 0..RED_ITERATIONS {
        let step = RED_FIRST_STEP >> iteration;
        for candidate in [best.0 - step, best.0 + step] {
            let candidate_cost = cost(candidate);
            if candidate_cost < best.1 {
                best = (candidate, candidate_cost);
            }
        }
    }
    best.0 as u8
}

fn best_green_red_to_blue(
    tile: &Tile,
    previous: [Multipliers; 2],
    accumulated: &[u32],
) -> (u8, u8) {
    let cost = |green: i32, red: i32| {
        let (green_value, red_value) = (green as u8, red as u8);
        let histogram = tile.histogram(|argb| transform_blue(green_value, red_value, argb));
        channel_cost(&histogram, accumulated)
            - reuse_bonus(green_value, previous.map(|m| m.green_to_blue), green)
            - reuse_bonus(red_value, previous.map(|m| m.red_to_blue), red)
    };
    let mut best = (0, 0, cost(0, 0));
    for step in BLUE_STEPS {
        for (green_direction, red_direction) in BLUE_DIRECTIONS {
            let green = best.0 + green_direction * step;
            let red = best.1 + red_direction * step;
            let candidate_cost = cost(green, red);
            if candidate_cost < best.2 {
                best = (green, red, candidate_cost);
            }
        }
        if step == MIN_BLUE_STEP && best.0 == 0 && best.1 == 0 {
            break;
        }
    }
    (best.0 as u8, best.1 as u8)
}

/// Transforms `pixels` in place tile by tile; returns the multipliers image.
pub fn apply_cross_color(pixels: &mut [u32], width: usize, height: usize, bits: u32) -> Vec<u32> {
    let tiles_wide = subsample_size(width, bits);
    let tiles_high = subsample_size(height, bits);
    let tile_size = 1 << bits;
    let mut codes = vec![0u32; tiles_wide * tiles_high];
    let mut red_accumulated = [0u32; CHANNEL_VALUES];
    let mut blue_accumulated = [0u32; CHANNEL_VALUES];
    let mut previous_x = Multipliers::default();
    let mut previous_y = Multipliers::default();
    for tile_y in 0..tiles_high {
        for tile_x in 0..tiles_wide {
            let index = tile_y * tiles_wide + tile_x;
            if tile_y > 0 {
                previous_y = Multipliers::from_code(codes[index - tiles_wide]);
            }
            let (x0, y0) = (tile_x * tile_size, tile_y * tile_size);
            let (tile_width, tile_height) = (tile_size.min(width - x0), tile_size.min(height - y0));
            let rows = pixels[y0 * width..].chunks(width).take(tile_height);
            let tile =
                Tile { pixels: rows.flat_map(|row| &row[x0..x0 + tile_width]).copied().collect() };
            let neighbours = [previous_x, previous_y];
            let green_to_red = best_green_to_red(&tile, neighbours, &red_accumulated);
            let (green_to_blue, red_to_blue) =
                best_green_red_to_blue(&tile, neighbours, &blue_accumulated);
            previous_x = Multipliers { green_to_red, green_to_blue, red_to_blue };
            codes[index] = previous_x.code();

            for y in y0..y0 + tile_height {
                for argb in &mut pixels[y * width + x0..][..tile_width] {
                    *argb = transform_color(codes[index], *argb);
                }
            }
            for y in y0..y0 + tile_height {
                for i in y * width + x0..y * width + x0 + tile_width {
                    let argb = pixels[i];
                    // Repeats are left to backward references.
                    if i >= 2 && argb == pixels[i - 2] && argb == pixels[i - 1] {
                        continue;
                    }
                    if i >= width + 2
                        && pixels[i - 2] == pixels[i - width - 2]
                        && pixels[i - 1] == pixels[i - width - 1]
                        && argb == pixels[i - width]
                    {
                        continue;
                    }
                    red_accumulated[usize::from((argb >> 16) as u8)] += 1;
                    blue_accumulated[usize::from(argb as u8)] += 1;
                }
            }
        }
    }
    codes
}
