//! Module: mirante_format_webp::lossless::encode::optimal_parse
//! Purpose: Reparses an image into the token stream of least estimated cost.
//! Created: 2026-12-07
//! Architecture: Zopfli-like shortest path: symbol costs come from a first parse;
//! every pixel is reached either by a literal or by a copy along the hash chain's
//! match, and the cheapest predecessor of each pixel is traced back from the end.
//! A copy offers one cost per run of equal length costs, so offers are kept as
//! non-overlapping intervals of constant cost instead of per pixel; ported from
//! libwebp's backward_references_cost_enc (BSD-3-Clause).

use super::backward_refs::{HashChain, MAX_LENGTH, Token, distance_code, prefix_encode};
use super::entropy::log2;
use super::histogram::{ALPHA, BLUE, DISTANCE, GREEN, Histogram, RED};
use crate::lossless::{ColorCache, NUM_LENGTH_CODES, NUM_LITERAL_CODES};

/// Empirical discounts: literals and cache hits are cheaper than their entropy
/// suggests once the cost model adapts to the new parse.
const LITERAL_COST_FACTOR: f64 = 0.82;
const CACHE_COST_FACTOR: f64 = 0.68;
/// Copies shorter than this update the costs directly instead of as intervals.
const SHORT_COPY: usize = 10;
/// Beyond this many intervals, offers are written to the costs directly.
const MAX_INTERVALS: usize = 500;
const NONE: usize = usize::MAX;

/// Bits per symbol, estimated from a previous parse.
struct CostModel {
    populations: [Vec<f64>; 5],
}

impl CostModel {
    fn new(tokens: &[Token], cache_bits: u32) -> Self {
        let histogram = Histogram::from_tokens(tokens, cache_bits);
        Self { populations: histogram.populations.each_ref().map(|counts| bit_estimates(counts)) }
    }

    fn literal(&self, argb: u32) -> f64 {
        let [alpha, red, green, blue] = argb.to_be_bytes().map(usize::from);
        self.populations[ALPHA][alpha]
            + self.populations[RED][red]
            + self.populations[GREEN][green]
            + self.populations[BLUE][blue]
    }

    fn cache_index(&self, key: usize) -> f64 {
        self.populations[GREEN][NUM_LITERAL_CODES + NUM_LENGTH_CODES + key]
    }

    fn length(&self, length: usize) -> f64 {
        let (code, extra_bits, _) = prefix_encode(length as u32);
        self.populations[GREEN][NUM_LITERAL_CODES + code] + f64::from(extra_bits)
    }

    fn distance(&self, code: u32) -> f64 {
        let (code, extra_bits, _) = prefix_encode(code);
        self.populations[DISTANCE][code] + f64::from(extra_bits)
    }
}

/// `-log2(p)` of each symbol; free when the population has at most one symbol.
fn bit_estimates(counts: &[u32]) -> Vec<f64> {
    let nonzeros = counts.iter().filter(|&&count| count != 0).count();
    if nonzeros <= 1 {
        return vec![0.0; counts.len()];
    }
    let log_sum = log2(counts.iter().sum());
    counts.iter().map(|&count| log_sum - log2(count)).collect()
}

/// Pixels `start..end` can be reached at `cost` by a copy starting at `origin`.
struct Interval {
    cost: f64,
    start: usize,
    end: usize,
    origin: usize,
    previous: usize,
    next: usize,
}

/// The cheapest known way to reach each pixel, and the pending copy offers as a
/// list of intervals sorted by start.
struct CostManager {
    costs: Vec<f64>,
    /// Pixels covered by the last step reaching each pixel (1 for a literal).
    steps: Vec<u16>,
    /// Cost of each copy length minus one, and the runs of equal cost in it.
    length_costs: Vec<f64>,
    length_runs: Vec<(f64, usize, usize)>,
    intervals: Vec<Interval>,
    free: Vec<usize>,
    head: usize,
    count: usize,
}

impl CostManager {
    fn new(pixel_count: usize, model: &CostModel) -> Self {
        let length_costs: Vec<f64> =
            (0..pixel_count.min(MAX_LENGTH)).map(|k| model.length(k + 1)).collect();
        let mut length_runs: Vec<(f64, usize, usize)> = Vec::new();
        for (k, &cost) in length_costs.iter().enumerate() {
            match length_runs.last_mut() {
                Some(run) if run.0 == cost => run.2 = k + 1,
                _ => length_runs.push((cost, k, k + 1)),
            }
        }
        Self {
            costs: vec![f64::INFINITY; pixel_count],
            steps: vec![0; pixel_count],
            length_costs,
            length_runs,
            intervals: Vec::new(),
            free: Vec::new(),
            head: NONE,
            count: 0,
        }
    }

    fn offer(&mut self, pixel: usize, origin: usize, cost: f64) {
        if self.costs[pixel] > cost {
            self.costs[pixel] = cost;
            self.steps[pixel] = (pixel - origin + 1) as u16;
        }
    }

    fn connect(&mut self, previous: usize, next: usize) {
        if previous == NONE {
            self.head = next;
        } else {
            self.intervals[previous].next = next;
        }
        if next != NONE {
            self.intervals[next].previous = previous;
        }
    }

    fn remove(&mut self, index: usize) {
        let Interval { previous, next, .. } = self.intervals[index];
        self.connect(previous, next);
        self.free.push(index);
        self.count -= 1;
    }

    /// Applies the intervals covering `pixel`; with `clean`, drops the ones that
    /// ended before it.
    fn apply_intervals(&mut self, pixel: usize, clean: bool) {
        let mut current = self.head;
        while current != NONE && self.intervals[current].start <= pixel {
            let Interval { next, end, origin, cost, .. } = self.intervals[current];
            if end <= pixel {
                if clean {
                    self.remove(current);
                }
            } else {
                self.offer(pixel, origin, cost);
            }
            current = next;
        }
    }

    /// Links the new interval `index` into the sorted list, searching from `hint`.
    fn place(&mut self, index: usize, hint: usize) {
        let start = self.intervals[index].start;
        let mut previous = if hint == NONE { self.head } else { hint };
        while previous != NONE && start < self.intervals[previous].start {
            previous = self.intervals[previous].previous;
        }
        while previous != NONE {
            let next = self.intervals[previous].next;
            if next == NONE || self.intervals[next].start >= start {
                break;
            }
            previous = next;
        }
        let next = if previous == NONE { self.head } else { self.intervals[previous].next };
        self.connect(index, next);
        self.connect(previous, index);
    }

    fn insert(&mut self, hint: usize, cost: f64, origin: usize, start: usize, end: usize) {
        if start >= end {
            return;
        }
        if self.count >= MAX_INTERVALS {
            (start..end).for_each(|pixel| self.offer(pixel, origin, cost));
            return;
        }
        let interval = Interval { cost, start, end, origin, previous: NONE, next: NONE };
        let index = match self.free.pop() {
            Some(index) => {
                self.intervals[index] = interval;
                index
            }
            None => {
                self.intervals.push(interval);
                self.intervals.len() - 1
            }
        };
        self.place(index, hint);
        self.count += 1;
    }

    /// Offers a copy of up to `length` pixels starting at `origin` whose distance
    /// (and everything before it) costs `distance_cost`.
    fn push_copy(&mut self, distance_cost: f64, origin: usize, length: usize) {
        if length < SHORT_COPY {
            for k in 0..length {
                self.offer(origin + k, origin, distance_cost + self.length_costs[k]);
            }
            return;
        }
        let mut interval = self.head;
        for run in 0..self.length_runs.len() {
            let (run_cost, run_start, run_end) = self.length_runs[run];
            if run_start >= length {
                break;
            }
            let mut start = origin + run_start;
            let end = origin + run_end.min(length);
            let cost = distance_cost + run_cost;
            while interval != NONE && self.intervals[interval].start < end {
                let current = &self.intervals[interval];
                let next = current.next;
                if start >= current.end {
                    interval = next;
                    continue;
                }
                if cost >= current.cost {
                    // The existing offer is better where they overlap: only
                    // the part before it is new.
                    let (current_start, current_end) = (current.start, current.end);
                    self.insert(interval, cost, origin, start, current_start);
                    start = current_end;
                    if start >= end {
                        break;
                    }
                    interval = next;
                    continue;
                }
                if start <= current.start {
                    if current.end <= end {
                        self.remove(interval);
                    } else {
                        self.intervals[interval].start = end;
                        break;
                    }
                } else if end < current.end {
                    // The new offer splits the existing one in two.
                    let (old_cost, old_origin, old_end) =
                        (current.cost, current.origin, current.end);
                    self.intervals[interval].end = start;
                    self.insert(interval, old_cost, old_origin, end, old_end);
                    interval = self.intervals[interval].next;
                    break;
                } else {
                    self.intervals[interval].end = start;
                }
                interval = next;
            }
            self.insert(interval, cost, origin, start, end);
        }
    }
}

/// Returns the token stream of least estimated cost for `pixels`, using symbol
/// costs measured on `tokens` and the matches in `chain`.
pub fn optimal_parse(
    pixels: &[u32],
    width: usize,
    cache_bits: u32,
    chain: &HashChain,
    tokens: &[Token],
) -> Vec<Token> {
    let size = pixels.len();
    let model = CostModel::new(tokens, cache_bits);
    let mut manager = CostManager::new(size, &model);
    let mut cache = (cache_bits > 0).then(|| ColorCache::new(cache_bits));
    // The cache holds every earlier pixel whatever the parse, so a hit can be
    // judged in pixel order.
    let literal_cost = |cache: &mut Option<ColorCache>, argb: u32| match cache {
        Some(cache) => match cache.find(argb) {
            Some(key) => model.cache_index(key) * CACHE_COST_FACTOR,
            None => {
                cache.insert(argb);
                model.literal(argb) * LITERAL_COST_FACTOR
            }
        },
        None => model.literal(argb) * LITERAL_COST_FACTOR,
    };
    let first = literal_cost(&mut cache, pixels[0]);
    manager.offer(0, 0, first);

    let match_at =
        |pos: usize| if pos < size { (chain.offset(pos), chain.length(pos)) } else { (0, 0) };
    let (mut previous_offset, mut previous_length) = (NONE, 0);
    let mut distance_cost = 0.0;
    let mut first_of_run = true;
    let mut reach = 0;
    for (i, &argb) in pixels.iter().enumerate().skip(1) {
        let previous_cost = manager.costs[i - 1];
        let cost = previous_cost + literal_cost(&mut cache, argb);
        manager.offer(i, i, cost);
        let (offset, length) = match_at(i);
        if length >= 2 {
            if offset != previous_offset {
                distance_cost = model.distance(distance_code(width, offset));
                first_of_run = true;
                manager.push_copy(previous_cost + distance_cost, i, length);
            } else {
                // Consecutive pixels with the same offset: offers from inside
                // the previous copy cannot beat it, so only offer past its end.
                if first_of_run {
                    reach = i - 1 + previous_length - 1;
                    first_of_run = false;
                }
                if i + length - 1 > reach {
                    let mut j = i;
                    let mut length_j = 0;
                    while j <= reach {
                        let (offset_next, length_next) = match_at(j + 1);
                        if offset_next != offset {
                            length_j = match_at(j).1;
                            break;
                        }
                        length_j = length_next;
                        j += 1;
                    }
                    manager.apply_intervals(j - 1, false);
                    manager.apply_intervals(j, false);
                    manager.push_copy(manager.costs[j - 1] + distance_cost, j, length_j);
                    reach = j + length_j - 1;
                }
            }
        }
        manager.apply_intervals(i, true);
        (previous_offset, previous_length) = (offset, length);
    }

    let mut path = Vec::new();
    let mut end = size;
    while end > 0 {
        let step = usize::from(manager.steps[end - 1]);
        path.push(step);
        end -= step;
    }
    follow_path(pixels, width, cache_bits, chain, path.into_iter().rev())
}

fn follow_path(
    pixels: &[u32],
    width: usize,
    cache_bits: u32,
    chain: &HashChain,
    steps: impl Iterator<Item = usize>,
) -> Vec<Token> {
    let mut cache = (cache_bits > 0).then(|| ColorCache::new(cache_bits));
    let mut tokens = Vec::new();
    let mut pos = 0;
    for step in steps {
        // A copy never runs past the match it came from; literals stand in if
        // that invariant were ever broken.
        if step > 1 && step <= chain.length(pos) {
            let distance = distance_code(width, chain.offset(pos));
            tokens.push(Token::Copy { length: step as u16, distance });
            if let Some(cache) = cache.as_mut() {
                pixels[pos..pos + step].iter().for_each(|&argb| cache.insert(argb));
            }
            pos += step;
            continue;
        }
        for &argb in &pixels[pos..pos + step] {
            let hit = cache.as_mut().and_then(|cache| {
                let key = cache.find(argb);
                if key.is_none() {
                    cache.insert(argb);
                }
                key
            });
            tokens.push(match hit {
                Some(key) => Token::CacheIndex(key as u16),
                None => Token::Literal(argb),
            });
        }
        pos += step;
    }
    tokens
}
