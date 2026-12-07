//! Module: mirante_format_webp::lossless::bit_reader
//! Purpose: Reads the least-significant-bit-first bit stream of VP8L.
//! Created: 2026-12-07
//! Architecture: A 64-bit window refilled byte by byte. Reads past the end return
//! zero bits and are remembered, so callers check `is_overrun` at the points where
//! libwebp checks its end-of-stream flag; ported from libwebp (BSD-3-Clause).

/// Bits guaranteed in the window after a refill; covers the longest single read
/// (24 bits) and a two-level Huffman lookup (15 bits).
const MIN_WINDOW_BITS: u32 = 32;

pub struct BitReader<'a> {
    data: &'a [u8],
    next_byte: usize,
    window: u64,
    window_bits: u32,
    consumed: u64,
    /// libwebp preloads 8 bytes and only flags overruns beyond them, so streams
    /// shorter than 8 bytes are treated as zero padded to 8 bytes.
    limit: u64,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        let limit = data.len().max(8) as u64 * 8;
        Self { data, next_byte: 0, window: 0, window_bits: 0, consumed: 0, limit }
    }

    fn refill(&mut self) {
        if let Some(bytes) = self.data.get(self.next_byte..self.next_byte + 8) {
            // Bits of a byte that only partly fits land where the next refill puts
            // the same byte again, so OR-ing them in early is harmless.
            let word = u64::from_le_bytes(bytes.try_into().unwrap_or_default());
            self.window |= word << self.window_bits;
            let whole_bytes = (64 - self.window_bits) / 8;
            self.next_byte += whole_bytes as usize;
            self.window_bits += whole_bytes * 8;
            return;
        }
        while self.window_bits <= 56 {
            let byte = match self.data.get(self.next_byte) {
                Some(&byte) => {
                    self.next_byte += 1;
                    byte
                }
                None => 0,
            };
            self.window |= u64::from(byte) << self.window_bits;
            self.window_bits += 8;
        }
    }

    /// Returns at least 32 upcoming bits without consuming them.
    pub fn peek(&mut self) -> u32 {
        if self.window_bits < MIN_WINDOW_BITS {
            self.refill();
        }
        self.window as u32
    }

    /// Consumes bits previously returned by `peek` (at most 32).
    pub fn skip(&mut self, bits: u32) {
        debug_assert!(bits <= self.window_bits);
        self.window >>= bits;
        self.window_bits -= bits;
        self.consumed += u64::from(bits);
    }

    /// Reads `bits` (at most 24) bits as an unsigned integer.
    pub fn read(&mut self, bits: u32) -> u32 {
        debug_assert!(bits <= 24);
        let value = self.peek() & ((1u32 << bits) - 1);
        self.skip(bits);
        value
    }

    pub fn read_flag(&mut self) -> bool {
        self.read(1) == 1
    }

    /// True once more bits were consumed than the stream holds.
    pub fn is_overrun(&self) -> bool {
        self.consumed > self.limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_least_significant_bits_first() {
        let mut reader = BitReader::new(&[0b1010_1101, 0xff, 0x01]);
        assert_eq!(reader.read(1), 1);
        assert_eq!(reader.read(2), 0b10);
        assert_eq!(reader.read(5), 0b10101);
        assert_eq!(reader.read(9), 0x1ff);
        assert!(!reader.is_overrun());
    }

    #[test]
    fn flags_reads_past_the_end() {
        let data = [0u8; 10];
        let mut reader = BitReader::new(&data);
        for _ in 0..10 {
            assert_eq!(reader.read(8), 0);
        }
        assert!(!reader.is_overrun());
        reader.read(1);
        assert!(reader.is_overrun());
    }

    #[test]
    fn short_streams_count_as_eight_bytes() {
        let mut reader = BitReader::new(&[0xff]);
        assert_eq!(reader.read(8), 0xff);
        assert_eq!(reader.read(24), 0);
        assert_eq!(reader.read(24), 0);
        assert_eq!(reader.read(8), 0);
        assert!(!reader.is_overrun());
        reader.read(1);
        assert!(reader.is_overrun());
    }
}
