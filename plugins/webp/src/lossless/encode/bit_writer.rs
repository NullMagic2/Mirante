//! Module: mirante_format_webp::lossless::encode::bit_writer
//! Purpose: Writes the least-significant-bit-first bit stream of VP8L.
//! Created: 2026-12-07
//! Architecture: A 64-bit accumulator flushed to bytes whenever it holds 32 bits;
//! the mirror of bit_reader.rs.

#[derive(Default, Clone)]
pub struct BitWriter {
    bytes: Vec<u8>,
    accumulator: u64,
    used: u32,
}

impl BitWriter {
    /// Appends the low `count` bits of `value` (at most 32).
    pub fn put(&mut self, value: u32, count: u32) {
        debug_assert!(count <= 32 && (count == 32 || value >> count == 0));
        self.accumulator |= u64::from(value) << self.used;
        self.used += count;
        if self.used >= 32 {
            self.bytes.extend_from_slice(&(self.accumulator as u32).to_le_bytes());
            self.accumulator >>= 32;
            self.used -= 32;
        }
    }

    pub fn put_flag(&mut self, flag: bool) {
        self.put(u32::from(flag), 1);
    }

    /// Bytes the stream would take if finished now.
    pub fn byte_len(&self) -> usize {
        self.bytes.len() + self.used.div_ceil(8) as usize
    }

    /// Appends everything `other` holds.
    pub fn append(&mut self, other: &BitWriter) {
        for &byte in &other.bytes {
            self.put(u32::from(byte), 8);
        }
        let mut accumulator = other.accumulator;
        let mut left = other.used;
        while left > 0 {
            let count = left.min(16);
            self.put((accumulator & ((1 << count) - 1)) as u32, count);
            accumulator >>= count;
            left -= count;
        }
    }

    /// Pads the last byte with zero bits and returns the stream.
    pub fn finish(mut self) -> Vec<u8> {
        let tail = self.accumulator.to_le_bytes();
        self.bytes.extend_from_slice(&tail[..self.used.div_ceil(8) as usize]);
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lossless::bit_reader::BitReader;

    #[test]
    fn round_trips_through_the_reader() {
        let mut writer = BitWriter::default();
        let values: Vec<(u32, u32)> =
            (0..200u32).map(|i| (i * 7919 % (1 << (i % 24)), i % 24)).collect();
        for &(value, count) in &values {
            writer.put(value, count);
        }
        let mut copy = BitWriter::default();
        copy.put(1, 1);
        copy.append(&writer);
        let data = copy.finish();
        let mut reader = BitReader::new(&data);
        assert_eq!(reader.read(1), 1);
        for &(value, count) in &values {
            assert_eq!(reader.read(count), value);
        }
        assert!(!reader.is_overrun());
    }
}
