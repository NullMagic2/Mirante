//! Module: mirante_format_webp::vp8::encode::cost
//! Purpose: Estimates how many bits modes and coefficients will take, for
//! rate-distortion decisions.
//! Created: 2026-12-07
//! Architecture: Follows libwebp's enc/cost_enc.c (BSD-3-Clause). Costs are
//! in 1/256 bit. Level costs are tabulated per (type, position, context) from
//! the current token probabilities and rebuilt whenever those change.

use crate::vp8::predict::{
    DC_PRED, H_PRED, HD_PRED, LD_PRED, RD_PRED, TM_PRED, V_PRED, VL_PRED, VR_PRED,
};
use crate::vp8::{BANDS, CAT3, CAT4, CAT5, CAT6, CoefProbs};

/// Levels above this cost the same in the adaptive part of the tree.
pub const MAX_VARIABLE_LEVEL: usize = 67;
/// The largest level the encoder writes.
pub const MAX_LEVEL: i32 = 2047;
const ONE_BIT: u32 = 256;

/// The cost of an event with probability n/256, for n in 0..=256.
pub struct BitCosts([u16; 257]);

impl BitCosts {
    pub fn new() -> Self {
        Self(std::array::from_fn(|n| {
            let p = n.max(1) as f64 / 256.0;
            (-p.log2() * f64::from(ONE_BIT)).round() as u16
        }))
    }

    /// A 0 has probability `probability` / 256, a 1 the rest.
    pub fn bit(&self, bit: bool, probability: u8) -> u32 {
        let p = usize::from(probability);
        u32::from(self.0[if bit { 256 - p } else { p }])
    }
}

/// The cost of the parts of a level that use fixed probabilities: the sign and
/// the extra bits of the larger categories.
fn fixed_level_cost(costs: &BitCosts, level: i32) -> u32 {
    if level == 0 {
        return 0;
    }
    let extra = |value: i32, probabilities: &[u8]| -> u32 {
        let count = probabilities.len();
        (0..count).map(|i| costs.bit((value >> (count - 1 - i)) & 1 != 0, probabilities[i])).sum()
    };
    ONE_BIT
        + match level {
            1..=4 => 0,
            5..=6 => costs.bit(level == 6, 159),
            7..=10 => costs.bit(level >= 9, 165) + costs.bit(level & 1 == 0, 145),
            11..=18 => extra(level - 11, CAT3),
            19..=34 => extra(level - 19, CAT4),
            35..=66 => extra(level - 35, CAT5),
            _ => extra(level - 67, CAT6),
        }
}

/// The cost of a level's path through the adaptive nodes p[2..11].
fn variable_level_cost(costs: &BitCosts, level: usize, p: &[u8; 11]) -> u32 {
    let mut cost = costs.bit(level > 1, p[2]);
    if level <= 1 {
        return cost;
    }
    cost += costs.bit(level > 4, p[3]);
    if level <= 4 {
        cost += costs.bit(level != 2, p[4]);
        if level != 2 {
            cost += costs.bit(level == 4, p[5]);
        }
        return cost;
    }
    cost += costs.bit(level > 10, p[6]);
    if level <= 10 {
        return cost + costs.bit(level > 6, p[7]);
    }
    cost += costs.bit(level >= 35, p[8]);
    if level < 35 {
        cost + costs.bit(level >= 19, p[9])
    } else {
        cost + costs.bit(level >= 67, p[10])
    }
}

/// Level costs for every coefficient type, position and context.
pub struct LevelCosts {
    /// [type][position][context][level], where the entry for level 0 is the
    /// cost of coding a zero there.
    tables: Box<[[[[u16; MAX_VARIABLE_LEVEL + 1]; 3]; 16]; 4]>,
    fixed: Vec<u16>,
}

impl LevelCosts {
    pub fn new(costs: &BitCosts, probs: &CoefProbs) -> Self {
        let fixed = (0..=MAX_LEVEL).map(|level| fixed_level_cost(costs, level) as u16).collect();
        let mut this =
            Self { tables: Box::new([[[[0; MAX_VARIABLE_LEVEL + 1]; 3]; 16]; 4]), fixed };
        this.update(costs, probs);
        this
    }

    pub fn update(&mut self, costs: &BitCosts, probs: &CoefProbs) {
        for (kind, positions) in self.tables.iter_mut().enumerate() {
            for (position, contexts) in positions.iter_mut().enumerate() {
                for (context, table) in contexts.iter_mut().enumerate() {
                    let p = &probs[kind][BANDS[position]][context];
                    // Context 0 follows a zero, so "not end of block" is implied.
                    let not_end = if context > 0 { costs.bit(true, p[0]) } else { 0 };
                    table[0] = (costs.bit(false, p[1]) + not_end) as u16;
                    let base = costs.bit(true, p[1]) + not_end;
                    for (level, entry) in table.iter_mut().enumerate().skip(1) {
                        *entry = (base + variable_level_cost(costs, level, p)) as u16;
                    }
                }
            }
        }
    }

    fn level(&self, table: &[u16; MAX_VARIABLE_LEVEL + 1], level: i32) -> u32 {
        let index = (level as usize).min(MAX_VARIABLE_LEVEL);
        u32::from(self.fixed[level as usize]) + u32::from(table[index])
    }

    /// The cost of one block's `levels` (zigzag order) from position `first`
    /// in context `context`, as GetResidualCost computes it.
    pub fn residual(
        &self,
        costs: &BitCosts,
        probs: &CoefProbs,
        kind: usize,
        context: usize,
        first: usize,
        levels: &[i16; 16],
    ) -> u32 {
        let p0 = probs[kind][BANDS[first]][context][0];
        let Some(last) = (first..16).rev().find(|&n| levels[n] != 0) else {
            return costs.bit(false, p0);
        };
        let tables = &self.tables[kind];
        let mut cost = if context == 0 { costs.bit(true, p0) } else { 0 };
        let mut table = &tables[first][context];
        for n in first..last {
            let level = i32::from(levels[n].unsigned_abs());
            cost += self.level(table, level);
            table = &tables[n + 1][level.min(2) as usize];
        }
        let level = i32::from(levels[last].unsigned_abs());
        cost += self.level(table, level);
        if last < 15 {
            let next = if level == 1 { 1 } else { 2 };
            cost += costs.bit(false, probs[kind][BANDS[last + 1]][next][0]);
        }
        cost
    }
}

/// Fixed-probability costs of the 16x16 luma and the chroma modes, indexed
/// by mode; the luma ones include the "not 4x4" flag.
pub fn intra16_mode_costs(costs: &BitCosts) -> [u32; 4] {
    let not_i4 = costs.bit(true, 145);
    let mut table = [0; 4];
    table[usize::from(DC_PRED)] = not_i4 + costs.bit(false, 156) + costs.bit(false, 163);
    table[usize::from(V_PRED)] = not_i4 + costs.bit(false, 156) + costs.bit(true, 163);
    table[usize::from(H_PRED)] = not_i4 + costs.bit(true, 156) + costs.bit(false, 128);
    table[usize::from(TM_PRED)] = not_i4 + costs.bit(true, 156) + costs.bit(true, 128);
    table
}

pub fn chroma_mode_costs(costs: &BitCosts) -> [u32; 4] {
    let mut table = [0; 4];
    table[usize::from(DC_PRED)] = costs.bit(false, 142);
    table[usize::from(V_PRED)] = costs.bit(true, 142) + costs.bit(false, 114);
    table[usize::from(H_PRED)] =
        costs.bit(true, 142) + costs.bit(true, 114) + costs.bit(false, 183);
    table[usize::from(TM_PRED)] =
        costs.bit(true, 142) + costs.bit(true, 114) + costs.bit(true, 183);
    table
}

/// The bits that code 4x4 `mode` with the probabilities `p` its top and left
/// neighbours select, as (probability index, bit) pairs.
pub fn intra4_mode_path(mode: u8) -> &'static [(usize, bool)] {
    match mode {
        DC_PRED => &[(0, false)],
        TM_PRED => &[(0, true), (1, false)],
        V_PRED => &[(0, true), (1, true), (2, false)],
        H_PRED => &[(0, true), (1, true), (2, true), (3, false), (4, false)],
        RD_PRED => &[(0, true), (1, true), (2, true), (3, false), (4, true), (5, false)],
        VR_PRED => &[(0, true), (1, true), (2, true), (3, false), (4, true), (5, true)],
        LD_PRED => &[(0, true), (1, true), (2, true), (3, true), (6, false)],
        VL_PRED => &[(0, true), (1, true), (2, true), (3, true), (6, true), (7, false)],
        HD_PRED => &[(0, true), (1, true), (2, true), (3, true), (6, true), (7, true), (8, false)],
        _ => &[(0, true), (1, true), (2, true), (3, true), (6, true), (7, true), (8, true)],
    }
}

/// Costs of each 4x4 mode, [top][left][mode].
pub fn intra4_mode_costs(costs: &BitCosts) -> Box<[[[u32; 10]; 10]; 10]> {
    let mut table = Box::new([[[0; 10]; 10]; 10]);
    for (top, lefts) in table.iter_mut().enumerate() {
        for (left, modes) in lefts.iter_mut().enumerate() {
            let p = &crate::vp8::tables::BMODE_PROBS[top][left];
            for (mode, cost) in modes.iter_mut().enumerate() {
                *cost = intra4_mode_path(mode as u8)
                    .iter()
                    .map(|&(index, bit)| costs.bit(bit, p[index]))
                    .sum();
            }
        }
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn costs_follow_probabilities() {
        let costs = BitCosts::new();
        assert_eq!(costs.bit(false, 128), 256);
        assert_eq!(costs.bit(true, 128), 256);
        assert!(costs.bit(false, 250) < costs.bit(true, 250));
        // libwebp's rounder table gives 663 for DC_PRED and 432 for level 5.
        assert!(intra16_mode_costs(&costs)[usize::from(DC_PRED)].abs_diff(663) < 8);
        assert!(fixed_level_cost(&costs, 5).abs_diff(432) < 8);
    }

    #[test]
    fn residual_costs_grow_with_levels() {
        let costs = BitCosts::new();
        let probs = crate::vp8::tables::COEF_PROBS;
        let levels = LevelCosts::new(&costs, &probs);
        let mut block = [0i16; 16];
        let empty = levels.residual(&costs, &probs, 3, 0, 0, &block);
        block[0] = 1;
        let one = levels.residual(&costs, &probs, 3, 0, 0, &block);
        block[5] = -40;
        let more = levels.residual(&costs, &probs, 3, 0, 0, &block);
        assert!(empty < one && one < more);
    }
}
