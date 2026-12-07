//! Module: mirante_format_webp::lossless::encode::prefix_code
//! Purpose: Builds length-limited canonical prefix codes and writes them.
//! Created: 2026-12-07
//! Architecture: Counts are first smoothed so the code lengths run-length encode
//! well, then a Huffman tree is built, raising the smallest counts until no code
//! exceeds the limit. Codes are stored as simple codes (one or two 8-bit symbols)
//! or as run-length coded lengths under a code length code, as read by decode/;
//! ported from libwebp's huffman_encode_utils (BSD-3-Clause).

use super::bit_writer::BitWriter;
use crate::lossless::huffman::MAX_CODE_LENGTH;
use crate::lossless::{
    CODE_LENGTH_CODE_BITS, CODE_LENGTH_COUNT_BITS, CODE_LENGTH_ORDER, DEFAULT_CODE_LENGTH,
    MIN_CODE_LENGTH_CODES, NUM_CODE_LENGTH_CODES, SIMPLE_SYMBOL_BITS,
};

/// Code length codes are themselves limited to seven bits (three-bit lengths).
const MAX_CODE_LENGTH_CODE_LENGTH: u8 = 7;
/// Repeat symbols, the extra bits of each and the runs they cover.
const REPEAT_PREVIOUS: u8 = 16;
const REPEAT_ZERO_SHORT: u8 = 17;
const REPEAT_ZERO_LONG: u8 = 18;
const REPEAT_EXTRA_BITS: [u8; 3] = [2, 3, 7];
const MIN_REPEAT: usize = 3;
const MAX_REPEAT_PREVIOUS: usize = 6;
const MAX_REPEAT_ZERO_SHORT: usize = 10;
const MAX_REPEAT_ZERO_LONG: usize = 138;
/// Trailing zero lengths are cut off only when they cost more than this.
const MIN_TRIMMED_BITS: u32 = 12;
/// The token count, minus two, is stored in pairs of bits counted in three bits.
const MIN_TRIMMED_COUNT: usize = 2;
const BIT_PAIR_COUNT_BITS: u32 = 3;
const SIMPLE_CODE_SYMBOL_LIMIT: usize = 1 << SIMPLE_SYMBOL_BITS;
/// An empty code is written as a simple code with the one-bit symbol 0.
const EMPTY_CODE: u32 = 0b0001;
const EMPTY_CODE_BITS: u32 = 4;

pub struct PrefixCode {
    lengths: Vec<u8>,
    /// Bit-reversed canonical codes, ready to be written least significant first.
    codes: Vec<u16>,
    /// A code with at most one symbol takes no bits per symbol.
    is_trivial: bool,
}

impl PrefixCode {
    pub fn new(histogram: &[u32]) -> Self {
        Self::with_limit(histogram, MAX_CODE_LENGTH as u8)
    }

    fn with_limit(histogram: &[u32], max_length: u8) -> Self {
        let mut counts = histogram.to_vec();
        optimize_for_rle(&mut counts);
        let lengths = code_lengths(&counts, max_length);
        let codes = canonical_codes(&lengths);
        let is_trivial = lengths.iter().filter(|&&length| length != 0).count() <= 1;
        Self { lengths, codes, is_trivial }
    }

    pub fn write_symbol(&self, writer: &mut BitWriter, symbol: usize) {
        if !self.is_trivial {
            writer.put(u32::from(self.codes[symbol]), u32::from(self.lengths[symbol]));
        }
    }

    /// Bits `write_symbol` spends on `symbol`.
    pub fn symbol_bits(&self, symbol: usize) -> u32 {
        if self.is_trivial { 0 } else { u32::from(self.lengths[symbol]) }
    }

    /// Writes the code itself, as decode/ reads it.
    pub fn write(&self, writer: &mut BitWriter) {
        let mut used = self.lengths.iter().enumerate().filter(|(_, length)| **length != 0);
        let first = used.next().map(|(symbol, _)| symbol);
        let second = used.next().map(|(symbol, _)| symbol);
        let more = used.next().is_some();
        match (first, second) {
            // An empty code: a simple one-symbol code for symbol 0.
            (None, _) => writer.put(EMPTY_CODE, EMPTY_CODE_BITS),
            (Some(first), second)
                if !more
                    && first < SIMPLE_CODE_SYMBOL_LIMIT
                    && second.is_none_or(|second| second < SIMPLE_CODE_SYMBOL_LIMIT) =>
            {
                writer.put_flag(true);
                writer.put_flag(second.is_some());
                if first <= 1 {
                    writer.put(0, 1);
                    writer.put(first as u32, 1);
                } else {
                    writer.put(1, 1);
                    writer.put(first as u32, SIMPLE_SYMBOL_BITS);
                }
                if let Some(second) = second {
                    writer.put(second as u32, SIMPLE_SYMBOL_BITS);
                }
            }
            _ => self.write_lengths(writer),
        }
    }

    fn write_lengths(&self, writer: &mut BitWriter) {
        writer.put(0, 1);
        let tokens = length_tokens(&self.lengths);
        let mut histogram = [0u32; NUM_CODE_LENGTH_CODES];
        for token in &tokens {
            histogram[usize::from(token.code)] += 1;
        }
        let length_code = Self::with_limit(&histogram, MAX_CODE_LENGTH_CODE_LENGTH);
        let stored = (MIN_CODE_LENGTH_CODES..=NUM_CODE_LENGTH_CODES)
            .rev()
            .find(|&count| length_code.lengths[CODE_LENGTH_ORDER[count - 1]] != 0)
            .unwrap_or(MIN_CODE_LENGTH_CODES);
        writer.put((stored - MIN_CODE_LENGTH_CODES) as u32, CODE_LENGTH_COUNT_BITS);
        for &symbol in &CODE_LENGTH_ORDER[..stored] {
            writer.put(u32::from(length_code.lengths[symbol]), CODE_LENGTH_CODE_BITS);
        }

        // Trailing zero lengths need not be written when saying how many tokens
        // follow is cheaper.
        let mut trimmed = tokens.len();
        let mut trailing_bits = 0;
        for token in tokens.iter().rev() {
            if !matches!(token.code, 0 | REPEAT_ZERO_SHORT | REPEAT_ZERO_LONG) {
                break;
            }
            trimmed -= 1;
            trailing_bits += length_code.symbol_bits(usize::from(token.code))
                + u32::from(token.extra_bit_count());
        }
        let write_trimmed = trimmed >= MIN_TRIMMED_COUNT && trailing_bits > MIN_TRIMMED_BITS;
        writer.put_flag(write_trimmed);
        let count = if write_trimmed {
            let value = (trimmed - MIN_TRIMMED_COUNT) as u32;
            let pairs = if value == 0 { 1 } else { value.ilog2() / 2 + 1 };
            writer.put(pairs - 1, BIT_PAIR_COUNT_BITS);
            writer.put(value, pairs * 2);
            trimmed
        } else {
            tokens.len()
        };
        for token in &tokens[..count] {
            length_code.write_symbol(writer, usize::from(token.code));
            writer.put(u32::from(token.extra), u32::from(token.extra_bit_count()));
        }
    }
}

/// One symbol of the code length code, with its repeat count bits.
struct LengthToken {
    code: u8,
    extra: u8,
}

impl LengthToken {
    fn extra_bit_count(&self) -> u8 {
        match self.code {
            REPEAT_PREVIOUS..=REPEAT_ZERO_LONG => {
                REPEAT_EXTRA_BITS[usize::from(self.code - REPEAT_PREVIOUS)]
            }
            _ => 0,
        }
    }
}

/// Run-length codes the code lengths with the repeat symbols.
fn length_tokens(lengths: &[u8]) -> Vec<LengthToken> {
    let mut tokens = Vec::new();
    let mut previous = DEFAULT_CODE_LENGTH;
    let mut i = 0;
    while i < lengths.len() {
        let value = lengths[i];
        let mut left = lengths[i..].iter().take_while(|&&length| length == value).count();
        i += left;
        // Repeating the previous length needs that length written once first.
        if value != 0 && value != previous {
            tokens.push(LengthToken { code: value, extra: 0 });
            left -= 1;
        }
        while left > 0 {
            let (code, covered) = match (value, left) {
                (_, 1..MIN_REPEAT) => (value, 1),
                (0, ..=MAX_REPEAT_ZERO_SHORT) => (REPEAT_ZERO_SHORT, left),
                (0, _) => (REPEAT_ZERO_LONG, left.min(MAX_REPEAT_ZERO_LONG)),
                (_, ..=MAX_REPEAT_PREVIOUS) => (REPEAT_PREVIOUS, left),
                _ => (REPEAT_PREVIOUS, MAX_REPEAT_PREVIOUS),
            };
            let extra = match code {
                REPEAT_ZERO_LONG => covered - (MAX_REPEAT_ZERO_SHORT + 1),
                REPEAT_PREVIOUS | REPEAT_ZERO_SHORT => covered - MIN_REPEAT,
                _ => 0,
            };
            tokens.push(LengthToken { code, extra: extra as u8 });
            left -= covered;
        }
        if value != 0 {
            previous = value;
        }
    }
    tokens
}

/// Evens out nearly equal neighbouring counts so the resulting code lengths form
/// longer runs, which the repeat symbols store cheaply.
fn optimize_for_rle(counts: &mut [u32]) {
    let Some(length) = counts.iter().rposition(|&count| count != 0).map(|last| last + 1) else {
        return;
    };
    // Runs that already encode well (5 zeros or 7 equal non-zeros) are kept.
    let mut good_for_rle = vec![false; length];
    let mut symbol = counts[0];
    let mut stride = 0;
    for i in 0..=length {
        if i == length || counts[i] != symbol {
            if (symbol == 0 && stride >= 5) || (symbol != 0 && stride >= 7) {
                good_for_rle[i - stride..i].fill(true);
            }
            stride = 1;
            if i != length {
                symbol = counts[i];
            }
        } else {
            stride += 1;
        }
    }

    let mut stride = 0u32;
    let mut limit = counts[0];
    let mut sum = 0u32;
    for i in 0..=length {
        let breaks = i == length
            || good_for_rle[i]
            || (i != 0 && good_for_rle[i - 1])
            || counts[i].abs_diff(limit) >= 4;
        if breaks {
            if stride >= 4 || (stride >= 3 && sum == 0) {
                let count = if sum == 0 { 0 } else { ((sum + stride / 2) / stride).max(1) };
                counts[i - stride as usize..i].fill(count);
            }
            stride = 0;
            sum = 0;
            limit = if i + 3 < length {
                (counts[i] + counts[i + 1] + counts[i + 2] + counts[i + 3] + 2) / 4
            } else if i < length {
                counts[i]
            } else {
                0
            };
        }
        stride += 1;
        if i != length {
            sum += counts[i];
            if stride >= 4 {
                limit = (sum + stride / 2) / stride;
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Node {
    count: u32,
    /// The symbol of a leaf; internal nodes have none.
    symbol: Option<u16>,
    children: Option<(usize, usize)>,
}

/// Huffman code lengths no longer than `max_length`; a single used symbol gets
/// length one.
fn code_lengths(counts: &[u32], max_length: u8) -> Vec<u8> {
    let mut lengths = vec![0u8; counts.len()];
    let used = counts.iter().filter(|&&count| count != 0).count();
    if used == 0 {
        return lengths;
    }
    let mut count_min = 1u32;
    loop {
        let mut active: Vec<Node> = counts
            .iter()
            .enumerate()
            .filter(|(_, count)| **count != 0)
            .map(|(symbol, &count)| Node {
                count: count.max(count_min),
                symbol: Some(symbol as u16),
                children: None,
            })
            .collect();
        // Largest counts first, ties by symbol, so merging takes from the end.
        active.sort_by(|a, b| b.count.cmp(&a.count).then(a.symbol.cmp(&b.symbol)));
        lengths.fill(0);
        if active.len() == 1 {
            lengths[usize::from(active[0].symbol.unwrap_or_default())] = 1;
            return lengths;
        }
        let mut pool = Vec::with_capacity(2 * active.len());
        while active.len() > 1 {
            let smallest = active.pop().expect("two nodes remain");
            let second = active.pop().expect("two nodes remain");
            pool.push(smallest);
            pool.push(second);
            let count = smallest.count + second.count;
            let at = active.iter().position(|node| node.count <= count).unwrap_or(active.len());
            let children = Some((pool.len() - 1, pool.len() - 2));
            active.insert(at, Node { count, symbol: None, children });
        }
        let mut stack = vec![(active[0], 0u8)];
        let mut deepest = 0;
        while let Some((node, depth)) = stack.pop() {
            match node.children {
                Some((left, right)) => {
                    stack.push((pool[left], depth + 1));
                    stack.push((pool[right], depth + 1));
                }
                None => {
                    lengths[usize::from(node.symbol.unwrap_or_default())] = depth;
                    deepest = deepest.max(depth);
                }
            }
        }
        if deepest <= max_length {
            return lengths;
        }
        count_min *= 2;
    }
}

fn canonical_codes(lengths: &[u8]) -> Vec<u16> {
    let mut count = [0u32; MAX_CODE_LENGTH + 1];
    for &length in lengths {
        count[usize::from(length)] += 1;
    }
    count[0] = 0;
    let mut next = [0u32; MAX_CODE_LENGTH + 1];
    let mut code = 0;
    for length in 1..=MAX_CODE_LENGTH {
        code = (code + count[length - 1]) << 1;
        next[length] = code;
    }
    lengths
        .iter()
        .map(|&length| {
            if length == 0 {
                return 0;
            }
            let code = next[usize::from(length)];
            next[usize::from(length)] += 1;
            (code.reverse_bits() >> (32 - u32::from(length))) as u16
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lossless::bit_reader::BitReader;
    use crate::lossless::huffman::HuffmanTable;

    #[test]
    fn limits_code_lengths() {
        // Fibonacci counts make the unconstrained tree very deep.
        let mut counts = vec![1u32, 1];
        while counts.len() < 30 {
            counts.push(counts[counts.len() - 1] + counts[counts.len() - 2]);
        }
        let lengths = code_lengths(&counts, 15);
        assert!(lengths.iter().all(|&length| (1..=15).contains(&length)));
        let kraft: f64 = lengths.iter().map(|&length| 0.5f64.powi(i32::from(length))).sum();
        assert!((kraft - 1.0).abs() < 1e-9);
    }

    #[test]
    fn written_symbols_decode() {
        let counts: Vec<u32> =
            (0..280u32).map(|i| if i % 3 == 0 { 0 } else { 1 + i % 17 }).collect();
        let code = PrefixCode::new(&counts);
        let table = HuffmanTable::build(&code.lengths).unwrap();
        let mut writer = BitWriter::default();
        let symbols: Vec<usize> = (0..280).filter(|i| counts[*i] != 0).collect();
        for &symbol in &symbols {
            code.write_symbol(&mut writer, symbol);
        }
        let data = writer.finish();
        let mut reader = BitReader::new(&data);
        for &symbol in &symbols {
            assert_eq!(usize::from(table.read_symbol(&mut reader)), symbol);
        }
    }
}
