//! Module: mirante_format_webp::vp8::encode::bool_encoder
//! Purpose: The boolean entropy coder that writes VP8 partitions.
//! Created: 2026-12-07
//! Architecture: Ported from libwebp's VP8BitWriter (BSD-3-Clause), the
//! mirror of bool_decoder.rs. `range` holds range - 1; bytes of 0xff are held
//! back in `run` until a later carry decides whether they become 0x00.

pub struct BoolEncoder {
    bytes: Vec<u8>,
    range: i32,
    value: i32,
    run: usize,
    bits: i32,
}

impl BoolEncoder {
    pub fn new() -> Self {
        Self { bytes: Vec::new(), range: 255 - 1, value: 0, run: 0, bits: -8 }
    }

    fn flush(&mut self) {
        let shift = 8 + self.bits;
        let out = self.value >> shift;
        self.value -= out << shift;
        self.bits -= 8;
        if out & 0xff == 0xff {
            self.run += 1;
            return;
        }
        let carry = out & 0x100 != 0;
        if carry && let Some(last) = self.bytes.last_mut() {
            *last = last.wrapping_add(1);
        }
        let pending = if carry { 0x00 } else { 0xff };
        self.bytes.extend(std::iter::repeat_n(pending, self.run));
        self.run = 0;
        self.bytes.push(out as u8);
    }

    fn renormalise(&mut self) {
        if self.range < 127 {
            let shift = 7 - (31 - (self.range as u32 + 1).leading_zeros()) as i32;
            self.range = ((self.range + 1) << shift) - 1;
            self.value <<= shift;
            self.bits += shift;
            if self.bits > 0 {
                self.flush();
            }
        }
    }

    /// Writes `bit`, which is 0 with probability `probability` / 256.
    pub fn bit(&mut self, bit: bool, probability: u8) -> bool {
        let split = (self.range * i32::from(probability)) >> 8;
        if bit {
            self.value += split + 1;
            self.range -= split + 1;
        } else {
            self.range = split;
        }
        self.renormalise();
        bit
    }

    /// Writes `bit` at even odds.
    pub fn flag(&mut self, bit: bool) -> bool {
        self.bit(bit, 0x80)
    }

    /// `count` bits of `value`, most significant first.
    pub fn literal(&mut self, value: u32, count: u32) {
        for i in (0..count).rev() {
            self.flag((value >> i) & 1 != 0);
        }
    }

    /// A presence flag, then the magnitude and sign, as `optional_signed` reads.
    pub fn optional_signed(&mut self, value: i32, count: u32) {
        if self.flag(value != 0) {
            self.literal(value.unsigned_abs(), count);
            self.flag(value < 0);
        }
    }

    /// Pads and returns the partition's bytes.
    pub fn finish(mut self) -> Vec<u8> {
        self.literal(0, (9 - self.bits) as u32);
        self.bits = 0;
        self.flush();
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vp8::bool_decoder::BoolDecoder;

    #[test]
    fn decoder_reads_back_what_was_written() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let symbols: Vec<(bool, u8)> =
            (0..5000).map(|_| (next() % 3 == 0, (next() % 255 + 1) as u8)).collect();
        let mut encoder = BoolEncoder::new();
        for &(bit, probability) in &symbols {
            encoder.bit(bit, probability);
        }
        encoder.literal(0x5a, 7);
        encoder.optional_signed(-9, 4);
        let bytes = encoder.finish();

        let mut decoder = BoolDecoder::new(&bytes);
        for &(bit, probability) in &symbols {
            assert_eq!(decoder.bit(probability), bit);
        }
        assert_eq!(decoder.literal(7), 0x5a);
        assert_eq!(decoder.optional_signed(4), -9);
        assert!(!decoder.eof());
    }
}
