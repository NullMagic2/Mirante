//! Module: mirante_format_webp::vp8::bool_decoder
//! Purpose: The boolean entropy decoder every VP8 syntax element is read with.
//! Created: 2026-12-07
//! Architecture: Ported from libwebp's VP8BitReader (BSD-3-Clause). `range`
//! holds range - 1 and `bits` counts the unread bits in `value` minus 8; bytes
//! load one at a time, which ends the stream at the same point as libwebp's
//! bulk loads. Reading past the end yields zeros and sets `eof`.

pub struct BoolDecoder<'a> {
    data: &'a [u8],
    position: usize,
    value: u64,
    range: u32,
    bits: i32,
    eof: bool,
}

impl<'a> BoolDecoder<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        let mut decoder =
            Self { data, position: 0, value: 0, range: 255 - 1, bits: -8, eof: false };
        decoder.load();
        decoder
    }

    /// True once the decoder has needed bytes beyond its data.
    pub fn eof(&self) -> bool {
        self.eof
    }

    fn load(&mut self) {
        while self.bits < 0 {
            if let Some(&byte) = self.data.get(self.position) {
                self.position += 1;
                self.value = (self.value << 8) | u64::from(byte);
                self.bits += 8;
            } else if !self.eof {
                self.value <<= 8;
                self.bits += 8;
                self.eof = true;
            } else {
                self.bits = 0;
            }
        }
    }

    /// One bit that is 0 with probability `probability` / 256.
    pub fn bit(&mut self, probability: u8) -> bool {
        if self.bits < 0 {
            self.load();
        }
        let position = self.bits as u32;
        let mut range = self.range;
        let split = (range * u32::from(probability)) >> 8;
        let value = (self.value >> position) as u32;
        let bit = value > split;
        if bit {
            range -= split;
            self.value -= u64::from(split + 1) << position;
        } else {
            range = split + 1;
        }
        let shift = 7 ^ (31 - range.leading_zeros());
        range <<= shift;
        self.bits -= shift as i32;
        self.range = range - 1;
        bit
    }

    /// An unsigned value of `count` bits, most significant first.
    pub fn literal(&mut self, count: u32) -> u32 {
        (0..count).fold(0, |value, _| (value << 1) | u32::from(self.bit(0x80)))
    }

    /// A magnitude of `count` bits followed by its sign.
    pub fn signed_literal(&mut self, count: u32) -> i32 {
        let value = self.literal(count) as i32;
        if self.bit(0x80) { -value } else { value }
    }

    /// A flag, then the signed value it announces, or 0.
    pub fn optional_signed(&mut self, count: u32) -> i32 {
        if self.bit(0x80) { self.signed_literal(count) } else { 0 }
    }

    /// Gives `magnitude` the sign read at even odds, as VP8GetSigned does.
    pub fn signed(&mut self, magnitude: i32) -> i32 {
        if self.bits < 0 {
            self.load();
        }
        let position = self.bits as u32;
        let split = self.range >> 1;
        let value = (self.value >> position) as u32;
        let mask = (split.wrapping_sub(value) as i32) >> 31;
        self.bits -= 1;
        self.range = self.range.wrapping_add(mask as u32) | 1;
        self.value -= u64::from((split + 1) & mask as u32) << position;
        (magnitude ^ mask) - mask
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_bytes_decode_as_zero_bits() {
        let mut decoder = BoolDecoder::new(&[0; 8]);
        assert_eq!(decoder.literal(16), 0);
        assert!(!decoder.eof());
    }

    #[test]
    fn running_out_of_data_sets_eof() {
        let mut decoder = BoolDecoder::new(&[0x80]);
        decoder.literal(32);
        assert!(decoder.eof());
    }
}
