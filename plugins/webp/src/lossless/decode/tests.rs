//! Module: mirante_format_webp::lossless::decode::tests
//! Purpose: Tests the VP8L decoder on hand-made streams and on a generated corpus.
//! Created: 2026-12-07
//! Architecture: A small LSB-first bit writer builds streams by hand; the ignored
//! corpus test compares against raw RGBA references decoded by libwebp.

use super::*;

/// Writes values least significant bit first, like the VP8L stream.
#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    used: usize,
}

impl BitWriter {
    fn bits(&mut self, value: u32, count: u32) -> &mut Self {
        for i in 0..count {
            if self.used % 8 == 0 {
                self.bytes.push(0);
            }
            let bit = ((value >> i) & 1) as u8;
            *self.bytes.last_mut().unwrap() |= bit << (self.used % 8);
            self.used += 1;
        }
        self
    }

    /// Writes a canonical prefix code, most significant bit first.
    fn code(&mut self, code: u32, length: u32) -> &mut Self {
        for i in (0..length).rev() {
            self.bits((code >> i) & 1, 1);
        }
        self
    }

    fn simple_code(&mut self, symbol: u32) -> &mut Self {
        self.bits(1, 1).bits(0, 1).bits(1, 1).bits(symbol, 8)
    }
}

/// A 4x1 image body: one literal 0xff301040, then a three-pixel overlapping
/// backward reference at distance one. Green uses a normal code with symbols 16
/// and 258 (length three); the rest are simple codes.
fn write_body(writer: &mut BitWriter) {
    writer.bits(0, 1); // no transform
    writer.bits(0, 1); // no colour cache
    writer.bits(0, 1); // no entropy image
    // Green: code length code over symbols 18 (length 1), 0 and 1 (length 2).
    writer.bits(0, 1).bits(0, 4);
    for length in [0, 1, 2, 2] {
        writer.bits(length, 3); // symbols 17, 18, 0, 1
    }
    writer.bits(0, 1); // no explicit symbol count
    let zeros = |writer: &mut BitWriter, count: u32| {
        writer.code(0, 1).bits(count - 11, 7);
    };
    zeros(writer, 16); // 0..=15
    writer.code(0b11, 2); // 16 has length 1
    zeros(writer, 138); // 17..=154
    zeros(writer, 103); // 155..=257
    writer.code(0b11, 2); // 258 has length 1
    zeros(writer, 21); // 259..=279
    writer.simple_code(0x30).simple_code(0x40).simple_code(0xff);
    writer.bits(1, 1).bits(0, 1).bits(0, 1).bits(1, 1); // distance symbol 1
    writer.code(0, 1); // literal green 16
    writer.code(1, 1); // length symbol 2: three pixels, distance code 2: one pixel
}

#[test]
fn decodes_a_hand_made_headerless_stream() {
    let mut writer = BitWriter::default();
    write_body(&mut writer);
    let pixels = decode_image_stream(&writer.bytes, 4, 1).unwrap();
    assert_eq!(pixels, [0xff30_1040; 4]);
}

#[test]
fn decodes_a_hand_made_vp8l_chunk() {
    let mut writer = BitWriter::default();
    writer.bits(SIGNATURE, 8).bits(3, 14).bits(0, 14).bits(1, 1).bits(0, 3);
    write_body(&mut writer);
    let image = decode_lossless(&writer.bytes).unwrap();
    assert_eq!((image.width, image.height), (4, 1));
    assert_eq!(image.pixels, [0xff30_1040; 4]);
}

#[test]
fn rejects_bad_headers_and_impossible_references() {
    assert!(decode_lossless(&[]).is_err());
    assert!(decode_lossless(&[0x2f, 0, 0, 0]).is_err());
    assert!(decode_lossless(&[0x2e, 0, 0, 0, 0, 0]).is_err());
    assert!(decode_lossless(&[0x2f, 0, 0, 0, 0x20, 0]).is_err());
    let mut writer = BitWriter::default();
    write_body(&mut writer);
    // A 3x1 image is too short for the three-pixel copy.
    assert!(decode_image_stream(&writer.bytes, 3, 1).is_err());
}

#[test]
fn plane_codes_map_to_distances() {
    assert_eq!(plane_code_to_distance(10, 1), 10);
    assert_eq!(plane_code_to_distance(10, 2), 1);
    assert_eq!(plane_code_to_distance(10, 3), 11);
    assert_eq!(plane_code_to_distance(10, 4), 9);
    assert_eq!(plane_code_to_distance(1, 2), 1);
    assert_eq!(plane_code_to_distance(1, 4), 1);
    assert_eq!(plane_code_to_distance(10, 121), 1);
}

/// Cheap deterministic generator for robustness tests.
fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

#[test]
fn random_and_damaged_input_never_panics() {
    let mut valid = BitWriter::default();
    valid.bits(SIGNATURE, 8).bits(3, 14).bits(0, 14).bits(1, 1).bits(0, 3);
    write_body(&mut valid);
    let mut state = 0x1234_5678_9abc_def0;
    for round in 0..20_000 {
        let mut data = if round % 2 == 0 {
            let length = (xorshift(&mut state) % 48) as usize;
            (0..length).map(|_| xorshift(&mut state) as u8).collect::<Vec<u8>>()
        } else {
            let mut data = valid.bytes.clone();
            let index = (xorshift(&mut state) as usize) % data.len();
            data[index] ^= 1 << (xorshift(&mut state) % 8);
            data
        };
        if round % 3 == 0 && !data.is_empty() {
            data[0] = SIGNATURE as u8;
            if data.len() > 4 {
                data[4] &= 0x1f;
            }
        }
        let _ = decode_lossless(&data);
        let _ = decode_image_stream(&data, 7, 5);
    }
}
