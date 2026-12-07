//! Module: mirante_format_webp::lossless::encode::entropy
//! Purpose: Estimates the bits a symbol population costs once prefix coded.
//! Created: 2026-12-07
//! Architecture: Shannon entropy refined towards what a prefix code can reach,
//! plus an estimate of the code's own storage from the runs in the population.
//! Costs are in bits as f64; the empirical weights are libwebp's
//! (dsp/lossless_enc.c, histogram_enc.c; BSD-3-Clause).

use crate::lossless::NUM_CODE_LENGTH_CODES;
use std::sync::LazyLock;

/// Runs longer than this are stored with the repeat codes.
const MAX_SHORT_RUN: u32 = 3;
/// Values below this read `v * log2(v)` from a table built once.
const LOG_TABLE_SIZE: usize = 4096;

static SLOG2_TABLE: LazyLock<Vec<f64>> = LazyLock::new(|| {
    (0..LOG_TABLE_SIZE).map(|v| if v == 0 { 0.0 } else { v as f64 * (v as f64).log2() }).collect()
});

/// `v * log2(v)`, zero for zero; hot loops pass the table in once.
fn slog2_from(table: &[f64], v: u32) -> f64 {
    match table.get(v as usize) {
        Some(&value) => value,
        None => f64::from(v) * f64::from(v).log2(),
    }
}

fn slog2(v: u32) -> f64 {
    slog2_from(&SLOG2_TABLE, v)
}

pub fn log2(v: u32) -> f64 {
    if v == 0 { 0.0 } else { f64::from(v).log2() }
}

/// Entropy of `x` plus entropy of `x + y`.
pub fn combined_shannon_entropy(x: &[u32], y: &[u32]) -> f64 {
    let table: &[f64] = &SLOG2_TABLE;
    let (mut sum_x, mut sum_xy) = (0, 0);
    let mut entropy = 0.0;
    for (&a, &b) in x.iter().zip(y) {
        if a != 0 {
            sum_x += a;
            sum_xy += a + b;
            entropy += slog2_from(table, a) + slog2_from(table, a + b);
        } else if b != 0 {
            sum_xy += b;
            entropy += slog2_from(table, b);
        }
    }
    slog2(sum_x) + slog2(sum_xy) - entropy
}

#[derive(Default)]
struct BitEntropy {
    entropy: f64,
    sum: u32,
    nonzeros: u32,
    max_value: u32,
    last_nonzero: usize,
}

impl BitEntropy {
    /// Adds `repeat` symbols from `symbol` on, each counted `count` times;
    /// `slog2_count` is `slog2(count)`.
    fn add(&mut self, symbol: usize, count: u32, repeat: u32, slog2_count: f64) {
        self.sum += count * repeat;
        self.nonzeros += repeat;
        self.last_nonzero = symbol;
        self.entropy += slog2_count * f64::from(repeat);
        self.max_value = self.max_value.max(count);
    }

    /// The entropy moved towards the minimum a prefix code can reach (one bit per
    /// symbol except the most frequent); the mix weights are empirical.
    fn refined(&self) -> f64 {
        let entropy = slog2(self.sum) - self.entropy;
        let mix = match self.nonzeros {
            0 | 1 => return 0.0,
            2 => return 0.99 * f64::from(self.sum) + 0.01 * entropy,
            3 => 0.95,
            4 => 0.7,
            _ => 0.627,
        };
        let min_limit = f64::from(2 * self.sum - self.max_value);
        let min_limit = mix * min_limit + (1.0 - mix) * entropy;
        entropy.max(min_limit)
    }
}

/// The refined entropy of a population, without the cost of the code itself.
pub fn bits_entropy(counts: &[u32]) -> f64 {
    let mut entropy = BitEntropy::default();
    for (symbol, &count) in counts.iter().enumerate().filter(|(_, count)| **count != 0) {
        entropy.add(symbol, count, 1, slog2(count));
    }
    entropy.refined()
}

/// Runs of equal counts, split by zero/non-zero and short (up to 3)/long.
#[derive(Default)]
struct Streaks {
    long_runs: [u32; 2],
    symbols: [[u32; 2]; 2],
}

impl Streaks {
    /// Estimated bits to store the code lengths, given how they run-length code.
    fn code_cost(&self) -> f64 {
        // Bias for the code length code itself (19 three-bit lengths, minus 9.1).
        let mut cost = (NUM_CODE_LENGTH_CODES * 3) as f64 - 9.1;
        cost += f64::from(self.long_runs[0]) * 1.5625 + 0.234375 * f64::from(self.symbols[0][1]);
        cost += f64::from(self.long_runs[1]) * 2.578125 + 0.703125 * f64::from(self.symbols[1][1]);
        cost += 1.796875 * f64::from(self.symbols[0][0]);
        cost + 3.28125 * f64::from(self.symbols[1][0])
    }
}

/// The estimated cost of a population, with what it says about the population.
pub struct PopulationCost {
    pub bits: f64,
    /// The only symbol present, if exactly one is.
    pub trivial_symbol: Option<u16>,
    pub is_used: bool,
}

impl Streaks {
    fn add_run(
        &mut self,
        entropy: &mut BitEntropy,
        table: &[f64],
        start: usize,
        value: u32,
        run: u32,
    ) {
        let nonzero = usize::from(value != 0);
        if value != 0 {
            entropy.add(start, value, run, slog2_from(table, value));
        }
        let long = run > MAX_SHORT_RUN;
        self.long_runs[nonzero] += u32::from(long);
        self.symbols[nonzero][usize::from(long)] += run;
    }
}

/// Cost of a population given as an iterator, so sums of two histograms need
/// not be materialised; one pass over runs of equal counts.
fn population_cost_of(mut counts: impl Iterator<Item = u32>) -> PopulationCost {
    let table: &[f64] = &SLOG2_TABLE;
    let mut entropy = BitEntropy::default();
    let mut streaks = Streaks::default();
    let mut run_value = counts.next().unwrap_or(0);
    let (mut run_start, mut run) = (0, 1);
    for value in counts {
        if value == run_value {
            run += 1;
        } else {
            streaks.add_run(&mut entropy, table, run_start, run_value, run);
            run_start += run as usize;
            (run_value, run) = (value, 1);
        }
    }
    streaks.add_run(&mut entropy, table, run_start, run_value, run);
    PopulationCost {
        bits: entropy.refined() + streaks.code_cost(),
        trivial_symbol: (entropy.nonzeros == 1).then_some(entropy.last_nonzero as u16),
        is_used: streaks.symbols[1] != [0, 0],
    }
}

pub fn population_cost(counts: &[u32]) -> PopulationCost {
    population_cost_of(counts.iter().copied())
}

pub fn combined_population_cost(a: &[u32], b: &[u32]) -> f64 {
    population_cost_of(a.iter().zip(b).map(|(a, b)| a + b)).bits
}

/// Extra bits spent by the length or distance prefix codes in `counts`.
pub fn extra_bits_cost(counts: &[u32]) -> f64 {
    let extra: u64 = counts
        .iter()
        .enumerate()
        .skip(4)
        .map(|(code, &count)| ((code as u64 - 2) >> 1) * u64::from(count))
        .sum();
    extra as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entropy_of_uniform_populations() {
        assert!((combined_shannon_entropy(&[4, 4, 4, 4], &[0; 4]) - 64.0).abs() < 1e-9);
        assert_eq!(bits_entropy(&[0, 9, 0]), 0.0);
        let cost = population_cost(&[0, 0, 5, 0]);
        assert_eq!(cost.trivial_symbol, Some(2));
        assert!(cost.is_used);
        assert!(!population_cost(&[0; 8]).is_used);
    }
}
