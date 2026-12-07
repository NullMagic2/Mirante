//! Module: mirante_format_webp::lossless::encode::palette
//! Purpose: Finds a palette of at most 256 colours and maps pixels to indices.
//! Created: 2026-12-07
//! Architecture: Colours are collected in a small open-addressing table; the
//! palette is ordered to keep consecutive entries close (it is stored delta
//! coded), and indices of small palettes are bundled 2, 4 or 8 per pixel as the
//! colour indexing transform expects; ported from libwebp's palette utils
//! (BSD-3-Clause).

use crate::lossless::COLOR_CACHE_HASH_MUL;
use crate::lossless::transform::{ARGB_BLACK, sub_pixels, subsample_size};

pub const MAX_PALETTE_SIZE: usize = 256;
const TABLE_BITS: u32 = 10;
/// Red, green and blue differences weigh more than alpha when ordering.
const RGB_WEIGHT: u32 = 9;
/// Palettes larger than this are never bundled, so a trailing transparent black
/// entry need not be stored (the decoder pads with it).
pub const BUNDLED_PALETTE_LIMIT: usize = 16;

/// The distinct colours of `pixels` in ascending order, if there are at most 256.
pub fn find_palette(pixels: &[u32]) -> Option<Vec<u32>> {
    let mut table = [None::<u32>; 1 << TABLE_BITS];
    let mut count = 0;
    let mut last = !pixels[0];
    for &argb in pixels {
        if argb == last {
            continue;
        }
        last = argb;
        let mut key = (argb.wrapping_mul(COLOR_CACHE_HASH_MUL) >> (32 - TABLE_BITS)) as usize;
        loop {
            match table[key] {
                None => {
                    table[key] = Some(argb);
                    count += 1;
                    if count > MAX_PALETTE_SIZE {
                        return None;
                    }
                    break;
                }
                Some(color) if color == argb => break,
                Some(_) => key = (key + 1) & ((1 << TABLE_BITS) - 1),
            }
        }
    }
    let mut palette: Vec<u32> = table.iter().flatten().copied().collect();
    palette.sort_unstable();
    Some(palette)
}

fn component_distance(value: u32) -> u32 {
    let value = value & 0xff;
    if value <= 128 { value } else { 256 - value }
}

fn color_distance(a: u32, b: u32) -> u32 {
    let diff = sub_pixels(a, b);
    let rgb =
        component_distance(diff) + component_distance(diff >> 8) + component_distance(diff >> 16);
    rgb * RGB_WEIGHT + component_distance(diff >> 24)
}

/// True when some channel both rises and falls along the sorted palette, so
/// reordering can shrink the stored deltas.
fn has_non_monotonous_deltas(palette: &[u32]) -> bool {
    let mut signs = 0u32;
    let mut predict = 0;
    for &color in palette {
        let diff = sub_pixels(color, predict);
        for (shift, flag) in [(16, 1), (8, 8), (0, 64)] {
            let delta = (diff >> shift) & 0xff;
            if delta != 0 {
                signs |= if delta < 0x80 { flag } else { flag << 1 };
            }
        }
        predict = color;
    }
    signs & (signs << 1) != 0
}

/// Orders the sorted palette greedily so each entry is close to the previous
/// one.
pub fn minimize_deltas(sorted: &[u32]) -> Vec<u32> {
    let mut palette = sorted.to_vec();
    if !has_non_monotonous_deltas(sorted) {
        return palette;
    }
    let mut count = palette.len();
    // Transparent black goes last, where it need not be stored.
    if count > BUNDLED_PALETTE_LIMIT + 1 && palette[0] == 0 {
        count -= 1;
        palette.swap(0, count);
    }
    let mut predict = 0;
    for i in 0..count {
        let best = (i..count).min_by_key(|&k| color_distance(palette[k], predict)).unwrap_or(i);
        palette.swap(best, i);
        predict = palette[i];
    }
    palette
}

/// Index bits packed per pixel: 3 packs 8 indices, 2 packs 4, 1 packs 2.
pub fn bundle_bits(palette_size: usize) -> u32 {
    match palette_size {
        0..=2 => 3,
        3..=4 => 2,
        5..=16 => 1,
        _ => 0,
    }
}

/// Replaces each pixel by its palette index, bundled as the colour indexing
/// transform stores them; returns the packed image and its width.
pub fn map_to_palette(pixels: &[u32], width: usize, palette: &[u32]) -> (Vec<u32>, usize) {
    let bits = bundle_bits(palette.len());
    let packed_width = subsample_size(width, bits);
    let mut lookup: Vec<(u32, u32)> =
        palette.iter().enumerate().map(|(index, &color)| (color, index as u32)).collect();
    lookup.sort_unstable();
    let index_bits = 8 >> bits;
    let mut packed = vec![ARGB_BLACK; packed_width * (pixels.len() / width)];
    let (mut last_color, mut last_index) = (palette[0], 0);
    for (row, packed_row) in pixels.chunks_exact(width).zip(packed.chunks_exact_mut(packed_width)) {
        for (x, &argb) in row.iter().enumerate() {
            if argb != last_color {
                last_color = argb;
                last_index = lookup
                    .binary_search_by_key(&argb, |&(color, _)| color)
                    .map_or(0, |found| lookup[found].1);
            }
            let shift = 8 + (x & ((1 << bits) - 1)) as u32 * index_bits;
            packed_row[x >> bits] |= last_index << shift;
        }
    }
    (packed, packed_width)
}
