//! Module: mirante_format_webp::lossless::huffman
//! Purpose: Builds and reads the canonical prefix codes of VP8L.
//! Created: 2026-12-07
//! Architecture: Two-level lookup tables as in libwebp's huffman_utils: a root table
//! indexed by the next bits, with second-level tables appended for longer codes.
//! The root is only as wide as the longest code (at most 8 bits), so the many
//! one-symbol codes of a large entropy image stay small; ported from libwebp
//! (BSD-3-Clause).

use super::bit_reader::BitReader;

pub const MAX_CODE_LENGTH: usize = 15;
const MAX_ROOT_BITS: u32 = 8;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Entry {
    /// Code length for a leaf; for a root entry pointing at a second-level table,
    /// root bits plus that table's bits.
    bits: u8,
    /// The symbol for a leaf, or the offset to the second-level table.
    value: u16,
}

#[derive(Debug)]
pub struct HuffmanTable {
    root_bits: u32,
    entries: Vec<Entry>,
}

impl HuffmanTable {
    /// Builds the table for `code_lengths` (indexed by symbol), or returns `None`
    /// when the lengths do not form a complete prefix code. A single used symbol is
    /// a zero-bit code, as the format allows.
    pub fn build(code_lengths: &[u8]) -> Option<Self> {
        let mut count = [0u32; MAX_CODE_LENGTH + 1];
        for &length in code_lengths {
            *count.get_mut(usize::from(length))? += 1;
        }
        let used = code_lengths.len() as u32 - count[0];
        if used == 0 {
            return None;
        }
        if (1..=MAX_CODE_LENGTH).any(|length| count[length] > 1 << length) {
            return None;
        }

        let sorted = sort_symbols(code_lengths, &count);
        if used == 1 {
            return Some(Self { root_bits: 0, entries: vec![Entry { bits: 0, value: sorted[0] }] });
        }
        let longest = (1..=MAX_CODE_LENGTH).rev().find(|&length| count[length] > 0).unwrap_or(1);
        let root_bits = (longest as u32).min(MAX_ROOT_BITS);
        fill_tables(root_bits, count, &sorted).map(|entries| Self { root_bits, entries })
    }

    /// Decodes one symbol.
    pub fn read_symbol(&self, reader: &mut BitReader) -> u16 {
        let bits = reader.peek();
        let root_index = (bits & ((1 << self.root_bits) - 1)) as usize;
        let entry = self.entries[root_index];
        if u32::from(entry.bits) <= self.root_bits {
            reader.skip(u32::from(entry.bits));
            return entry.value;
        }
        reader.skip(self.root_bits);
        let sub_bits = u32::from(entry.bits) - self.root_bits;
        let sub_index = (reader.peek() & ((1 << sub_bits) - 1)) as usize;
        let leaf = self.entries[root_index + usize::from(entry.value) + sub_index];
        reader.skip(u32::from(leaf.bits));
        leaf.value
    }

    /// True when the code has a single symbol, so reading it consumes no bits.
    pub fn is_single_symbol(&self) -> bool {
        self.root_bits == 0
    }
}

/// Lists used symbols ordered by code length, then by symbol.
fn sort_symbols(code_lengths: &[u8], count: &[u32; MAX_CODE_LENGTH + 1]) -> Vec<u16> {
    let mut offset = [0usize; MAX_CODE_LENGTH + 1];
    for length in 1..MAX_CODE_LENGTH {
        offset[length + 1] = offset[length] + count[length] as usize;
    }
    let used = offset[MAX_CODE_LENGTH] + count[MAX_CODE_LENGTH] as usize;
    let mut sorted = vec![0u16; used];
    for (symbol, &length) in code_lengths.iter().enumerate() {
        if length > 0 {
            let slot = &mut offset[usize::from(length)];
            sorted[*slot] = symbol as u16;
            *slot += 1;
        }
    }
    sorted
}

/// Returns the bit-reversed increment of the `length`-bit reversed code `key`.
fn next_key(key: u32, length: u32) -> u32 {
    let mut step = 1 << (length - 1);
    while key & step != 0 {
        step >>= 1;
    }
    if step == 0 { key } else { (key & (step - 1)) + step }
}

/// Stores `entry` at `start` and every `step`-th slot after it, within a table of
/// `size` entries (`start` lies within the first `step` slots).
fn replicate(entries: &mut [Entry], start: usize, step: usize, size: usize, entry: Entry) {
    for slot in entries[start..].iter_mut().step_by(step).take(size / step) {
        *slot = entry;
    }
}

/// Width of the second-level table starting with a code of `length` bits, given
/// the lengths still to place in `count`.
fn second_level_bits(count: &[u32; MAX_CODE_LENGTH + 1], mut length: usize, root_bits: u32) -> u32 {
    let mut left = 1i64 << (length as u32 - root_bits);
    while length < MAX_CODE_LENGTH {
        left -= i64::from(count[length]);
        if left <= 0 {
            break;
        }
        length += 1;
        left <<= 1;
    }
    length as u32 - root_bits
}

fn fill_tables(
    root_bits: u32,
    mut count: [u32; MAX_CODE_LENGTH + 1],
    sorted: &[u16],
) -> Option<Vec<Entry>> {
    let root_size = 1usize << root_bits;
    let mut entries = vec![Entry::default(); root_size];
    let mut symbols = sorted.iter().copied();
    let mut key = 0u32;
    // Counting open branches per level rejects over-subscribed codes as soon as
    // they appear; the final node count rejects incomplete ones.
    let mut open = 1i64;
    let mut nodes = 1i64;

    for (length, &codes) in count.iter().enumerate().skip(1).take(root_bits as usize) {
        open = (open << 1) - i64::from(codes);
        nodes += open + i64::from(codes);
        if open < 0 {
            return None;
        }
        for _ in 0..codes {
            let entry = Entry { bits: length as u8, value: symbols.next()? };
            replicate(&mut entries, key as usize, 1 << length, root_size, entry);
            key = next_key(key, length as u32);
        }
    }

    let root_mask = root_size as u32 - 1;
    let mut low = u32::MAX;
    let mut table_start = 0usize;
    let mut table_size = root_size;
    for length in root_bits as usize + 1..=MAX_CODE_LENGTH {
        open = (open << 1) - i64::from(count[length]);
        nodes += open + i64::from(count[length]);
        if open < 0 {
            return None;
        }
        while count[length] > 0 {
            if key & root_mask != low {
                table_start += table_size;
                let table_bits = second_level_bits(&count, length, root_bits);
                table_size = 1 << table_bits;
                low = key & root_mask;
                entries.resize(table_start + table_size, Entry::default());
                entries[low as usize] = Entry {
                    bits: (table_bits + root_bits) as u8,
                    value: u16::try_from(table_start - low as usize).ok()?,
                };
            }
            let entry = Entry { bits: (length as u32 - root_bits) as u8, value: symbols.next()? };
            let step = 1 << (length as u32 - root_bits);
            replicate(
                &mut entries,
                table_start + (key >> root_bits) as usize,
                step,
                table_size,
                entry,
            );
            key = next_key(key, length as u32);
            count[length] -= 1;
        }
    }

    (nodes == 2 * sorted.len() as i64 - 1).then_some(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(table: &HuffmanTable, data: &[u8], symbols: usize) -> Vec<u16> {
        let mut reader = BitReader::new(data);
        (0..symbols).map(|_| table.read_symbol(&mut reader)).collect()
    }

    #[test]
    fn rejects_empty_incomplete_and_oversubscribed_codes() {
        assert!(HuffmanTable::build(&[0, 0, 0]).is_none());
        assert!(HuffmanTable::build(&[1, 2, 0]).is_none());
        assert!(HuffmanTable::build(&[1, 1, 1]).is_none());
        assert!(HuffmanTable::build(&[2, 2, 2, 2, 2]).is_none());
    }

    #[test]
    fn single_symbol_reads_no_bits() {
        let table = HuffmanTable::build(&[0, 0, 7, 0]).unwrap();
        assert!(table.is_single_symbol());
        let mut reader = BitReader::new(&[0xff]);
        assert_eq!(table.read_symbol(&mut reader), 2);
        assert_eq!(reader.read(8), 0xff);
    }

    #[test]
    fn decodes_canonical_codes() {
        // Lengths 1, 2, 3, 3: codes 0, 10, 110, 111 (MSB first), read reversed.
        let table = HuffmanTable::build(&[1, 2, 3, 3]).unwrap();
        // Symbols 0,1,2,3,0 -> bits 0 | 01 | 011 | 111 | 0 (LSB first in stream).
        let bits: u32 = (0b01 << 1) | (0b011 << 3) | (0b111 << 6);
        let data = bits.to_le_bytes();
        assert_eq!(decode_all(&table, &data, 5), [0, 1, 2, 3, 0]);
    }

    #[test]
    fn decodes_codes_longer_than_the_root_table() {
        // A complete code with lengths 1..=14 plus a second 15-bit code.
        let mut lengths: Vec<u8> = (1..=15).collect();
        lengths.push(15);
        let table = HuffmanTable::build(&lengths).unwrap();
        assert!(table.root_bits == MAX_ROOT_BITS);
        // Canonical code of symbol k (< 15) is k ones then a zero; the last two
        // are fifteen bits: fourteen ones then 0 or 1.
        let mut stream = Vec::new();
        let mut expected = Vec::new();
        for symbol in (0..16u16).rev() {
            let (length, code): (u32, u32) = match symbol {
                15 => (15, 0x7fff),
                14 => (15, 0x7ffe),
                k => (u32::from(k) + 1, ((1 << k) - 1) << 1),
            };
            for i in (0..length).rev() {
                stream.push((code >> i) & 1);
            }
            expected.push(symbol);
        }
        let mut data = vec![0u8; stream.len().div_ceil(8)];
        for (i, bit) in stream.iter().enumerate() {
            data[i / 8] |= (*bit as u8) << (i % 8);
        }
        assert_eq!(decode_all(&table, &data, 16), expected);
    }
}
