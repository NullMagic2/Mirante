//! Module: mirante_format_webp::lossless::encode::coded_image
//! Purpose: Writes an entropy-coded image: the main image or a sub-image.
//! Created: 2026-12-07
//! Architecture: Pixels become tokens (backward_refs.rs) under each candidate
//! parse, every candidate is coded and the smallest kept. The main image may
//! split its tokens into tile groups with their own prefix codes (clustering.rs)
//! and use a colour cache; sub-images use one group and no cache. The layout is
//! the one decode/'s read_coded_image expects; ported from libwebp's vp8l_enc
//! (BSD-3-Clause).

use super::backward_refs::{
    HashChain, Parse, References, Token, backward_references, prefix_encode,
};
use super::bit_writer::BitWriter;
use super::clustering::{HistogramImage, cluster};
use super::histogram::{ALPHA, BLUE, DISTANCE, GREEN, Histogram, NUM_CODES, RED};
use super::optimize_sampling;
use super::prefix_code::PrefixCode;
use crate::lossless::transform::{ARGB_BLACK, subsample_size};
use crate::lossless::{
    CACHE_BITS_BITS, HUFFMAN_BITS_BITS, MIN_HUFFMAN_BITS, NUM_LENGTH_CODES, NUM_LITERAL_CODES,
};

/// Largest tile size of the entropy image (2^9 pixels).
pub const MAX_HUFFMAN_BITS: u32 = MIN_HUFFMAN_BITS + (1 << HUFFMAN_BITS_BITS) - 1;

/// The parses tried for sub-images.
const SUB_IMAGE_PARSES: [Parse; 2] = [Parse::Lz77, Parse::RunLength];

/// Writes a sub-image (transform data, palette or entropy image): one group of
/// prefix codes, no colour cache.
pub fn write_sub_image(writer: &mut BitWriter, pixels: &[u32], width: usize) {
    let chain = HashChain::new(pixels, width);
    let candidates = SUB_IMAGE_PARSES.map(|parse| {
        let references = backward_references(pixels, width, &chain, parse, 0);
        let mut candidate = BitWriter::default();
        candidate.put_flag(false);
        let histogram = Histogram::from_tokens(&references.tokens, 0);
        let codes = write_codes(&mut candidate, &histogram);
        write_tokens(&mut candidate, &references.tokens, width, None, std::slice::from_ref(&codes));
        candidate
    });
    append_smallest(writer, candidates);
}

fn append_smallest(writer: &mut BitWriter, candidates: impl IntoIterator<Item = BitWriter>) {
    if let Some(best) = candidates.into_iter().min_by_key(BitWriter::byte_len) {
        writer.append(&best);
    }
}

/// Writes the main image with up to `max_cache_bits` of colour cache and code
/// groups over tiles of `2^histogram_bits` pixels, keeping the smallest of the
/// given parses (coded in parallel).
pub fn write_main_image(
    writer: &mut BitWriter,
    pixels: &[u32],
    width: usize,
    height: usize,
    histogram_bits: u32,
    max_cache_bits: u32,
    parses: &[Parse],
) {
    let chain = HashChain::new(pixels, width);
    let candidates: Vec<BitWriter> = std::thread::scope(|scope| {
        let workers: Vec<_> = parses
            .iter()
            .map(|&parse| {
                let chain = &chain;
                scope.spawn(move || {
                    let references =
                        backward_references(pixels, width, chain, parse, max_cache_bits);
                    write_grouped(width, height, histogram_bits, &references)
                })
            })
            .collect();
        workers.into_iter().map(|worker| worker.join().expect("encoder thread")).collect()
    });
    append_smallest(writer, candidates);
}

fn write_grouped(
    width: usize,
    height: usize,
    histogram_bits: u32,
    references: &References,
) -> BitWriter {
    let mut writer = BitWriter::default();
    let cache_bits = references.cache_bits;
    writer.put_flag(cache_bits > 0);
    if cache_bits > 0 {
        writer.put(cache_bits, CACHE_BITS_BITS);
    }
    let HistogramImage { histograms, mut symbols } =
        cluster(&references.tokens, width, height, histogram_bits, cache_bits);
    let grouped = histograms.len() > 1;
    writer.put_flag(grouped);
    let mut bits = histogram_bits;
    if grouped {
        symbols.iter_mut().for_each(|symbol| *symbol = ARGB_BLACK | (*symbol << 8));
        bits = optimize_sampling(&mut symbols, width, height, histogram_bits, MAX_HUFFMAN_BITS);
        writer.put(bits - MIN_HUFFMAN_BITS, HUFFMAN_BITS_BITS);
        let tiles_wide = subsample_size(width, bits);
        let tile_count = tiles_wide * subsample_size(height, bits);
        write_sub_image(&mut writer, &symbols[..tile_count], tiles_wide);
    }
    let codes: Vec<[PrefixCode; NUM_CODES]> =
        histograms.iter().map(|histogram| write_codes(&mut writer, histogram)).collect();
    let group_image = grouped.then(|| GroupImage {
        bits,
        tiles_wide: subsample_size(width, bits),
        symbols: &symbols,
    });
    write_tokens(&mut writer, &references.tokens, width, group_image, &codes);
    writer
}

/// Builds and writes the five prefix codes of one group.
fn write_codes(writer: &mut BitWriter, histogram: &Histogram) -> [PrefixCode; NUM_CODES] {
    let codes = histogram.populations.each_ref().map(|counts| PrefixCode::new(counts));
    codes.iter().for_each(|code| code.write(writer));
    codes
}

/// Which group codes each tile; symbols hold the group in the green channel.
struct GroupImage<'a> {
    bits: u32,
    tiles_wide: usize,
    symbols: &'a [u32],
}

fn write_tokens(
    writer: &mut BitWriter,
    tokens: &[Token],
    width: usize,
    groups: Option<GroupImage>,
    codes: &[[PrefixCode; NUM_CODES]],
) {
    let (mut x, mut y) = (0, 0);
    for token in tokens {
        let group = match &groups {
            Some(image) => {
                let symbol =
                    image.symbols[(y >> image.bits) * image.tiles_wide + (x >> image.bits)];
                &codes[((symbol >> 8) & 0xffff) as usize]
            }
            None => &codes[0],
        };
        match *token {
            Token::Literal(argb) => {
                let [alpha, red, green, blue] = argb.to_be_bytes().map(usize::from);
                group[GREEN].write_symbol(writer, green);
                group[RED].write_symbol(writer, red);
                group[BLUE].write_symbol(writer, blue);
                group[ALPHA].write_symbol(writer, alpha);
            }
            Token::CacheIndex(key) => {
                group[GREEN]
                    .write_symbol(writer, NUM_LITERAL_CODES + NUM_LENGTH_CODES + usize::from(key));
            }
            Token::Copy { length, distance } => {
                let (code, extra_bits, extra) = prefix_encode(u32::from(length));
                group[GREEN].write_symbol(writer, NUM_LITERAL_CODES + code);
                writer.put(extra, extra_bits);
                let (code, extra_bits, extra) = prefix_encode(distance);
                group[DISTANCE].write_symbol(writer, code);
                writer.put(extra, extra_bits);
            }
        }
        x += token.pixel_count();
        y += x / width;
        x %= width;
    }
}
