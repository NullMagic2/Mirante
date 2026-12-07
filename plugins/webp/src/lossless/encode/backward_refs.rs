//! Module: mirante_format_webp::lossless::encode::backward_refs
//! Purpose: Turns pixels into literals, colour cache hits and LZ77 copies.
//! Created: 2026-12-07
//! Architecture: A hash chain over pixel pairs finds a long match at every pixel
//! (searched in parallel segments); plain LZ77, run-length-only and
//! short-distance ("box") parses are built from it, the LZ77 ones refined by
//! cost (optimal_parse.rs), and each gets the colour cache size of least
//! estimated cost. Distances become the 2D distance codes at once; ported from
//! libwebp (BSD-3-Clause).

use super::histogram::Histogram;
use super::optimal_parse::optimal_parse;
use crate::lossless::{CODE_TO_PLANE, ColorCache, MAX_CACHE_BITS};

pub const MAX_LENGTH_BITS: u32 = 12;
pub const MAX_LENGTH: usize = (1 << MAX_LENGTH_BITS) - 1;
/// Distances beyond this many pixels are not searched (1M minus the 120 codes
/// for nearby pixels).
const WINDOW_SIZE: usize = (1 << 20) - 120;
/// Rows behind the current pixel the hash chain searches.
const WINDOW_ROWS: usize = 256;
const HASH_BITS: u32 = 18;
const HASH_MULTIPLIER_HI: u32 = 0xc6a4_a793;
const HASH_MULTIPLIER_LO: u32 = 0x5bd1_e996;
/// Candidates visited per pixel, libwebp's choice for quality 75.
const MAX_CHAIN_ITERATIONS: u32 = 51;
/// Matches longer than this stop the chain search early.
const GOOD_ENOUGH_LENGTH: usize = 256;
/// Shorter matches cost more than the literals they replace.
const MIN_LENGTH: usize = 4;
/// The box parse only considers the distances with the cheapest codes.
const BOX_DISTANCE_CODES: usize = 32;
const BOX_RADIUS: isize = 6;
/// Colour cache sizes above this are not tried.
pub const MAX_COLOR_CACHE_BITS: u32 = 10;
const NO_POSITION: u32 = u32::MAX;
/// Images are searched in segments of at least this many pixels per thread.
const MIN_SEGMENT: usize = 1 << 16;
const DISTANCE_CODE_OFFSET: usize = CODE_TO_PLANE.len();

/// Inverse of CODE_TO_PLANE: plane value to distance code minus one.
static PLANE_TO_CODE: [u8; 128] = {
    let mut table = [u8::MAX; 128];
    let mut code = 0;
    while code < CODE_TO_PLANE.len() {
        table[CODE_TO_PLANE[code] as usize] = code as u8;
        code += 1;
    }
    table
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Token {
    Literal(u32),
    CacheIndex(u16),
    /// `distance` is the distance code written to the stream.
    Copy {
        length: u16,
        distance: u32,
    },
}

impl Token {
    pub fn pixel_count(&self) -> usize {
        match self {
            Self::Copy { length, .. } => usize::from(*length),
            _ => 1,
        }
    }
}

/// Splits a length or distance code (at least 1) into its prefix symbol, the
/// number of extra bits and their value; the inverse of decode/'s prefix_value.
pub fn prefix_encode(value: u32) -> (usize, u32, u32) {
    let value = value - 1;
    if value < 2 {
        return (value as usize, 0, 0);
    }
    let highest_bit = value.ilog2();
    let second_bit = (value >> (highest_bit - 1)) & 1;
    let extra_bits = highest_bit - 1;
    ((2 * highest_bit + second_bit) as usize, extra_bits, value & ((1 << extra_bits) - 1))
}

/// The distance code of a pixel `distance` back: one of the 120 short codes for
/// nearby pixels in the 2D plane, or the distance plus 120.
pub fn distance_code(width: usize, distance: usize) -> u32 {
    let rows = distance / width;
    let columns = distance - rows * width;
    let code = if columns <= 8 && rows < 8 {
        PLANE_TO_CODE[rows * 16 + 8 - columns]
    } else if columns + 8 > width && rows < 7 {
        PLANE_TO_CODE[(rows + 1) * 16 + 8 + width - columns]
    } else {
        return (distance + DISTANCE_CODE_OFFSET) as u32;
    };
    u32::from(code) + 1
}

/// Length of the common prefix of `pixels[a..]` and `pixels[b..]`, up to `limit`.
fn match_length(pixels: &[u32], a: usize, b: usize, limit: usize) -> usize {
    pixels[a..a + limit].iter().zip(&pixels[b..b + limit]).take_while(|(x, y)| x == y).count()
}

/// Like `match_length`, but returns 0 at once when the match cannot beat `best`.
fn longer_match(pixels: &[u32], a: usize, b: usize, best: usize, limit: usize) -> usize {
    if pixels[a + best] != pixels[b + best] { 0 } else { match_length(pixels, a, b, limit) }
}

/// For every pixel, the longest match found within the window: its distance and
/// length (zero when there is none).
pub struct HashChain {
    offset_length: Vec<u32>,
}

impl HashChain {
    fn from_parts(offset: usize, length: usize) -> u32 {
        ((offset as u32) << MAX_LENGTH_BITS) | length as u32
    }

    pub fn offset(&self, pos: usize) -> usize {
        (self.offset_length[pos] >> MAX_LENGTH_BITS) as usize
    }

    pub fn length(&self, pos: usize) -> usize {
        (self.offset_length[pos] as usize) & MAX_LENGTH
    }

    /// Searches every position, in parallel over segments of the image.
    pub fn new(pixels: &[u32], width: usize) -> Self {
        let size = pixels.len();
        let mut offset_length = vec![0; size];
        if size <= 2 {
            return Self { offset_length };
        }
        let links = link_equal_hashes(pixels);
        let window = (width * WINDOW_ROWS).min(WINDOW_SIZE);
        let threads = std::thread::available_parallelism().map_or(1, |count| count.get());
        let segment = size.div_ceil(threads).max(MIN_SEGMENT);
        if segment >= size {
            search_segment(pixels, width, &links, window, 0, &mut offset_length);
            return Self { offset_length };
        }
        std::thread::scope(|scope| {
            for (index, part) in offset_length.chunks_mut(segment).enumerate() {
                let links = &links;
                scope.spawn(move || {
                    search_segment(pixels, width, links, window, index * segment, part)
                });
            }
        });
        Self { offset_length }
    }
}

/// Finds the best match of positions `start..start + out.len()` (the first and
/// last pixel of the image have none), from the end backwards.
fn search_segment(
    pixels: &[u32],
    width: usize,
    links: &[u32],
    window: usize,
    start: usize,
    out: &mut [u32],
) {
    let size = pixels.len();
    let low = start.max(1);
    let end = (start + out.len()).min(size - 1);
    if end <= low {
        return;
    }
    let mut base = end - 1;
    loop {
        let max_length = (size - 1 - base).min(MAX_LENGTH);
        let min_pos = base.saturating_sub(window);
        let mut iterations = MAX_CHAIN_ITERATIONS;
        let (mut best_length, mut best_distance) = (0, 0);
        if base >= width {
            let length = longer_match(pixels, base - width, base, best_length, max_length);
            if length > best_length {
                (best_length, best_distance) = (length, width);
            }
            iterations -= 1;
        }
        let length = longer_match(pixels, base - 1, base, best_length, max_length);
        if length > best_length {
            (best_length, best_distance) = (length, 1);
        }
        iterations -= 1;

        let mut pos = if best_length == MAX_LENGTH { NO_POSITION } else { links[base] };
        let mut best_pixel = pixels[base + best_length];
        while pos != NO_POSITION && pos as usize >= min_pos {
            iterations -= 1;
            if iterations == 0 {
                break;
            }
            let candidate = pos as usize;
            pos = links[candidate];
            if pixels[candidate + best_length] != best_pixel {
                continue;
            }
            let length = match_length(pixels, candidate, base, max_length);
            if length > best_length {
                (best_length, best_distance) = (length, base - candidate);
                best_pixel = pixels[base + best_length];
                if best_length >= GOOD_ENOUGH_LENGTH.min(max_length) {
                    break;
                }
            }
        }

        // While both intervals keep matching to the left, the same distance
        // gives the best match there too.
        let mut max_base = base;
        loop {
            out[base - start] = HashChain::from_parts(best_distance, best_length);
            if base == low {
                return;
            }
            base -= 1;
            if best_distance == 0
                || base < best_distance
                || pixels[base - best_distance] != pixels[base]
            {
                break;
            }
            // At the length limit a closer match might exist; distance one
            // cannot be beaten.
            if best_length == MAX_LENGTH && best_distance != 1 && base + MAX_LENGTH < max_base {
                break;
            }
            if best_length < MAX_LENGTH {
                best_length += 1;
                max_base = base;
            }
        }
    }
}

fn pair_hash(first: u32, second: u32) -> usize {
    let key = second
        .wrapping_mul(HASH_MULTIPLIER_HI)
        .wrapping_add(first.wrapping_mul(HASH_MULTIPLIER_LO));
    (key >> (32 - HASH_BITS)) as usize
}

/// For every position but the last, the previous position with the same hash of
/// the pixel pair starting there. Inside runs of one colour the hash covers the
/// colour and the run length left, so runs match runs of the same length.
fn link_equal_hashes(pixels: &[u32]) -> Vec<u32> {
    let size = pixels.len();
    let mut chain = vec![NO_POSITION; size];
    let mut last_seen = vec![NO_POSITION; 1 << HASH_BITS];
    let mut link = |chain: &mut [u32], pos: usize, hash: usize| {
        chain[pos] = last_seen[hash];
        last_seen[hash] = pos as u32;
    };
    let mut in_run = pixels[0] == pixels[1];
    let mut pos = 0;
    while pos < size - 2 {
        let next_in_run = pixels[pos + 1] == pixels[pos + 2];
        if in_run && next_in_run {
            let color = pixels[pos];
            let mut run = 1;
            while pos + run + 2 < size && pixels[pos + run + 2] == color {
                run += 1;
            }
            // Pixels deep inside long runs stay unlinked: distance one covers them.
            if run > MAX_LENGTH {
                pos += run - MAX_LENGTH;
                run = MAX_LENGTH;
            }
            while run > 0 {
                link(&mut chain, pos, pair_hash(color, run as u32));
                run -= 1;
                pos += 1;
            }
            in_run = false;
        } else {
            link(&mut chain, pos, pair_hash(pixels[pos], pixels[pos + 1]));
            pos += 1;
            in_run = next_in_run;
        }
    }
    link(&mut chain, pos, pair_hash(pixels[pos], pixels[pos + 1]));
    chain
}

fn copy_token(width: usize, distance: usize, length: usize) -> Token {
    Token::Copy { length: length as u16, distance: distance_code(width, distance) }
}

/// Greedy LZ77 over the hash chain, which still checks whether stopping a copy
/// early lets the next one reach further.
fn lz77(pixels: &[u32], width: usize, chain: &HashChain) -> Vec<Token> {
    let size = pixels.len();
    let mut tokens = Vec::new();
    let mut last_checked = 0;
    let mut i = 0;
    while i < size {
        let mut length = chain.length(i);
        let offset = chain.offset(i);
        if length >= MIN_LENGTH {
            let initial = length;
            let mut max_reach = 0;
            let end = (i + initial).min(size - 1);
            last_checked = last_checked.max(i);
            for j in last_checked + 1..=end {
                let length_j = chain.length(j);
                let reach = j + if length_j >= MIN_LENGTH { length_j } else { 1 };
                if reach > max_reach {
                    length = j - i;
                    max_reach = reach;
                    if max_reach >= size {
                        break;
                    }
                }
            }
        } else {
            length = 1;
        }
        if length == 1 {
            tokens.push(Token::Literal(pixels[i]));
        } else {
            tokens.push(copy_token(width, offset, length));
        }
        i += length;
    }
    tokens
}

/// Only copies from the previous pixel or the pixel above.
fn rle(pixels: &[u32], width: usize) -> Vec<Token> {
    let size = pixels.len();
    let mut tokens = vec![Token::Literal(pixels[0])];
    let mut i = 1;
    while i < size {
        let max_length = (size - i).min(MAX_LENGTH);
        let run = longer_match(pixels, i, i - 1, 0, max_length);
        let above = if i < width { 0 } else { longer_match(pixels, i, i - width, 0, max_length) };
        if run >= above && run >= MIN_LENGTH {
            tokens.push(copy_token(width, 1, run));
            i += run;
        } else if above >= MIN_LENGTH {
            tokens.push(copy_token(width, width, above));
            i += above;
        } else {
            tokens.push(Token::Literal(pixels[i]));
            i += 1;
        }
    }
    tokens
}

/// LZ77 restricted to the distances with the cheapest codes, which suits images
/// with few colours.
fn lz77_box(pixels: &[u32], width: usize, best: &HashChain) -> (Vec<Token>, HashChain) {
    let size = pixels.len();
    // How often each pixel repeats from its position on, capped at MAX_LENGTH.
    let mut repeats = vec![1u16; size];
    for i in (0..size.saturating_sub(1)).rev() {
        if pixels[i] == pixels[i + 1] {
            repeats[i] = repeats[i + 1] + u16::from(usize::from(repeats[i + 1]) != MAX_LENGTH);
        }
    }

    // The window offsets in distance code order, and those not reachable from
    // the previous pixel's window by one more step.
    let mut by_code = [0usize; BOX_DISTANCE_CODES];
    for y in 0..=BOX_RADIUS {
        for x in -BOX_RADIUS..=BOX_RADIUS {
            let offset = y * width as isize + x;
            if offset <= 0 {
                continue;
            }
            let code = distance_code(width, offset as usize) as usize - 1;
            if code < BOX_DISTANCE_CODES {
                by_code[code] = offset as usize;
            }
        }
    }
    let offsets: Vec<usize> = by_code.into_iter().filter(|&offset| offset != 0).collect();
    let new_offsets: Vec<usize> =
        offsets.iter().copied().filter(|&offset| !offsets.contains(&(offset - 1))).collect();

    let mut offset_length = vec![0u32; size];
    let (mut previous_offset, mut previous_length) = (0usize, 0usize);
    for i in 1..size {
        let mut best_length = best.length(i);
        let mut best_offset = best.offset(i);
        let keep_best = best_length >= MAX_LENGTH && offsets.contains(&best_offset);
        if !keep_best {
            // A copy continuing from the previous pixel only needs the offsets
            // it could not reach.
            let use_previous = previous_length > 1 && previous_length < MAX_LENGTH;
            let candidates = if use_previous { &new_offsets } else { &offsets };
            best_length = if use_previous { previous_length - 1 } else { 0 };
            best_offset = if use_previous { previous_offset } else { 0 };
            for &offset in candidates {
                let Some(mut j_offset) = i.checked_sub(offset) else { continue };
                if pixels[j_offset] != pixels[i] {
                    continue;
                }
                let mut j = i;
                let mut length = 0;
                loop {
                    let (count_offset, count) = (repeats[j_offset], repeats[j]);
                    if count_offset != count {
                        length += usize::from(count_offset.min(count));
                        break;
                    }
                    length += usize::from(count_offset);
                    j_offset += usize::from(count_offset);
                    j += usize::from(count_offset);
                    if length > MAX_LENGTH || j >= size || pixels[j_offset] != pixels[j] {
                        break;
                    }
                }
                if length > best_length {
                    best_offset = offset;
                    if length >= MAX_LENGTH {
                        best_length = MAX_LENGTH;
                        break;
                    }
                    best_length = length;
                }
            }
        }
        if best_length <= MIN_LENGTH {
            (previous_offset, previous_length) = (0, 0);
        } else {
            offset_length[i] = HashChain::from_parts(best_offset, best_length);
            (previous_offset, previous_length) = (best_offset, best_length);
        }
    }
    let chain = HashChain { offset_length };
    (lz77(pixels, width, &chain), chain)
}

/// Replaces literals already in a colour cache of `bits` by cache hits.
fn apply_cache(pixels: &[u32], bits: u32, tokens: &mut [Token]) {
    let mut cache = ColorCache::new(bits);
    let mut pos = 0;
    for token in tokens.iter_mut() {
        match *token {
            Token::Literal(argb) => {
                match cache.find(argb) {
                    Some(key) => *token = Token::CacheIndex(key as u16),
                    None => cache.insert(argb),
                }
                pos += 1;
            }
            Token::Copy { length, .. } => {
                let length = usize::from(length);
                pixels[pos..pos + length].iter().for_each(|&argb| cache.insert(argb));
                pos += length;
            }
            Token::CacheIndex(_) => unreachable!("tokens start without a cache"),
        }
    }
}

/// The cache size (up to `max_bits`, 0 for none) whose histogram has the lowest
/// estimated cost; copies cost the same for every size and are ignored.
fn best_cache_bits(pixels: &[u32], tokens: &[Token], max_bits: u32) -> u32 {
    if max_bits == 0 {
        return 0;
    }
    let mut histograms: Vec<Histogram> = (0..=max_bits).map(Histogram::new).collect();
    let mut caches: Vec<ColorCache> =
        (0..=max_bits).map(|bits| ColorCache::new(bits.max(1))).collect();
    let largest = &caches[max_bits as usize];
    let shift = largest.shift;
    let mut pos = 0;
    for token in tokens {
        match *token {
            Token::Literal(argb) => {
                // Smaller caches use the leading bits of the largest one's key.
                let mut key =
                    (argb.wrapping_mul(crate::lossless::COLOR_CACHE_HASH_MUL) >> shift) as usize;
                histograms[0].add_literal(argb);
                for bits in (1..=max_bits as usize).rev() {
                    if caches[bits].colors[key] == argb {
                        histograms[bits].add_cache_index(key);
                    } else {
                        caches[bits].colors[key] = argb;
                        histograms[bits].add_literal(argb);
                    }
                    key >>= 1;
                }
                pos += 1;
            }
            Token::Copy { length, .. } => {
                let (code, _, _) = prefix_encode(u32::from(length));
                histograms.iter_mut().for_each(|histogram| histogram.add_length_code(code));
                let mut previous = !pixels[pos];
                for &argb in &pixels[pos..pos + usize::from(length)] {
                    if argb != previous {
                        caches[1..].iter_mut().for_each(|cache| cache.insert(argb));
                        previous = argb;
                    }
                }
                pos += usize::from(length);
            }
            Token::CacheIndex(_) => unreachable!("tokens start without a cache"),
        }
    }
    let mut best = (0, f64::INFINITY);
    for (bits, histogram) in histograms.iter().enumerate() {
        let cost = histogram.estimate_bits();
        if cost < best.1 {
            best = (bits as u32, cost);
        }
    }
    best.0
}

/// The parses to try; the encoder keeps whichever codes smallest.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Parse {
    /// LZ77 over the hash chain, refined by cost.
    Lz77,
    /// Copies of the previous pixel or the pixel above only.
    RunLength,
    /// LZ77 over the cheapest distance codes, refined by cost; suits images
    /// with few colours.
    Box,
}

/// The parsed image and the colour cache size it uses.
pub struct References {
    pub tokens: Vec<Token>,
    pub cache_bits: u32,
}

/// Adds the cheapest colour cache (up to `max_bits`) to a cache-free parse.
fn with_best_cache(pixels: &[u32], mut tokens: Vec<Token>, max_bits: u32) -> References {
    let cache_bits = best_cache_bits(pixels, &tokens, max_bits);
    if cache_bits > 0 {
        apply_cache(pixels, cache_bits, &mut tokens);
    }
    References { tokens, cache_bits }
}

/// Parses `pixels` as `parse` with a colour cache of up to `max_cache_bits` bits
/// (0 for none).
pub fn backward_references(
    pixels: &[u32],
    width: usize,
    chain: &HashChain,
    parse: Parse,
    max_cache_bits: u32,
) -> References {
    debug_assert!(max_cache_bits <= MAX_CACHE_BITS);
    let (tokens, box_chain) = match parse {
        Parse::RunLength => return with_best_cache(pixels, rle(pixels, width), max_cache_bits),
        Parse::Lz77 => (lz77(pixels, width, chain), None),
        Parse::Box => {
            let (tokens, box_chain) = lz77_box(pixels, width, chain);
            (tokens, Some(box_chain))
        }
    };
    let references = with_best_cache(pixels, tokens, max_cache_bits);
    let chain = box_chain.as_ref().unwrap_or(chain);
    let cache_bits = references.cache_bits;
    let reparsed = optimal_parse(pixels, width, cache_bits, chain, &references.tokens);
    let cost = |tokens: &[Token]| Histogram::from_tokens(tokens, cache_bits).estimate_bits();
    if cost(&reparsed) < cost(&references.tokens) {
        References { tokens: reparsed, cache_bits }
    } else {
        references
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_codes_match_the_decoder() {
        for (value, expected) in [(1, (0, 0, 0)), (4, (3, 0, 0)), (5, (4, 1, 0)), (6, (4, 1, 1))] {
            assert_eq!(prefix_encode(value), expected);
        }
    }

    #[test]
    fn distance_codes_name_nearby_pixels() {
        assert_eq!(distance_code(10, 10), 1);
        assert_eq!(distance_code(10, 1), 2);
        assert_eq!(distance_code(10, 11), 3);
        assert_eq!(distance_code(10, 9), 4);
        assert_eq!(distance_code(100, 1000), 1120);
    }
}
