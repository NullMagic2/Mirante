//! Module: mirante_format_webp::lossless
//! Purpose: Decodes VP8L lossless bitstreams into ARGB pixels.
//! Created: 2026-12-07
//! Architecture: The stream is read in one pass: transforms (each may carry its own
//! entropy-coded sub-image), the colour cache size, the prefix codes (optionally
//! selected per tile by an entropy image), then the LZ77-coded pixels. The
//! transforms are undone afterwards in reverse order over the whole image. The
//! headerless entry point serves the ALPH chunk; ported from libwebp (BSD-3-Clause).

mod bit_reader;
mod huffman;
mod transform;

use bit_reader::BitReader;
use huffman::HuffmanTable;
use mirante_core::DecodeError;
use transform::{Transform, add_pixels, subsample_size};

const SIGNATURE: u32 = 0x2f;
const HEADER_BYTES: usize = 5;
const SIZE_BITS: u32 = 14;
const VERSION_BITS: u32 = 3;

const NUM_LITERAL_CODES: usize = 256;
const NUM_LENGTH_CODES: usize = 24;
const NUM_DISTANCE_CODES: usize = 40;
const MAX_CACHE_BITS: u32 = 11;
const MIN_TRANSFORM_BITS: u32 = 2;
const TRANSFORM_BITS_BITS: u32 = 3;
const MIN_HUFFMAN_BITS: u32 = 2;
const HUFFMAN_BITS_BITS: u32 = 3;
const DEFAULT_CODE_LENGTH: u8 = 8;
const NUM_CODE_LENGTH_CODES: usize = 19;
const COLOR_CACHE_HASH_MUL: u32 = 0x1e35_a7bd;

const PREDICTOR_TRANSFORM: u32 = 0;
const CROSS_COLOR_TRANSFORM: u32 = 1;
const SUBTRACT_GREEN_TRANSFORM: u32 = 2;
const COLOR_INDEXING_TRANSFORM: u32 = 3;

/// Code length code lengths are stored in this symbol order.
static CODE_LENGTH_ORDER: [usize; NUM_CODE_LENGTH_CODES] =
    [17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

/// The first 120 distance codes name nearby pixels: high nibble is the row offset,
/// low nibble is 8 minus the column offset.
static CODE_TO_PLANE: [u8; 120] = [
    0x18, 0x07, 0x17, 0x19, 0x28, 0x06, 0x27, 0x29, 0x16, 0x1a, 0x26, 0x2a, 0x38, 0x05, 0x37, 0x39,
    0x15, 0x1b, 0x36, 0x3a, 0x25, 0x2b, 0x48, 0x04, 0x47, 0x49, 0x14, 0x1c, 0x35, 0x3b, 0x46, 0x4a,
    0x24, 0x2c, 0x58, 0x45, 0x4b, 0x34, 0x3c, 0x03, 0x57, 0x59, 0x13, 0x1d, 0x56, 0x5a, 0x23, 0x2d,
    0x44, 0x4c, 0x55, 0x5b, 0x33, 0x3d, 0x68, 0x02, 0x67, 0x69, 0x12, 0x1e, 0x66, 0x6a, 0x22, 0x2e,
    0x54, 0x5c, 0x43, 0x4d, 0x65, 0x6b, 0x32, 0x3e, 0x78, 0x01, 0x77, 0x79, 0x53, 0x5d, 0x11, 0x1f,
    0x64, 0x6c, 0x42, 0x4e, 0x76, 0x7a, 0x21, 0x2f, 0x75, 0x7b, 0x31, 0x3f, 0x63, 0x6d, 0x52, 0x5e,
    0x00, 0x74, 0x7c, 0x41, 0x4f, 0x10, 0x20, 0x62, 0x6e, 0x30, 0x73, 0x7d, 0x51, 0x5f, 0x40, 0x72,
    0x7e, 0x61, 0x6f, 0x50, 0x71, 0x7f, 0x60, 0x70,
];

/// A decoded image; pixels are 0xAARRGGBB, row-major.
pub struct Argb {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
}

/// Decodes a VP8L chunk payload, starting with its signature byte.
pub fn decode_lossless(data: &[u8]) -> Result<Argb, DecodeError> {
    if data.len() < HEADER_BYTES || u32::from(data[0]) != SIGNATURE || data[4] >> 5 != 0 {
        return Err(corrupt("not a VP8L bitstream"));
    }
    let mut reader = BitReader::new(data);
    reader.read(8);
    let width = reader.read(SIZE_BITS) as usize + 1;
    let height = reader.read(SIZE_BITS) as usize + 1;
    let _alpha_hint = reader.read(1);
    if reader.read(VERSION_BITS) != 0 {
        return Err(corrupt("unknown VP8L version"));
    }
    let pixels = decode_main_image(&mut reader, width, height, false)?;
    Ok(Argb { width, height, pixels })
}

/// Decodes a VP8L bitstream without the signature and size header, as stored in an
/// ALPH chunk, for an image of the given size.
pub fn decode_image_stream(
    data: &[u8],
    width: usize,
    height: usize,
) -> Result<Vec<u32>, DecodeError> {
    let mut reader = BitReader::new(data);
    decode_main_image(&mut reader, width, height, true)
}

fn corrupt(reason: &str) -> DecodeError {
    DecodeError::corrupt(format!("WebP: {reason}"))
}

fn decode_main_image(
    reader: &mut BitReader,
    width: usize,
    height: usize,
    is_alpha: bool,
) -> Result<Vec<u32>, DecodeError> {
    let to_u32 = |size: usize| u32::try_from(size).unwrap_or(u32::MAX);
    DecodeError::check_size(to_u32(width), to_u32(height))?;

    let mut transforms: Vec<Transform> = Vec::new();
    let mut seen = 0u32;
    let mut coded_width = width;
    while reader.read_flag() {
        let kind = reader.read(2);
        if seen & (1 << kind) != 0 {
            return Err(corrupt("repeated VP8L transform"));
        }
        seen |= 1 << kind;
        transforms.push(read_transform(reader, kind, &mut coded_width, height)?);
    }

    // libwebp decodes this case byte per pixel, which lets the last symbol run
    // past the end of the data; accept the same streams.
    let palette_only =
        is_alpha && matches!(transforms.as_slice(), [Transform::ColorIndexing { .. }]);
    let mut pixels = read_coded_image(reader, coded_width, height, true, palette_only)?;
    for transform in transforms.iter().rev() {
        pixels = transform.apply_inverse(pixels, height);
    }
    Ok(pixels)
}

fn read_transform(
    reader: &mut BitReader,
    kind: u32,
    width: &mut usize,
    height: usize,
) -> Result<Transform, DecodeError> {
    let read_tile_image = |reader: &mut BitReader| {
        let bits = MIN_TRANSFORM_BITS + reader.read(TRANSFORM_BITS_BITS);
        let tiles_wide = subsample_size(*width, bits);
        let tiles_high = subsample_size(height, bits);
        read_coded_image(reader, tiles_wide, tiles_high, false, false).map(|data| (bits, data))
    };
    Ok(match kind {
        PREDICTOR_TRANSFORM => {
            let (bits, modes) = read_tile_image(reader)?;
            Transform::Predictor { bits, width: *width, modes }
        }
        CROSS_COLOR_TRANSFORM => {
            let (bits, multipliers) = read_tile_image(reader)?;
            Transform::CrossColor { bits, width: *width, multipliers }
        }
        SUBTRACT_GREEN_TRANSFORM => Transform::SubtractGreen,
        COLOR_INDEXING_TRANSFORM => {
            let num_colors = reader.read(8) as usize + 1;
            let bits = match num_colors {
                0..=2 => 3,
                3..=4 => 2,
                5..=16 => 1,
                _ => 0,
            };
            let colors = read_coded_image(reader, num_colors, 1, false, false)?;
            let transform = Transform::ColorIndexing {
                bits,
                width: *width,
                palette: expand_palette(&colors, bits),
            };
            *width = subsample_size(*width, bits);
            transform
        }
        _ => unreachable!("transform kinds are two bits"),
    })
}

/// Undoes the palette's delta coding and pads it to every value a bundled index
/// can take, so corrupt indices still map to a colour (transparent black).
fn expand_palette(colors: &[u32], bits: u32) -> Vec<u32> {
    let mut palette = vec![0; 1 << (8 >> bits)];
    let mut previous = 0;
    for (slot, &delta) in palette.iter_mut().zip(colors) {
        previous = add_pixels(delta, previous);
        *slot = previous;
    }
    palette
}

/// The five prefix codes used together for one region of the image.
struct HuffmanGroup {
    green: HuffmanTable,
    red: HuffmanTable,
    blue: HuffmanTable,
    alpha: HuffmanTable,
    distance: HuffmanTable,
}

/// Which group codes each tile of the image.
struct EntropyImage {
    bits: u32,
    tiles_wide: usize,
    groups: Vec<u32>,
}

struct Coding {
    groups: Vec<HuffmanGroup>,
    entropy_image: Option<EntropyImage>,
    cache_bits: u32,
}

impl Coding {
    fn group_at(&self, x: usize, y: usize) -> &HuffmanGroup {
        let index = match &self.entropy_image {
            None => 0,
            Some(image) => image.groups[(y >> image.bits) * image.tiles_wide + (x >> image.bits)],
        };
        &self.groups[index as usize]
    }

    /// True when only green symbols carry information and no colour cache is
    /// used, the case libwebp decodes byte per pixel.
    fn is_green_only(&self) -> bool {
        self.cache_bits == 0
            && self.groups.iter().all(|group| {
                group.red.is_single_symbol()
                    && group.blue.is_single_symbol()
                    && group.alpha.is_single_symbol()
            })
    }
}

/// Reads an entropy-coded image: the main image (which may select codes per tile)
/// or a sub-image holding transform data, the palette or the entropy image.
fn read_coded_image(
    reader: &mut BitReader,
    width: usize,
    height: usize,
    is_main: bool,
    palette_only_alpha: bool,
) -> Result<Vec<u32>, DecodeError> {
    let cache_bits = if reader.read_flag() {
        let bits = reader.read(4);
        if !(1..=MAX_CACHE_BITS).contains(&bits) {
            return Err(corrupt("bad colour cache size"));
        }
        bits
    } else {
        0
    };
    let coding = read_coding(reader, width, height, cache_bits, is_main)?;
    let allow_final_overrun = palette_only_alpha && coding.is_green_only();
    let mut pixels = vec![0u32; width * height];
    decode_pixels(reader, &coding, width, &mut pixels)?;
    if reader.is_overrun() && !allow_final_overrun {
        return Err(corrupt("truncated VP8L data"));
    }
    Ok(pixels)
}

fn read_coding(
    reader: &mut BitReader,
    width: usize,
    height: usize,
    cache_bits: u32,
    allow_entropy_image: bool,
) -> Result<Coding, DecodeError> {
    let mut entropy_image = None;
    // Group numbers are dense indices into the groups actually used; groups the
    // entropy image never references are still read and validated, then dropped.
    let mut used = vec![true];
    if allow_entropy_image && reader.read_flag() {
        let bits = MIN_HUFFMAN_BITS + reader.read(HUFFMAN_BITS_BITS);
        let tiles_wide = subsample_size(width, bits);
        let tiles_high = subsample_size(height, bits);
        let mut groups = read_coded_image(reader, tiles_wide, tiles_high, false, false)?;
        groups.iter_mut().for_each(|pixel| *pixel = (*pixel >> 8) & 0xffff);
        let count = groups.iter().max().map_or(1, |&max| max as usize + 1);
        used = vec![false; count];
        groups.iter().for_each(|&group| used[group as usize] = true);
        let mut dense = vec![0u32; count];
        let mut next = 0;
        for (slot, &is_used) in dense.iter_mut().zip(&used) {
            *slot = next;
            next += u32::from(is_used);
        }
        groups.iter_mut().for_each(|group| *group = dense[*group as usize]);
        entropy_image = Some(EntropyImage { bits, tiles_wide, groups });
    }
    if reader.is_overrun() {
        return Err(corrupt("truncated VP8L data"));
    }

    let cache_size = if cache_bits > 0 { 1usize << cache_bits } else { 0 };
    let mut groups = Vec::new();
    for &is_used in &used {
        let group = HuffmanGroup {
            green: read_huffman_code(reader, NUM_LITERAL_CODES + NUM_LENGTH_CODES + cache_size)?,
            red: read_huffman_code(reader, NUM_LITERAL_CODES)?,
            blue: read_huffman_code(reader, NUM_LITERAL_CODES)?,
            alpha: read_huffman_code(reader, NUM_LITERAL_CODES)?,
            distance: read_huffman_code(reader, NUM_DISTANCE_CODES)?,
        };
        if is_used {
            groups.push(group);
        }
    }
    Ok(Coding { groups, entropy_image, cache_bits })
}

fn read_huffman_code(
    reader: &mut BitReader,
    alphabet_size: usize,
) -> Result<HuffmanTable, DecodeError> {
    let mut lengths = vec![0u8; alphabet_size];
    if reader.read_flag() {
        // Simple code: one or two symbols given directly. Symbols outside the
        // alphabet are ignored, as libwebp does.
        let two_symbols = reader.read_flag();
        let first_bits = if reader.read_flag() { 8 } else { 1 };
        let mut symbols = vec![reader.read(first_bits) as usize];
        if two_symbols {
            symbols.push(reader.read(8) as usize);
        }
        for symbol in symbols {
            if let Some(length) = lengths.get_mut(symbol) {
                *length = 1;
            }
        }
    } else {
        let mut code_length_lengths = [0u8; NUM_CODE_LENGTH_CODES];
        let count = reader.read(4) as usize + 4;
        for &symbol in &CODE_LENGTH_ORDER[..count] {
            code_length_lengths[symbol] = reader.read(3) as u8;
        }
        read_code_lengths(reader, &code_length_lengths, &mut lengths)?;
    }
    if reader.is_overrun() {
        return Err(corrupt("truncated VP8L data"));
    }
    HuffmanTable::build(&lengths).ok_or_else(|| corrupt("bad prefix code"))
}

fn read_code_lengths(
    reader: &mut BitReader,
    code_length_lengths: &[u8; NUM_CODE_LENGTH_CODES],
    lengths: &mut [u8],
) -> Result<(), DecodeError> {
    let table =
        HuffmanTable::build(code_length_lengths).ok_or_else(|| corrupt("bad code length code"))?;
    let num_symbols = lengths.len();
    let mut remaining = if reader.read_flag() {
        let bits = 2 + 2 * reader.read(3);
        let max_symbol = 2 + reader.read(bits) as usize;
        if max_symbol > num_symbols {
            return Err(corrupt("bad code length count"));
        }
        max_symbol
    } else {
        num_symbols
    };

    let mut symbol = 0;
    let mut previous = DEFAULT_CODE_LENGTH;
    while symbol < num_symbols && remaining > 0 {
        remaining -= 1;
        let code = table.read_symbol(reader);
        if code < 16 {
            lengths[symbol] = code as u8;
            symbol += 1;
            if code != 0 {
                previous = code as u8;
            }
            continue;
        }
        let (extra_bits, offset, value) = match code {
            16 => (2, 3, previous),
            17 => (3, 3, 0),
            _ => (7, 11, 0),
        };
        let repeat = reader.read(extra_bits) as usize + offset;
        let run =
            lengths.get_mut(symbol..symbol + repeat).ok_or_else(|| corrupt("bad code lengths"))?;
        run.fill(value);
        symbol += repeat;
    }
    Ok(())
}

/// Decodes the value of a length or distance prefix symbol.
fn prefix_value(symbol: u16, reader: &mut BitReader) -> usize {
    let symbol = u32::from(symbol);
    if symbol < 4 {
        return symbol as usize + 1;
    }
    let extra_bits = (symbol - 2) >> 1;
    let offset = (2 + (symbol & 1)) << extra_bits;
    (offset + reader.read(extra_bits)) as usize + 1
}

fn plane_code_to_distance(width: usize, code: usize) -> usize {
    match code.checked_sub(1).and_then(|index| CODE_TO_PLANE.get(index)) {
        Some(&plane) => {
            let rows = usize::from(plane >> 4);
            let columns = 8 - isize::from(plane & 0xf);
            // Very narrow images can yield a distance below one.
            rows.saturating_mul(width).saturating_add_signed(columns).max(1)
        }
        None => code - CODE_TO_PLANE.len(),
    }
}

struct ColorCache {
    colors: Vec<u32>,
    shift: u32,
}

impl ColorCache {
    fn new(bits: u32) -> Self {
        Self { colors: vec![0; 1 << bits], shift: 32 - bits }
    }

    fn insert(&mut self, argb: u32) {
        let key = argb.wrapping_mul(COLOR_CACHE_HASH_MUL) >> self.shift;
        self.colors[key as usize] = argb;
    }
}

fn decode_pixels(
    reader: &mut BitReader,
    coding: &Coding,
    width: usize,
    pixels: &mut [u32],
) -> Result<(), DecodeError> {
    let total = pixels.len();
    let mut cache = (coding.cache_bits > 0).then(|| ColorCache::new(coding.cache_bits));
    let tile_mask = coding.entropy_image.as_ref().map_or(usize::MAX, |image| (1 << image.bits) - 1);
    let length_limit = NUM_LITERAL_CODES + NUM_LENGTH_CODES;
    let (mut pos, mut x, mut y) = (0usize, 0usize, 0usize);
    // The cache is fed lazily, before each lookup and at row ends, like libwebp.
    let mut cached = 0usize;
    let mut group = coding.group_at(0, 0);

    while pos < total {
        if x & tile_mask == 0 {
            group = coding.group_at(x, y);
        }
        let code = usize::from(group.green.read_symbol(reader));
        if code < NUM_LITERAL_CODES || code >= length_limit {
            if code < NUM_LITERAL_CODES {
                let red = u32::from(group.red.read_symbol(reader));
                let blue = u32::from(group.blue.read_symbol(reader));
                let alpha = u32::from(group.alpha.read_symbol(reader));
                pixels[pos] = (alpha << 24) | (red << 16) | ((code as u32) << 8) | blue;
            } else {
                let cache = cache.as_mut().ok_or_else(|| corrupt("bad colour cache code"))?;
                for &pixel in &pixels[cached..pos] {
                    cache.insert(pixel);
                }
                cached = pos;
                let key = code - length_limit;
                pixels[pos] =
                    *cache.colors.get(key).ok_or_else(|| corrupt("bad colour cache code"))?;
            }
            pos += 1;
            x += 1;
            if x == width {
                x = 0;
                y += 1;
                if let Some(cache) = cache.as_mut() {
                    for &pixel in &pixels[cached..pos] {
                        cache.insert(pixel);
                    }
                    cached = pos;
                }
            }
        } else {
            let length = prefix_value((code - NUM_LITERAL_CODES) as u16, reader);
            let distance_symbol = group.distance.read_symbol(reader);
            let distance = plane_code_to_distance(width, prefix_value(distance_symbol, reader));
            if distance > pos || length > total - pos {
                return Err(corrupt("bad VP8L backward reference"));
            }
            copy_back(pixels, pos, distance, length);
            pos += length;
            x += length;
            y += x / width;
            x %= width;
            if pos < total && x & tile_mask != 0 {
                group = coding.group_at(x, y);
            }
            if let Some(cache) = cache.as_mut() {
                for &pixel in &pixels[cached..pos] {
                    cache.insert(pixel);
                }
                cached = pos;
            }
        }
        if reader.is_overrun() && pos < total {
            return Err(corrupt("truncated VP8L data"));
        }
    }
    Ok(())
}

/// Copies `length` pixels from `distance` back; overlapping copies repeat the
/// pattern, as LZ77 requires.
fn copy_back(pixels: &mut [u32], pos: usize, distance: usize, length: usize) {
    if distance >= length {
        pixels.copy_within(pos - distance..pos - distance + length, pos);
    } else {
        for i in pos..pos + length {
            pixels[i] = pixels[i - distance];
        }
    }
}

#[cfg(test)]
mod tests;
