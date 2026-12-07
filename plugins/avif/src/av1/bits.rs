//! Module: mirante_format_avif::av1::bits
//! Purpose: The AV1 header bit reader: fixed-width, signed, uvlc, leb128,
//! uniform (ns) and sub-exponential codes.
//! Created: 2026-12-06
//! Architecture: Reads past the end set a sticky error flag and return zeros,
//! as dav1d's GetBits does; parsers check `ok()` at their end.

pub struct BitReader<'a> {
    data: &'a [u8],
    position: usize,
    overrun: bool,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0, overrun: false }
    }

    pub fn ok(&self) -> bool {
        !self.overrun
    }

    /// Bytes consumed, after rounding up to a whole byte.
    pub fn byte_position(&self) -> usize {
        self.position.div_ceil(8)
    }

    pub fn align(&mut self) {
        self.position = self.position.next_multiple_of(8);
    }

    pub fn bit(&mut self) -> bool {
        let Some(byte) = self.data.get(self.position / 8) else {
            self.overrun = true;
            return false;
        };
        let bit = byte >> (7 - self.position % 8) & 1;
        self.position += 1;
        bit == 1
    }

    pub fn flag(&mut self) -> bool {
        self.bit()
    }

    /// Reads `count` bits (at most 32), most significant first.
    pub fn bits(&mut self, count: u32) -> u32 {
        (0..count).fold(0, |value, _| value << 1 | u32::from(self.bit()))
    }

    /// su(1 + count): a two's-complement value of `count + 1` bits.
    pub fn signed(&mut self, count: u32) -> i32 {
        let value = self.bits(count + 1) as i32;
        let sign = 1 << count;
        if value & sign != 0 { value - 2 * sign } else { value }
    }

    pub fn leb128(&mut self) -> u64 {
        let mut value = 0_u64;
        for i in 0..8 {
            let byte = self.bits(8);
            value |= u64::from(byte & 0x7F) << (7 * i);
            if byte & 0x80 == 0 {
                return value;
            }
        }
        self.overrun = true;
        value
    }

    pub fn uvlc(&mut self) -> u32 {
        let mut leading = 0;
        while !self.bit() {
            leading += 1;
            if leading >= 32 || self.overrun {
                return u32::MAX;
            }
        }
        ((1_u64 << leading) - 1 + u64::from(self.bits(leading))) as u32
    }

    /// ns(n): a value in 0..n with the shortest code for small n.
    pub fn uniform(&mut self, n: u32) -> u32 {
        if n <= 1 {
            return 0;
        }
        let width = 32 - (n - 1).leading_zeros();
        let m = (1 << width) - n;
        let value = self.bits(width - 1);
        if value < m { value } else { (value << 1) - m + u32::from(self.bit()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_fixed_signed_and_variable_codes() {
        let mut reader = BitReader::new(&[0b1011_0000, 0x81, 0x01]);
        assert_eq!(reader.bits(3), 0b101);
        assert_eq!(reader.signed(3), -8);
        reader.align();
        assert_eq!(reader.leb128(), 129);
        assert!(reader.ok());
        let mut uvlc = BitReader::new(&[0b0010_1000]);
        assert_eq!(uvlc.uvlc(), 4);
    }

    #[test]
    fn uniform_codes_match_the_specification() {
        // n = 5: values 0..=2 take 2 bits, 3 and 4 take 3 bits.
        let mut reader = BitReader::new(&[0b1011_1000]);
        assert_eq!(reader.uniform(5), 2);
        assert_eq!(reader.uniform(5), 4);
    }
}
