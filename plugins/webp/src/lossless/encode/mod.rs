//! Module: mirante_format_webp::lossless::encode
//! Purpose: Encodes ARGB pixels as a VP8L lossless bitstream.
//! Created: 2026-12-07
//! Architecture: A quick entropy analysis picks the transforms (palette, or
//! subtract-green, predictor and cross-colour); each is applied and written with
//! its sub-image, then the transformed image is entropy coded (coded_image.rs).
//! Settings follow libwebp's default lossless effort (method 4, quality 75);
//! ported from libwebp's vp8l_enc (BSD-3-Clause).

mod backward_refs;
mod bit_writer;
mod clustering;
mod coded_image;
mod cross_color;
mod entropy;
mod histogram;
mod optimal_parse;
mod palette;
mod predictor;
mod prefix_code;

use super::transform::{sub_pixels, subsample_size, subtract_green};
use super::{
    COLOR_INDEXING_TRANSFORM, CROSS_COLOR_TRANSFORM, MIN_HUFFMAN_BITS, MIN_TRANSFORM_BITS,
    PALETTE_SIZE_BITS, PREDICTOR_TRANSFORM, SIGNATURE, SIGNATURE_BITS, SIZE_BITS,
    SUBTRACT_GREEN_TRANSFORM, TRANSFORM_BITS_BITS, TRANSFORM_KIND_BITS, VERSION_BITS,
};
use backward_refs::{MAX_COLOR_CACHE_BITS, Parse};
use bit_writer::BitWriter;
use coded_image::{MAX_HUFFMAN_BITS, write_main_image, write_sub_image};
use entropy::{bits_entropy, log2};
use palette::{BUNDLED_PALETTE_LIMIT, find_palette, map_to_palette, minimize_deltas};

const MAX_TRANSFORM_BITS: u32 = MIN_TRANSFORM_BITS + (1 << TRANSFORM_BITS_BITS) - 1;
/// Tile size exponents of libwebp's method 4: entropy tiles of 2^3 (2^5 with a
/// palette) and transform tiles no larger than 2^5.
const HISTOGRAM_BITS: u32 = 3;
const PALETTE_HISTOGRAM_BITS: u32 = 5;
const MAX_METHOD_TRANSFORM_BITS: u32 = 5;
/// Upper bounds on the number of tiles of the entropy and predictor images.
const MAX_HISTOGRAM_TILES: usize = 2600;
const MAX_PREDICTOR_TILES: usize = 1 << 14;
/// Bits charged per tile for the choice among 14 predictors or 24 multipliers.
const PREDICTOR_CHOICES: u32 = 14;
const CROSS_COLOR_CHOICES: u32 = 24;
/// Estimated bits per delta-coded palette entry.
const PALETTE_ENTRY_BITS: f64 = 8.0;
const OPAQUE: u32 = 0xff;

/// Encodes a complete VP8L chunk payload (signature, size header and image) for
/// pixels in 0xAARRGGBB order; dimensions are 1 to 16384.
pub fn encode_lossless(pixels: &[u32], width: usize, height: usize) -> Vec<u8> {
    let mut writer = BitWriter::default();
    writer.put(SIGNATURE, SIGNATURE_BITS);
    writer.put((width - 1) as u32, SIZE_BITS);
    writer.put((height - 1) as u32, SIZE_BITS);
    writer.put_flag(pixels.iter().any(|&argb| argb >> 24 != OPAQUE));
    writer.put(0, VERSION_BITS);
    write_image_stream(&mut writer, pixels, width, height);
    writer.finish()
}

/// Encodes the image stream alone, without signature and size, as an ALPH chunk
/// stores it.
pub fn encode_image_stream(pixels: &[u32], width: usize, height: usize) -> Vec<u8> {
    let mut writer = BitWriter::default();
    write_image_stream(&mut writer, pixels, width, height);
    writer.finish()
}

/// The transform combinations the analysis chooses between.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Direct,
    Spatial,
    SubtractGreen,
    SpatialSubtractGreen,
    Palette,
}

fn write_image_stream(writer: &mut BitWriter, pixels: &[u32], width: usize, height: usize) {
    let palette = find_palette(pixels);
    let histogram_bits = clamp_bits(
        width,
        height,
        if palette.is_some() { PALETTE_HISTOGRAM_BITS } else { HISTOGRAM_BITS },
        MIN_HUFFMAN_BITS,
        MAX_HUFFMAN_BITS,
        MAX_HISTOGRAM_TILES,
    );
    let transform_bits = histogram_bits.min(MAX_METHOD_TRANSFORM_BITS);
    let (mode, red_and_blue_zero) =
        analyze(pixels, width, height, palette.as_deref(), transform_bits);

    let mut image = pixels.to_vec();
    let mut image_width = width;
    let mut max_cache_bits = MAX_COLOR_CACHE_BITS;
    let mut parses = vec![Parse::Lz77, Parse::RunLength];
    if let (Mode::Palette, Some(sorted)) = (mode, &palette) {
        let palette = minimize_deltas(sorted);
        write_palette(writer, &palette);
        (image, image_width) = map_to_palette(pixels, width, &palette);
        // A cache larger than the palette cannot help.
        max_cache_bits = palette.len().ilog2() + 1;
        if palette.len() <= BUNDLED_PALETTE_LIMIT {
            parses.push(Parse::Box);
        }
    }
    if matches!(mode, Mode::SubtractGreen | Mode::SpatialSubtractGreen) {
        write_transform_kind(writer, SUBTRACT_GREEN_TRANSFORM);
        image.iter_mut().for_each(|argb| *argb = subtract_green(*argb));
    }
    if matches!(mode, Mode::Spatial | Mode::SpatialSubtractGreen) {
        let bits = clamp_bits(
            width,
            height,
            transform_bits,
            MIN_TRANSFORM_BITS,
            MAX_TRANSFORM_BITS,
            MAX_PREDICTOR_TILES,
        );
        let (mut modes, residuals) = predictor::residual_image(&image, width, height, bits);
        image = residuals;
        write_tile_transform(writer, PREDICTOR_TRANSFORM, &mut modes, width, height, bits);
        if !red_and_blue_zero {
            let mut codes =
                cross_color::apply_cross_color(&mut image, width, height, transform_bits);
            write_tile_transform(
                writer,
                CROSS_COLOR_TRANSFORM,
                &mut codes,
                width,
                height,
                transform_bits,
            );
        }
    }
    writer.put_flag(false);
    write_main_image(writer, &image, image_width, height, histogram_bits, max_cache_bits, &parses);
}

fn write_transform_kind(writer: &mut BitWriter, kind: u32) {
    writer.put_flag(true);
    writer.put(kind, TRANSFORM_KIND_BITS);
}

/// Writes a predictor or cross-colour transform with its tile image, enlarging
/// the tiles first where neighbouring tiles agree.
fn write_tile_transform(
    writer: &mut BitWriter,
    kind: u32,
    tiles: &mut [u32],
    width: usize,
    height: usize,
    bits: u32,
) {
    let bits = optimize_sampling(tiles, width, height, bits, MAX_TRANSFORM_BITS);
    write_transform_kind(writer, kind);
    writer.put(bits - MIN_TRANSFORM_BITS, TRANSFORM_BITS_BITS);
    let tiles_wide = subsample_size(width, bits);
    let tile_count = tiles_wide * subsample_size(height, bits);
    write_sub_image(writer, &tiles[..tile_count], tiles_wide);
}

/// Writes the colour indexing transform: the palette, delta coded.
fn write_palette(writer: &mut BitWriter, palette: &[u32]) {
    write_transform_kind(writer, COLOR_INDEXING_TRANSFORM);
    // The decoder pads the palette with transparent black.
    let stored = if palette.len() > BUNDLED_PALETTE_LIMIT + 1 && palette[palette.len() - 1] == 0 {
        palette.len() - 1
    } else {
        palette.len()
    };
    writer.put((stored - 1) as u32, PALETTE_SIZE_BITS);
    let mut deltas = vec![palette[0]];
    deltas.extend(palette[..stored].windows(2).map(|pair| sub_pixels(pair[1], pair[0])));
    write_sub_image(writer, &deltas, stored);
}

/// Clamps tile size exponent `bits` so the tile image has at most `max_tiles`
/// tiles, but more than one when smaller tiles allow it.
fn clamp_bits(width: usize, height: usize, bits: u32, min: u32, max: u32, max_tiles: usize) -> u32 {
    let tiles = |bits| subsample_size(width, bits) * subsample_size(height, bits);
    let mut bits = bits.clamp(min, max);
    while bits < max && tiles(bits) > max_tiles {
        bits += 1;
    }
    while bits > min && tiles(bits) == 1 && tiles(bits - 1) == 1 {
        bits -= 1;
    }
    bits
}

/// Enlarges the tiles of a tile image (`2^bits` pixels, up to `2^max_bits`) as
/// long as each larger tile would hold a single value, subsampling `image` in
/// place; returns the new exponent.
fn optimize_sampling(
    image: &mut [u32],
    width: usize,
    height: usize,
    bits: u32,
    max_bits: u32,
) -> u32 {
    let tiles_wide = subsample_size(width, bits);
    let tiles_high = subsample_size(height, bits);
    let mut best = bits;
    // Rows first: groups of rows must repeat their first row.
    while best < max_bits {
        let square = 1 << (best - bits);
        let rows_agree = (0..tiles_high).step_by(2 * square).all(|y| {
            y + square >= tiles_high
                || image[y * tiles_wide..][..tiles_wide]
                    == image[(y + square) * tiles_wide..][..tiles_wide]
        });
        if !rows_agree {
            break;
        }
        best += 1;
    }
    // Then columns: within each row, groups of tiles must be equal.
    while best > bits {
        let square = 1 << (best - bits);
        let columns_agree = image[..tiles_wide * tiles_high].chunks_exact(tiles_wide).all(|row| {
            row.chunks(square).all(|group| group.iter().all(|&value| value == group[0]))
        });
        if columns_agree {
            break;
        }
        best -= 1;
    }
    if best == bits {
        return bits;
    }
    let square = 1 << (best - bits);
    let (new_wide, new_high) = (subsample_size(width, best), subsample_size(height, best));
    for y in 0..new_high {
        for x in 0..new_wide {
            image[y * new_wide + x] = image[square * (y * tiles_wide + x)];
        }
    }
    best
}

/// Histograms gathered by `analyze`, each over 256 values.
#[derive(Clone, Copy)]
enum Population {
    Alpha,
    AlphaPredicted,
    Green,
    GreenPredicted,
    Red,
    RedPredicted,
    Blue,
    BluePredicted,
    RedMinusGreen,
    RedMinusGreenPredicted,
    BlueMinusGreen,
    BlueMinusGreenPredicted,
    PaletteHash,
}

const POPULATIONS: usize = Population::PaletteHash as usize + 1;
const PALETTE_HASH_MULTIPLIER: u64 = 0x39c5_fba7;

/// Picks the transforms by comparing the entropy of the pixels, of their left
/// differences, and of both with green subtracted (and of a palette, if there
/// is one); also reports whether red and blue are all zero in the choice.
fn analyze(
    pixels: &[u32],
    width: usize,
    height: usize,
    palette: Option<&[u32]>,
    transform_bits: u32,
) -> (Mode, bool) {
    use Population::*;
    if palette.is_some_and(|palette| palette.len() <= BUNDLED_PALETTE_LIMIT) {
        return (Mode::Palette, true);
    }
    let mut counts = vec![[0u32; 256]; POPULATIONS];
    let mut add = |population: Population, value: u32| {
        counts[population as usize][(value & 0xff) as usize] += 1
    };
    let mut previous = pixels[0];
    for (index, &argb) in pixels.iter().enumerate() {
        let diff = sub_pixels(argb, previous);
        previous = argb;
        // Repeats are left to backward references.
        if diff == 0 || (index >= width && argb == pixels[index - width]) {
            continue;
        }
        for (value, populations) in [
            (argb, [Alpha, Red, Green, Blue]),
            (diff, [AlphaPredicted, RedPredicted, GreenPredicted, BluePredicted]),
        ] {
            for (shift, population) in [24, 16, 8, 0].into_iter().zip(populations) {
                add(population, value >> shift);
            }
        }
        add(RedMinusGreen, (argb >> 16).wrapping_sub(argb >> 8));
        add(BlueMinusGreen, argb.wrapping_sub(argb >> 8));
        add(RedMinusGreenPredicted, (diff >> 16).wrapping_sub(diff >> 8));
        add(BlueMinusGreenPredicted, diff.wrapping_sub(diff >> 8));
        let hash =
            ((u64::from(argb) + u64::from(argb >> 19)) * PALETTE_HASH_MULTIPLIER) as u32 >> 24;
        add(PaletteHash, hash);
    }
    // At least one zero residual is likely, though the loop skipped them all.
    for population in [
        RedMinusGreenPredicted,
        BlueMinusGreenPredicted,
        RedPredicted,
        GreenPredicted,
        BluePredicted,
        AlphaPredicted,
    ] {
        counts[population as usize][0] += 1;
    }
    let entropy = |population: Population| bits_entropy(&counts[population as usize]);
    let tiles =
        (subsample_size(width, transform_bits) * subsample_size(height, transform_bits)) as f64;
    let mut candidates = vec![
        (Mode::Direct, entropy(Alpha) + entropy(Red) + entropy(Green) + entropy(Blue)),
        (
            Mode::Spatial,
            entropy(AlphaPredicted)
                + entropy(RedPredicted)
                + entropy(GreenPredicted)
                + entropy(BluePredicted)
                + tiles * log2(PREDICTOR_CHOICES),
        ),
        (
            Mode::SubtractGreen,
            entropy(Alpha) + entropy(RedMinusGreen) + entropy(Green) + entropy(BlueMinusGreen),
        ),
        (
            Mode::SpatialSubtractGreen,
            entropy(AlphaPredicted)
                + entropy(RedMinusGreenPredicted)
                + entropy(GreenPredicted)
                + entropy(BlueMinusGreenPredicted)
                + tiles * log2(CROSS_COLOR_CHOICES),
        ),
    ];
    if let Some(palette) = palette {
        candidates.push((
            Mode::Palette,
            entropy(PaletteHash) + palette.len() as f64 * PALETTE_ENTRY_BITS,
        ));
    }
    let mut best = candidates[0];
    for &candidate in &candidates[1..] {
        if candidate.1 < best.1 {
            best = candidate;
        }
    }
    let (red, blue) = match best.0 {
        Mode::Direct | Mode::Palette => (Red, Blue),
        Mode::Spatial => (RedPredicted, BluePredicted),
        Mode::SubtractGreen => (RedMinusGreen, BlueMinusGreen),
        Mode::SpatialSubtractGreen => (RedMinusGreenPredicted, BlueMinusGreenPredicted),
    };
    let red_and_blue_zero =
        (1..256).all(|value| counts[red as usize][value] == 0 && counts[blue as usize][value] == 0);
    (best.0, red_and_blue_zero)
}

#[cfg(test)]
mod tests;
