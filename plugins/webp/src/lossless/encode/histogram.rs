//! Module: mirante_format_webp::lossless::encode::histogram
//! Purpose: Counts the symbols of the five prefix codes of one code group.
//! Created: 2026-12-07
//! Architecture: One population per code (green with lengths and cache indices,
//! red, blue, alpha, distance), plus cached costs so histograms can be merged
//! and compared cheaply while clustering; ported from libwebp's histogram_enc
//! (BSD-3-Clause).

use super::backward_refs::{Token, prefix_encode};
use super::entropy::{combined_population_cost, extra_bits_cost, population_cost};
use crate::lossless::{NUM_DISTANCE_CODES, NUM_LENGTH_CODES, NUM_LITERAL_CODES};

pub const GREEN: usize = 0;
pub const RED: usize = 1;
pub const BLUE: usize = 2;
pub const ALPHA: usize = 3;
pub const DISTANCE: usize = 4;
pub const NUM_CODES: usize = 5;

#[derive(Clone)]
pub struct Histogram {
    pub populations: [Vec<u32>; NUM_CODES],
    /// Cost of each population, then their sum, as last computed.
    pub costs: [f64; NUM_CODES],
    pub bit_cost: f64,
    /// The only symbol of each population, when it has exactly one.
    pub trivial: [Option<u16>; NUM_CODES],
    pub used: [bool; NUM_CODES],
}

impl Histogram {
    pub fn new(cache_bits: u32) -> Self {
        let cache_size = if cache_bits > 0 { 1 << cache_bits } else { 0 };
        let byte = vec![0; NUM_LITERAL_CODES];
        Self {
            populations: [
                vec![0; NUM_LITERAL_CODES + NUM_LENGTH_CODES + cache_size],
                byte.clone(),
                byte.clone(),
                byte,
                vec![0; NUM_DISTANCE_CODES],
            ],
            costs: [0.0; NUM_CODES],
            bit_cost: 0.0,
            trivial: [None; NUM_CODES],
            used: [true; NUM_CODES],
        }
    }

    pub fn from_tokens(tokens: &[Token], cache_bits: u32) -> Self {
        let mut histogram = Self::new(cache_bits);
        tokens.iter().for_each(|token| histogram.add_token(token));
        histogram
    }

    pub fn add_literal(&mut self, argb: u32) {
        let [alpha, red, green, blue] = argb.to_be_bytes().map(usize::from);
        self.populations[ALPHA][alpha] += 1;
        self.populations[RED][red] += 1;
        self.populations[GREEN][green] += 1;
        self.populations[BLUE][blue] += 1;
    }

    pub fn add_cache_index(&mut self, key: usize) {
        self.populations[GREEN][NUM_LITERAL_CODES + NUM_LENGTH_CODES + key] += 1;
    }

    pub fn add_length_code(&mut self, code: usize) {
        self.populations[GREEN][NUM_LITERAL_CODES + code] += 1;
    }

    pub fn add_token(&mut self, token: &Token) {
        match *token {
            Token::Literal(argb) => self.add_literal(argb),
            Token::CacheIndex(key) => self.add_cache_index(usize::from(key)),
            Token::Copy { length, distance } => {
                self.add_length_code(prefix_encode(u32::from(length)).0);
                self.populations[DISTANCE][prefix_encode(distance).0] += 1;
            }
        }
    }

    /// Estimated size in bits of the codes and the symbols, extra bits included.
    pub fn estimate_bits(&self) -> f64 {
        let codes: f64 = self.populations.iter().map(|counts| population_cost(counts).bits).sum();
        codes
            + extra_bits_cost(&self.populations[GREEN][NUM_LITERAL_CODES..][..NUM_LENGTH_CODES])
            + extra_bits_cost(&self.populations[DISTANCE])
    }

    /// Refreshes the cached costs; extra bits are left out as merging never
    /// changes them.
    pub fn update_costs(&mut self) {
        for (code, counts) in self.populations.iter().enumerate() {
            let cost = population_cost(counts);
            self.costs[code] = cost.bits;
            self.trivial[code] = cost.trivial_symbol;
            self.used[code] = cost.is_used;
        }
        self.bit_cost = self.costs.iter().sum();
    }

    pub fn is_empty(&self) -> bool {
        !self.used.iter().any(|&used| used)
    }

    /// Cost of one code of the merge of `self` and `other`.
    fn combined_code_cost(&self, other: &Self, code: usize) -> f64 {
        let same_trivial =
            self.trivial[code].is_some() && self.trivial[code] == other.trivial[code];
        if same_trivial || !self.used[code] || !other.used[code] {
            return if self.used[code] { self.costs[code] } else { other.costs[code] };
        }
        combined_population_cost(&self.populations[code], &other.populations[code])
    }

    /// Per-code costs of the merge of `self` and `other`, unless their sum
    /// reaches `threshold`.
    pub fn combined_costs(&self, other: &Self, threshold: f64) -> Option<[f64; NUM_CODES]> {
        let mut costs = [0.0; NUM_CODES];
        let mut total = 0.0;
        for (code, cost) in costs.iter_mut().enumerate() {
            *cost = self.combined_code_cost(other, code);
            total += *cost;
            if total >= threshold {
                return None;
            }
        }
        Some(costs)
    }

    /// Adds `other` into `self`; the cached costs become stale unless set with
    /// `set_costs`.
    pub fn add(&mut self, other: &Self) {
        for code in 0..NUM_CODES {
            if other.used[code] {
                let target = &mut self.populations[code];
                target.iter_mut().zip(&other.populations[code]).for_each(|(a, b)| *a += b);
            }
            if self.trivial[code] != other.trivial[code] {
                self.trivial[code] = None;
            }
            self.used[code] |= other.used[code];
        }
    }

    pub fn set_costs(&mut self, costs: [f64; NUM_CODES]) {
        self.costs = costs;
        self.bit_cost = costs.iter().sum();
    }
}
