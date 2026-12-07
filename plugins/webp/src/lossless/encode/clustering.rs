//! Module: mirante_format_webp::lossless::encode::clustering
//! Purpose: Groups the tiles of an image into a few sets of prefix codes.
//! Created: 2026-12-07
//! Architecture: One histogram per tile; tiles with similar entropy are merged
//! first within coarse bins, then random pairs and finally the best pairs are
//! merged while that lowers the estimated cost. Each tile then takes the cluster
//! that codes it most cheaply; ported from libwebp's histogram_enc
//! (BSD-3-Clause).

use super::backward_refs::Token;
use super::histogram::{ALPHA, BLUE, GREEN, Histogram, NUM_CODES, RED};
use crate::lossless::transform::subsample_size;

/// Bins per dominant cost (green, red, blue) in the first merge pass.
const PARTITIONS: usize = 4;
const BINS: usize = PARTITIONS * PARTITIONS * PARTITIONS;
/// Keeps the largest cost inside the last bin.
const BIN_MARGIN: f64 = 1e-6;
/// Share of its cost (percent) a merge in the same bin must save, halved for
/// each of these tile counts the image exceeds.
const COMBINE_COST_FACTOR: f64 = 16.0;
const HALVING_TILE_COUNTS: [usize; 3] = [256, 512, 1024];
/// Failed merges in one bin after which merging no longer waits for a trivial
/// result.
const MAX_COMBINE_FAILURES: u32 = 32;
/// Random merging stops below this many clusters (libwebp's cubic ramp for
/// quality 75); best-pair merging finishes the job.
const MIN_CLUSTER_SIZE: usize = 43;
const STOCHASTIC_QUEUE_SIZE: usize = 9;
/// Lehmer generator, as libwebp uses for reproducible random pairs.
const RANDOM_MULTIPLIER: u64 = 48271;
const RANDOM_MODULUS: u64 = 2_147_483_647;

/// The clusters and, per tile in raster order, the cluster coding it.
pub struct HistogramImage {
    pub histograms: Vec<Histogram>,
    pub symbols: Vec<u32>,
}

pub fn cluster(
    tokens: &[Token],
    width: usize,
    height: usize,
    bits: u32,
    cache_bits: u32,
) -> HistogramImage {
    let tiles_wide = subsample_size(width, bits);
    let tile_count = tiles_wide * subsample_size(height, bits);
    let mut tiles: Vec<Histogram> = (0..tile_count).map(|_| Histogram::new(cache_bits)).collect();
    let (mut x, mut y) = (0, 0);
    for token in tokens {
        tiles[(y >> bits) * tiles_wide + (x >> bits)].add_token(token);
        x += token.pixel_count();
        y += x / width;
        x %= width;
    }
    tiles.iter_mut().for_each(Histogram::update_costs);

    let mut clusters: Vec<Histogram> =
        tiles.iter().filter(|tile| !tile.is_empty()).cloned().collect();
    if clusters.len() > 2 * BINS {
        combine_entropy_bins(&mut clusters, combine_cost_factor(tile_count));
    }
    combine_stochastic(&mut clusters);
    if clusters.len() <= MIN_CLUSTER_SIZE {
        combine_greedy(&mut clusters);
    }
    remap(&tiles, &clusters, cache_bits)
}

/// Share of a histogram's own cost a merge must save, in percent.
fn combine_cost_factor(tile_count: usize) -> f64 {
    let halvings = HALVING_TILE_COUNTS.iter().filter(|&&size| tile_count > size).count();
    COMBINE_COST_FACTOR / (1 << halvings) as f64
}

/// Cost of merging `a` and `b` minus their separate costs, if below `threshold`;
/// also returns the merged per-code costs.
fn merge_gain(a: &Histogram, b: &Histogram, threshold: f64) -> Option<(f64, [f64; NUM_CODES])> {
    let separate = a.bit_cost + b.bit_cost;
    let costs = a.combined_costs(b, threshold + separate)?;
    Some((costs.iter().sum::<f64>() - separate, costs))
}

fn bin_index(min: f64, max: f64, value: f64) -> usize {
    let range = max - min;
    if range > 0.0 {
        ((PARTITIONS as f64 - BIN_MARGIN) * (value - min) / range) as usize
    } else {
        0
    }
}

fn has_nontrivial_channel(histogram: &Histogram) -> bool {
    [RED, BLUE, ALPHA].iter().any(|&code| histogram.trivial[code].is_none())
}

/// Merges histograms whose green, red and blue costs fall in the same bins when
/// that saves at least `factor` percent of the merged histogram's cost.
fn combine_entropy_bins(clusters: &mut Vec<Histogram>, factor: f64) {
    let range = |code: usize| {
        let costs = clusters.iter().map(|histogram| histogram.costs[code]);
        (costs.clone().fold(f64::INFINITY, f64::min), costs.fold(0.0, f64::max))
    };
    let ranges = [range(GREEN), range(RED), range(BLUE)];
    let mut bins: Vec<usize> = clusters
        .iter()
        .map(|histogram| {
            [GREEN, RED, BLUE].iter().zip(&ranges).fold(0, |bin, (&code, &(min, max))| {
                bin * PARTITIONS + bin_index(min, max, histogram.costs[code])
            })
        })
        .collect();

    let mut first_in_bin = [None; BINS];
    let mut failures = [0u32; BINS];
    let mut index = 0;
    while index < clusters.len() {
        let bin = bins[index];
        let Some(first) = first_in_bin[bin] else {
            first_in_bin[bin] = Some(index);
            index += 1;
            continue;
        };
        let threshold = -clusters[index].bit_cost * factor / 100.0;
        let Some((_, costs)) = merge_gain(&clusters[first], &clusters[index], threshold) else {
            index += 1;
            continue;
        };
        let mut merged = clusters[first].clone();
        merged.add(&clusters[index]);
        merged.set_costs(costs);
        // Prefer merges that keep red, blue and alpha single-symbol, or that
        // join two histograms that were not.
        let all_trivial = [RED, BLUE, ALPHA].iter().all(|&code| merged.trivial[code].is_some());
        let try_combine = all_trivial
            || (has_nontrivial_channel(&clusters[index])
                && has_nontrivial_channel(&clusters[first]));
        if try_combine || failures[bin] >= MAX_COMBINE_FAILURES {
            clusters[first] = merged;
            clusters.swap_remove(index);
            bins.swap_remove(index);
        } else {
            failures[bin] += 1;
            index += 1;
        }
    }
}

/// A candidate merge of clusters `first < second`.
#[derive(Clone, Copy)]
struct Pair {
    first: usize,
    second: usize,
    gain: f64,
    costs: [f64; NUM_CODES],
}

/// Candidate merges with the best one kept at the front.
struct PairQueue {
    pairs: Vec<Pair>,
    capacity: usize,
}

impl PairQueue {
    fn new(capacity: usize) -> Self {
        Self { pairs: Vec::new(), capacity }
    }

    fn update_head(&mut self, index: usize) {
        if self.pairs[index].gain < self.pairs[0].gain {
            self.pairs.swap(0, index);
        }
    }

    /// Queues the merge of `a` and `b` if it gains more than `threshold` (a cost
    /// change, so negative); returns the gain, or zero when not queued.
    fn push(&mut self, clusters: &[Histogram], a: usize, b: usize, threshold: f64) -> f64 {
        if self.pairs.len() == self.capacity {
            return 0.0;
        }
        let (first, second) = (a.min(b), a.max(b));
        let Some((gain, costs)) = merge_gain(&clusters[first], &clusters[second], threshold) else {
            return 0.0;
        };
        self.pairs.push(Pair { first, second, gain, costs });
        self.update_head(self.pairs.len() - 1);
        gain
    }
}

/// Merges the pair at the front of `queue`, removing its second cluster by
/// moving the last cluster into its place; returns the two indices.
fn merge_front(clusters: &mut Vec<Histogram>, queue: &PairQueue) -> (usize, usize) {
    let Pair { first, second, costs, .. } = queue.pairs[0];
    let absorbed = clusters.swap_remove(second);
    clusters[first].add(&absorbed);
    clusters[first].set_costs(costs);
    (first, second)
}

/// Renames cluster `from` to `to` in a pair, keeping its indices ordered.
fn rename(pair: &mut Pair, from: usize, to: usize) {
    if pair.first == from {
        pair.first = to;
    }
    if pair.second == from {
        pair.second = to;
    }
    if pair.first > pair.second {
        std::mem::swap(&mut pair.first, &mut pair.second);
    }
}

/// Merges randomly sampled pairs while that helps, until few clusters remain.
fn combine_stochastic(clusters: &mut Vec<Histogram>) {
    if clusters.len() < MIN_CLUSTER_SIZE {
        return;
    }
    let mut seed = 1u64;
    let outer_iterations = clusters.len();
    let give_up_after = outer_iterations / 2;
    let mut queue = PairQueue::new(STOCHASTIC_QUEUE_SIZE);
    let mut tries_without_success = 0;
    for _ in 0..outer_iterations {
        tries_without_success += 1;
        if clusters.len() < MIN_CLUSTER_SIZE || tries_without_success >= give_up_after {
            break;
        }
        let mut best_gain = queue.pairs.first().map_or(0.0, |pair| pair.gain);
        let size = clusters.len();
        for _ in 0..size / 2 {
            seed = seed * RANDOM_MULTIPLIER % RANDOM_MODULUS;
            let pick = (seed % ((size - 1) * size) as u64) as usize;
            let a = pick / (size - 1);
            let mut b = pick % (size - 1);
            if b >= a {
                b += 1;
            }
            let gain = queue.push(clusters, a, b, best_gain);
            if gain < 0.0 {
                best_gain = gain;
                if queue.pairs.len() == queue.capacity {
                    break;
                }
            }
        }
        if queue.pairs.is_empty() {
            continue;
        }
        let (first, second) = merge_front(clusters, &queue);
        let moved = clusters.len();
        let mut index = 0;
        while index < queue.pairs.len() {
            let pair = &mut queue.pairs[index];
            let touches_first = pair.first == first || pair.first == second;
            let touches_second = pair.second == first || pair.second == second;
            if touches_first && touches_second {
                queue.pairs.swap_remove(index);
                continue;
            }
            if touches_first || touches_second {
                rename(pair, second, first);
                let (a, b) = (pair.first, pair.second);
                match merge_gain(
                    &clusters[fix(a, moved, second)],
                    &clusters[fix(b, moved, second)],
                    0.0,
                ) {
                    Some((gain, costs)) => {
                        let pair = &mut queue.pairs[index];
                        (pair.gain, pair.costs) = (gain, costs);
                    }
                    None => {
                        queue.pairs.swap_remove(index);
                        continue;
                    }
                }
            }
            rename(&mut queue.pairs[index], moved, second);
            queue.update_head(index);
            index += 1;
        }
        tries_without_success = 0;
    }
}

/// The current index of a cluster: the one that was last moved into `slot`.
fn fix(index: usize, moved: usize, slot: usize) -> usize {
    if index == moved { slot } else { index }
}

/// Repeatedly merges the pair that lowers the total cost most.
fn combine_greedy(clusters: &mut Vec<Histogram>) {
    let size = clusters.len();
    let mut queue = PairQueue::new(size * size);
    for a in 0..size {
        for b in a + 1..size {
            queue.push(clusters, a, b, 0.0);
        }
    }
    while !queue.pairs.is_empty() {
        let (first, second) = merge_front(clusters, &queue);
        let moved = clusters.len();
        let mut index = 0;
        while index < queue.pairs.len() {
            let pair = queue.pairs[index];
            if [pair.first, pair.second].iter().any(|&i| i == first || i == second) {
                queue.pairs.swap_remove(index);
                continue;
            }
            rename(&mut queue.pairs[index], moved, second);
            queue.update_head(index);
            index += 1;
        }
        for other in 0..clusters.len() {
            if other != first {
                queue.push(clusters, first, other, 0.0);
            }
        }
    }
}

/// Assigns each tile to the cluster that codes it most cheaply, rebuilds the
/// clusters from their tiles and drops clusters no tile chose.
fn remap(tiles: &[Histogram], clusters: &[Histogram], cache_bits: u32) -> HistogramImage {
    let mut symbols = vec![0u32; tiles.len()];
    if clusters.len() > 1 {
        for (index, tile) in tiles.iter().enumerate() {
            if tile.is_empty() {
                // Copying the previous tile's choice helps the symbols compress.
                symbols[index] = if index > 0 { symbols[index - 1] } else { 0 };
                continue;
            }
            let mut best = (0, f64::INFINITY);
            for (cluster_index, cluster) in clusters.iter().enumerate() {
                let threshold = best.1 + cluster.bit_cost;
                if let Some(costs) = cluster.combined_costs(tile, threshold) {
                    best = (cluster_index, costs.iter().sum::<f64>() - cluster.bit_cost);
                }
            }
            symbols[index] = best.0 as u32;
        }
    }
    let mut renumbered = vec![None; clusters.len()];
    let mut histograms: Vec<Histogram> = Vec::new();
    for (symbol, tile) in symbols.iter_mut().zip(tiles) {
        let slot = *renumbered[*symbol as usize].get_or_insert_with(|| {
            histograms.push(Histogram::new(cache_bits));
            histograms.len() - 1
        });
        *symbol = slot as u32;
        if !tile.is_empty() {
            histograms[slot].add(tile);
        }
    }
    HistogramImage { histograms, symbols }
}
