//! Module: mirante_format_webp::lossless
//! Purpose: Reads and writes VP8L lossless bitstreams of ARGB pixels.
//! Created: 2026-12-07
//! Architecture: decode.rs reads a stream, encode/ writes one; both share the
//! format constants, the colour cache and the transform arithmetic (transform.rs)
//! defined here. The headerless entry points serve the ALPH chunk; ported from
//! libwebp (BSD-3-Clause).

mod bit_reader;
mod decode;
mod encode;
mod huffman;
mod transform;

pub use decode::{decode_image_stream, decode_lossless};
pub use encode::{encode_image_stream, encode_lossless};

const SIGNATURE: u32 = 0x2f;
const SIGNATURE_BITS: u32 = 8;
const HEADER_BYTES: usize = 5;
const SIZE_BITS: u32 = 14;
const VERSION_BITS: u32 = 3;
const TRANSFORM_KIND_BITS: u32 = 2;
const PALETTE_SIZE_BITS: u32 = 8;
const CACHE_BITS_BITS: u32 = 4;
/// Simple prefix codes hold one or two symbols of eight bits (the first may
/// take one bit instead).
const SIMPLE_SYMBOL_BITS: u32 = 8;
/// The code length code: how many of its lengths are stored (at least four),
/// and three bits per length.
const MIN_CODE_LENGTH_CODES: usize = 4;
const CODE_LENGTH_COUNT_BITS: u32 = 4;
const CODE_LENGTH_CODE_BITS: u32 = 3;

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

/// The colour cache shared by encoder and decoder: recently seen colours, indexed
/// by a multiplicative hash.
struct ColorCache {
    colors: Vec<u32>,
    shift: u32,
}

impl ColorCache {
    fn new(bits: u32) -> Self {
        Self { colors: vec![0; 1 << bits], shift: 32 - bits }
    }

    fn key(&self, argb: u32) -> usize {
        (argb.wrapping_mul(COLOR_CACHE_HASH_MUL) >> self.shift) as usize
    }

    fn insert(&mut self, argb: u32) {
        let key = self.key(argb);
        self.colors[key] = argb;
    }

    /// The key under which `argb` is cached, if it is.
    fn find(&self, argb: u32) -> Option<usize> {
        let key = self.key(argb);
        (self.colors[key] == argb).then_some(key)
    }
}
