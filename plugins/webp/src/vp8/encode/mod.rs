//! Module: mirante_format_webp::vp8::encode
//! Purpose: Encodes Y, U and V planes as a VP8 keyframe (lossy WebP).
//! Created: 2026-12-07
//! Architecture: Follows libwebp's encoder at its default effort (method 4,
//! BSD-3-Clause). analysis.rs sorts macroblocks into segments with their own
//! quantizers. Every macroblock tries the four 16x16 modes, ten modes per 4x4
//! block and four chroma modes, keeping the lowest rate-distortion score, and
//! is rebuilt with the decoder's own code. Levels are kept until the end,
//! when probabilities fitted to them are written along with the tokens.

mod analysis;
mod bool_encoder;
mod cost;
mod quant;
mod transform;

use super::predict::{
    self, BPS, DC_PRED, Edges, H_PRED, SCRATCH_SIZE, TM_PRED, U_OFFSET, V_OFFSET, V_PRED, Y_OFFSET,
};
use super::tables::{BMODE_PROBS, COEF_PROBS, COEF_UPDATE_PROBS};
use super::{BANDS, BlockModes, CoefProbs, Residuals, YuvFrame};
use analysis::NUM_SEGMENTS;
use bool_encoder::BoolEncoder;
use cost::{BitCosts, LevelCosts};
use quant::Params;
use transform::{forward_dct, forward_wht, sse, texture_distortion_4x4, texture_distortion_16x16};

const TYPE_I16_AC: usize = super::TYPE_I16_AC;
const TYPE_I16_DC: usize = super::TYPE_I16_DC;
const TYPE_CHROMA: usize = super::TYPE_CHROMA;
const TYPE_I4: usize = super::TYPE_I4;
const I16_MODES: [u8; 4] = [DC_PRED, TM_PRED, V_PRED, H_PRED];
const START_CODE: [u8; 3] = [0x9d, 0x01, 0x2a];
/// The first partition's size has 19 bits in the frame header.
const MAX_FIRST_PARTITION: usize = (1 << 19) - 1;
/// Distortion weight against the lambda-weighted rate.
const DISTORTION_WEIGHT: u64 = 256;
/// Penalty for predicting a nearly flat block with a complex mode.
const FLATNESS_PENALTY: u32 = 140;
const FLAT_I4_LIMIT: usize = 3;
const FLAT_UV_LIMIT: usize = 2;
/// The cost of the "4x4" flag, which every 4x4 macroblock pays.
const I4_FLAG_COST: u32 = 211;
/// Probabilities are refitted about eight times per frame, but not too often.
const MIN_REFIT_INTERVAL: usize = 96;
/// Budget for 4x4 mode bits per macroblock, in 1/256 bit, before halving.
const I4_HEADER_BUDGET: u32 = 256 * 16 * 16;
/// Distortion, in DC quantizer steps, above which a DC-only block counts as blocky.
const MIN_BLOCKY_DISTORTION: u32 = 20;
/// Chroma DC errors are diffused at this quality and below.
const DIFFUSION_QUALITY: u8 = 98;
/// Shares of a DC error passed to the block below and to the right, in 16ths.
const DIFFUSION_DOWN: i32 = 7;
const DIFFUSION_RIGHT: i32 = 8;
/// Offsets of the four 4x4 blocks in an 8x8 chroma block.
const CHROMA_BLOCKS: [usize; 4] = [0, 4, 4 * BPS, 4 * BPS + 4];

fn luma_block(n: usize) -> usize {
    Y_OFFSET + (n / 4) * 4 * BPS + (n % 4) * 4
}

/// The decisions and quantized levels (zigzag order) of one macroblock.
struct Coded {
    modes: BlockModes,
    y_dc: [i16; 16],
    y_ac: [[i16; 16]; 16],
    uv: [[i16; 16]; 8],
}

/// Which neighbouring blocks have coefficients: 4 luma, 2 U, 2 V, then the
/// second-order DC, as the token contexts need them.
#[derive(Clone, Copy, Default)]
struct NonZero([bool; 9]);

/// A rate-distortion score's parts; `score` combines them with a lambda.
#[derive(Clone, Copy, Default)]
struct Score {
    distortion: u64,
    rate: u64,
    header: u64,
    score: u64,
}

impl Score {
    fn finish(&mut self, lambda: u32) {
        self.score =
            (self.rate + self.header) * u64::from(lambda) + DISTORTION_WEIGHT * self.distortion;
    }

    fn add(&mut self, other: &Score) {
        self.distortion += other.distortion;
        self.rate += other.rate;
        self.header += other.header;
        self.score += other.score;
    }
}

fn mult_8b(a: u32, b: u32) -> u64 {
    (u64::from(a) * u64::from(b) + 128) >> 8
}

/// True when the blocks' AC levels have at most `limit` non-zero values.
fn is_flat(blocks: &[[i16; 16]], limit: usize) -> bool {
    blocks.iter().map(|b| b[1..].iter().filter(|&&l| l != 0).count()).sum::<usize>() <= limit
}

/// Chroma DC rounding errors passed between macroblocks, [U, V][two blocks].
type DcErrors = [[i8; 2]; 2];

/// Adds the errors diffused from above (`top`) and the left to the DCs of a
/// chroma plane's four blocks while quantizing them (CorrectDCValues); returns
/// the errors of the top-right, bottom-left and bottom-right blocks.
fn diffuse_dc(
    coeffs: &mut [[i16; 16]; 4],
    top: [i8; 2],
    left: [i8; 2],
    matrix: &quant::Matrix,
) -> [i32; 3] {
    let spread = |down: i32, right: i32| (DIFFUSION_DOWN * down + DIFFUSION_RIGHT * right) >> 3;
    let mut correct = |block: usize, adjust: i32| {
        let value = &mut coeffs[block][0];
        *value = (i32::from(*value) + adjust) as i16;
        matrix.quantize_dc(value)
    };
    let err0 = correct(0, spread(i32::from(top[0]), i32::from(left[0])));
    let err1 = correct(1, spread(i32::from(top[1]), err0));
    let err2 = correct(2, spread(err0, i32::from(left[1])));
    let err3 = correct(3, spread(err1, err2));
    [err1, err2, err3]
}

/// A chroma candidate: score, mode, levels and the DC errors it leaves.
type ChromaChoice = (u64, u8, [[i16; 16]; 8], [[i32; 3]; 2]);

/// Token counts per probability: (ones, total).
type Stats = [[[[(u32, u32); 11]; 3]; 8]; 4];

/// Where coefficient tokens go: to the bitstream or into statistics.
trait TokenSink {
    fn adaptive(&mut self, bit: bool, kind: usize, band: usize, context: usize, node: usize);
    fn fixed(&mut self, bit: bool, probability: u8);
}

struct Writer<'a> {
    encoder: &'a mut BoolEncoder,
    probs: &'a CoefProbs,
}

impl TokenSink for Writer<'_> {
    fn adaptive(&mut self, bit: bool, kind: usize, band: usize, context: usize, node: usize) {
        self.encoder.bit(bit, self.probs[kind][band][context][node]);
    }

    fn fixed(&mut self, bit: bool, probability: u8) {
        self.encoder.bit(bit, probability);
    }
}

impl TokenSink for Stats {
    fn adaptive(&mut self, bit: bool, kind: usize, band: usize, context: usize, node: usize) {
        let entry = &mut self[kind][band][context][node];
        entry.0 += u32::from(bit);
        entry.1 += 1;
    }

    fn fixed(&mut self, _bit: bool, _probability: u8) {}
}

/// Codes one block's levels from `first` (PutCoeffs); returns whether any
/// was non-zero.
fn put_coefficients(
    sink: &mut impl TokenSink,
    kind: usize,
    context: usize,
    first: usize,
    levels: &[i16; 16],
) -> bool {
    let last = (first..16).rev().find(|&n| levels[n] != 0);
    let mut band = BANDS[first];
    let mut context = context;
    sink.adaptive(last.is_some(), kind, band, context, 0);
    let Some(last) = last else { return false };
    let mut n = first;
    while n < 16 {
        let level = levels[n];
        n += 1;
        let magnitude = i32::from(level.unsigned_abs());
        sink.adaptive(magnitude != 0, kind, band, context, 1);
        if magnitude == 0 {
            band = BANDS[n];
            context = 0;
            continue;
        }
        sink.adaptive(magnitude > 1, kind, band, context, 2);
        if magnitude > 1 {
            put_large_level(sink, kind, band, context, magnitude);
        }
        sink.fixed(level < 0, 0x80);
        band = BANDS[n];
        context = if magnitude == 1 { 1 } else { 2 };
        if n == 16 {
            break;
        }
        sink.adaptive(n <= last, kind, band, context, 0);
        if n > last {
            break;
        }
    }
    true
}

fn put_large_level(sink: &mut impl TokenSink, kind: usize, band: usize, context: usize, v: i32) {
    let mut node = |bit: bool, index: usize| {
        sink.adaptive(bit, kind, band, context, index);
        bit
    };
    if !node(v > 4, 3) {
        if node(v != 2, 4) {
            node(v == 4, 5);
        }
        return;
    }
    if !node(v > 10, 6) {
        if !node(v > 6, 7) {
            sink.fixed(v == 6, 159);
        } else {
            sink.fixed(v >= 9, 165);
            sink.fixed(v & 1 == 0, 145);
        }
        return;
    }
    let (extra, base, probabilities) = if v < 19 {
        node(false, 8);
        node(false, 9);
        (3, 11, super::CAT3)
    } else if v < 35 {
        node(false, 8);
        node(true, 9);
        (4, 19, super::CAT4)
    } else if v < 67 {
        node(true, 8);
        node(false, 10);
        (5, 35, super::CAT5)
    } else {
        node(true, 8);
        node(true, 10);
        (11, 67, super::CAT6)
    };
    for (i, &probability) in probabilities.iter().enumerate() {
        sink.fixed(((v - base) >> (extra - 1 - i)) & 1 != 0, probability);
    }
}

/// Codes a macroblock's levels in bitstream order, updating the contexts.
fn put_macroblock(sink: &mut impl TokenSink, coded: &Coded, top: &mut NonZero, left: &mut NonZero) {
    let (first, ac_kind) = if coded.modes.is_i4x4 {
        (0, TYPE_I4)
    } else {
        let context = usize::from(top.0[8]) + usize::from(left.0[8]);
        let non_zero = put_coefficients(sink, TYPE_I16_DC, context, 0, &coded.y_dc);
        top.0[8] = non_zero;
        left.0[8] = non_zero;
        (1, TYPE_I16_AC)
    };
    for y in 0..4 {
        for x in 0..4 {
            let context = usize::from(top.0[x]) + usize::from(left.0[y]);
            let non_zero = put_coefficients(sink, ac_kind, context, first, &coded.y_ac[y * 4 + x]);
            top.0[x] = non_zero;
            left.0[y] = non_zero;
        }
    }
    for ch in [0, 2] {
        for y in 0..2 {
            for x in 0..2 {
                let context = usize::from(top.0[4 + ch + x]) + usize::from(left.0[4 + ch + y]);
                let block = &coded.uv[ch * 2 + y * 2 + x];
                let non_zero = put_coefficients(sink, TYPE_CHROMA, context, 0, block);
                top.0[4 + ch + x] = non_zero;
                left.0[4 + ch + y] = non_zero;
            }
        }
    }
}

/// New probabilities where they pay for their own update (FinalizeTokenProbas).
fn fit_probabilities(stats: &Stats, costs: &BitCosts) -> Box<CoefProbs> {
    let mut probs = Box::new(COEF_PROBS);
    let branch = |ones: u64, total: u64, p: u8| {
        ones * u64::from(costs.bit(true, p)) + (total - ones) * u64::from(costs.bit(false, p))
    };
    for (t, bands) in probs.iter_mut().enumerate() {
        for (b, contexts) in bands.iter_mut().enumerate() {
            for (c, nodes) in contexts.iter_mut().enumerate() {
                for (p, prob) in nodes.iter_mut().enumerate() {
                    let (ones, total) = stats[t][b][c][p];
                    let (ones, total) = (u64::from(ones), u64::from(total));
                    let fitted = if ones == 0 { 255 } else { (255 - ones * 255 / total) as u8 };
                    let update = COEF_UPDATE_PROBS[t][b][c][p];
                    let old = branch(ones, total, *prob) + u64::from(costs.bit(false, update));
                    let new =
                        branch(ones, total, fitted) + u64::from(costs.bit(true, update)) + 8 * 256;
                    if old > new {
                        *prob = fitted;
                    }
                }
            }
        }
    }
    probs
}

/// Encoder state shared by all macroblocks of one pass.
struct Encoder<'a> {
    frame: &'a YuvFrame,
    mb_w: usize,
    mb_h: usize,
    /// Parameters per segment; `segment_map` gives each macroblock's.
    segments: Vec<Params>,
    segment_map: Vec<u8>,
    costs: &'a BitCosts,
    i16_costs: [u32; 4],
    uv_costs: [u32; 4],
    i4_costs: Box<[[[u32; 10]; 10]; 10]>,
    probs: Box<CoefProbs>,
    level_costs: LevelCosts,
    stats: Box<Stats>,
    /// Largest DC step of blocky macroblocks per segment, which the filter
    /// must hide.
    max_edge: [u32; NUM_SEGMENTS],
    i4_header_budget: u32,
    /// Whether chroma DC errors are diffused.
    diffuse: bool,
}

/// The candidate being built for a macroblock.
struct Candidate {
    score: Score,
    coded_y_dc: [i16; 16],
    coded_y_ac: [[i16; 16]; 16],
}

impl Encoder<'_> {
    fn copy_source(&self, mb_x: usize, mb_y: usize, src: &mut [u8]) {
        let frame = self.frame;
        for j in 0..16 {
            let from = (mb_y * 16 + j) * frame.y_stride + mb_x * 16;
            src[Y_OFFSET + j * BPS..][..16].copy_from_slice(&frame.y[from..from + 16]);
        }
        for j in 0..8 {
            let from = (mb_y * 8 + j) * frame.uv_stride + mb_x * 8;
            src[U_OFFSET + j * BPS..][..8].copy_from_slice(&frame.u[from..from + 8]);
            src[V_OFFSET + j * BPS..][..8].copy_from_slice(&frame.v[from..from + 8]);
        }
    }

    /// Scores the four 16x16 modes (PickBestIntra16).
    fn pick_intra16(
        &self,
        params: &Params,
        src: &[u8],
        base: &[u8],
        edges: Edges,
        (top, left): (&NonZero, &NonZero),
    ) -> (u8, Candidate) {
        let flat_source =
            (0..16).all(|j| src[Y_OFFSET + j * BPS..][..16].iter().all(|&v| v == src[Y_OFFSET]));
        let mut best: Option<(u8, Candidate)> = None;
        for mode in I16_MODES {
            let mut work = base.to_vec();
            predict::predict_block(&mut work, Y_OFFSET, 16, mode, edges);
            let mut coeffs = [[0i16; 16]; 16];
            for (n, block) in coeffs.iter_mut().enumerate() {
                *block = forward_dct(src, &work, luma_block(n));
            }
            let mut dcs = forward_wht(&std::array::from_fn(|n| coeffs[n][0]));
            let y_dc = params.y2.quantize(&mut dcs, 0);
            let mut y_ac = [[0i16; 16]; 16];
            let mut flat = [0i16; 256];
            for (n, block) in coeffs.iter_mut().enumerate() {
                block[0] = 0;
                y_ac[n] = params.y1.quantize(block, 1);
                flat[n * 16..n * 16 + 16].copy_from_slice(block);
            }
            predict::transform_wht(&dcs, &mut flat);
            for n in 0..16 {
                predict::transform(&flat[n * 16..n * 16 + 16], &mut work, luma_block(n));
            }

            let mut score = Score {
                distortion: u64::from(sse(src, &work, Y_OFFSET, 16, 16)),
                header: u64::from(self.i16_costs[usize::from(mode)]),
                rate: u64::from(self.luma16_rate(&y_dc, &y_ac, top, left)),
                score: 0,
            };
            let texture = texture_distortion_16x16(src, &work, Y_OFFSET);
            let mut texture = mult_8b(params.texture_lambda, texture);
            if flat_source && is_flat(&y_ac, 0) {
                score.distortion *= 2;
                texture *= 2;
            }
            score.distortion += texture;
            score.finish(params.lambda_i16);
            if best.as_ref().is_none_or(|(_, b)| score.score < b.score.score) {
                let candidate = Candidate { score, coded_y_dc: y_dc, coded_y_ac: y_ac };
                best = Some((mode, candidate));
            }
        }
        let (mode, mut candidate) = best.expect("four modes were tried");
        candidate.score.finish(params.lambda_mode);
        (mode, candidate)
    }

    /// Notes the DC steps of a blocky 16x16 candidate (only DC coefficients,
    /// clearly distorted) so the loop filter can be made strong enough.
    fn note_blockiness(&mut self, segment: usize, candidate: &Candidate) {
        let dc = &candidate.coded_y_dc;
        let blocky = y_ac_is_empty(&candidate.coded_y_ac) && dc.iter().any(|&l| l != 0);
        let threshold = MIN_BLOCKY_DISTORTION * self.segments[segment].y1.q[0];
        if blocky && candidate.score.distortion > u64::from(threshold) {
            let steps = [1, 2, 4].map(|n| u32::from(dc[n].unsigned_abs()));
            let edge = &mut self.max_edge[segment];
            *edge = (*edge).max(steps.into_iter().max().unwrap_or(0));
        }
    }

    fn luma16_rate(
        &self,
        y_dc: &[i16; 16],
        y_ac: &[[i16; 16]; 16],
        top: &NonZero,
        left: &NonZero,
    ) -> u32 {
        let (costs, probs, levels) = (self.costs, &*self.probs, &self.level_costs);
        let context = usize::from(top.0[8]) + usize::from(left.0[8]);
        let mut rate = levels.residual(costs, probs, TYPE_I16_DC, context, 0, y_dc);
        let (mut top, mut left) = (top.0, left.0);
        for y in 0..4 {
            for x in 0..4 {
                let block = &y_ac[y * 4 + x];
                let context = usize::from(top[x]) + usize::from(left[y]);
                rate += levels.residual(costs, probs, TYPE_I16_AC, context, 1, block);
                let non_zero = block.iter().any(|&l| l != 0);
                top[x] = non_zero;
                left[y] = non_zero;
            }
        }
        rate
    }

    /// Scores 4x4 prediction (PickBestIntra4); None when it cannot beat
    /// `to_beat` or would use too many header bits.
    fn pick_intra4(
        &self,
        params: &Params,
        src: &[u8],
        base: &[u8],
        to_beat: u64,
        (top, left): (&NonZero, &NonZero),
        (top_modes, left_modes): (&[u8], &[u8; 4]),
    ) -> Option<([u8; 16], Candidate)> {
        let (costs, probs, levels) = (self.costs, &*self.probs, &self.level_costs);
        let mut total = Score { header: u64::from(I4_FLAG_COST), ..Score::default() };
        total.finish(params.lambda_mode);
        let mut work = base.to_vec();
        let mut modes = [0u8; 16];
        let mut y_ac = [[0i16; 16]; 16];
        let (mut top_nz, mut left_nz) = (top.0, left.0);
        let mut header_bits = 0;
        for n in 0..16 {
            let (x, y) = (n % 4, n / 4);
            let at = luma_block(n);
            let above = if y == 0 { top_modes[x] } else { modes[n - 4] };
            let before = if x == 0 { left_modes[y] } else { modes[n - 1] };
            let mode_costs = &self.i4_costs[usize::from(above)][usize::from(before)];
            let context = usize::from(top_nz[x]) + usize::from(left_nz[y]);
            let mut best: Option<(u8, Score, [i16; 16], [u8; 16])> = None;
            for mode in 0..10u8 {
                predict::predict_4x4(&mut work, at, mode);
                let mut coeffs = forward_dct(src, &work, at);
                let block_levels = params.y1.quantize(&mut coeffs, 0);
                predict::transform(&coeffs, &mut work, at);
                let texture = texture_distortion_4x4(src, &work, at);
                let mut score = Score {
                    distortion: u64::from(sse(src, &work, at, 4, 4))
                        + mult_8b(params.texture_lambda, texture),
                    header: u64::from(mode_costs[usize::from(mode)]),
                    rate: if mode > 0 && is_flat(&[block_levels], FLAT_I4_LIMIT) {
                        u64::from(FLATNESS_PENALTY)
                    } else {
                        0
                    },
                    score: 0,
                };
                score.finish(params.lambda_i4);
                if best.as_ref().is_some_and(|b| score.score >= b.1.score) {
                    continue;
                }
                score.rate +=
                    u64::from(levels.residual(costs, probs, TYPE_I4, context, 0, &block_levels));
                score.finish(params.lambda_i4);
                if best.as_ref().is_none_or(|b| score.score < b.1.score) {
                    let mut pixels = [0u8; 16];
                    for row in 0..4 {
                        pixels[row * 4..row * 4 + 4]
                            .copy_from_slice(&work[at + row * BPS..at + row * BPS + 4]);
                    }
                    best = Some((mode, score, block_levels, pixels));
                }
            }
            let (mode, mut score, block_levels, pixels) = best.expect("ten modes were tried");
            for row in 0..4 {
                work[at + row * BPS..at + row * BPS + 4]
                    .copy_from_slice(&pixels[row * 4..row * 4 + 4]);
            }
            score.finish(params.lambda_mode);
            total.add(&score);
            if total.score >= to_beat {
                return None;
            }
            header_bits += score.header as u32;
            if header_bits > self.i4_header_budget {
                return None;
            }
            modes[n] = mode;
            y_ac[n] = block_levels;
            let non_zero = block_levels.iter().any(|&l| l != 0);
            top_nz[x] = non_zero;
            left_nz[y] = non_zero;
        }
        Some((modes, Candidate { score: total, coded_y_dc: [0; 16], coded_y_ac: y_ac }))
    }

    /// Scores the four chroma modes (PickBestUV).
    fn pick_chroma(
        &self,
        params: &Params,
        src: &[u8],
        base: &[u8],
        edges: Edges,
        (top, left): (&NonZero, &NonZero),
        diffusion: Option<(&DcErrors, &DcErrors)>,
    ) -> (u8, [[i16; 16]; 8], [[i32; 3]; 2]) {
        let (costs, probs, levels) = (self.costs, &*self.probs, &self.level_costs);
        let mut best: Option<ChromaChoice> = None;
        for mode in I16_MODES {
            let mut work = base.to_vec();
            let mut uv = [[0i16; 16]; 8];
            let mut errors = [[0; 3]; 2];
            for (plane, offset) in [U_OFFSET, V_OFFSET].into_iter().enumerate() {
                predict::predict_block(&mut work, offset, 8, mode, edges);
                let mut coeffs: [[i16; 16]; 4] =
                    std::array::from_fn(|b| forward_dct(src, &work, offset + CHROMA_BLOCKS[b]));
                if let Some((top_errors, left_errors)) = diffusion {
                    let (t, l) = (top_errors[plane], left_errors[plane]);
                    errors[plane] = diffuse_dc(&mut coeffs, t, l, &params.uv);
                }
                for (b, block) in coeffs.iter_mut().enumerate() {
                    uv[plane * 4 + b] = params.uv.quantize(block, 0);
                    predict::transform(block, &mut work, offset + CHROMA_BLOCKS[b]);
                }
            }
            let mut rate = 0;
            let (mut top_nz, mut left_nz) = (top.0, left.0);
            for ch in [0, 2] {
                for y in 0..2 {
                    for x in 0..2 {
                        let block = &uv[ch * 2 + y * 2 + x];
                        let context =
                            usize::from(top_nz[4 + ch + x]) + usize::from(left_nz[4 + ch + y]);
                        rate += levels.residual(costs, probs, TYPE_CHROMA, context, 0, block);
                        let non_zero = block.iter().any(|&l| l != 0);
                        top_nz[4 + ch + x] = non_zero;
                        left_nz[4 + ch + y] = non_zero;
                    }
                }
            }
            if mode != DC_PRED && is_flat(&uv, FLAT_UV_LIMIT) {
                rate += FLATNESS_PENALTY * 8;
            }
            let mut score = Score {
                distortion: u64::from(
                    sse(src, &work, U_OFFSET, 8, 8) + sse(src, &work, V_OFFSET, 8, 8),
                ),
                rate: u64::from(rate),
                header: u64::from(self.uv_costs[usize::from(mode)]),
                score: 0,
            };
            score.finish(params.lambda_uv);
            if best.as_ref().is_none_or(|b| score.score < b.0) {
                best = Some((score.score, mode, uv, errors));
            }
        }
        let (_, mode, uv, errors) = best.expect("four modes were tried");
        (mode, uv, errors)
    }

    /// Chooses modes and levels for the macroblock whose borders are in `scratch`.
    fn decide(
        &mut self,
        (mb_x, mb_y): (usize, usize),
        scratch: &[u8],
        neighbours: (&NonZero, &NonZero),
        mode_context: (&[u8], &[u8; 4]),
        diffusion: Option<(&mut DcErrors, &mut DcErrors)>,
    ) -> Coded {
        let mut src = vec![0u8; SCRATCH_SIZE];
        self.copy_source(mb_x, mb_y, &mut src);
        let edges = Edges::at(mb_x, mb_y);
        let segment = usize::from(self.segment_map[mb_y * self.mb_w + mb_x]);
        let params = &self.segments[segment];
        let (i16_mode, i16) = self.pick_intra16(params, &src, scratch, edges, neighbours);
        let i4 = if self.i4_header_budget > 0 {
            self.pick_intra4(params, &src, scratch, i16.score.score, neighbours, mode_context)
        } else {
            None
        };
        let errors_in = diffusion.as_ref().map(|(top, left)| (&**top, &**left));
        let (uv_mode, uv, errors) =
            self.pick_chroma(params, &src, scratch, edges, neighbours, errors_in);
        if let Some((top, left)) = diffusion {
            for plane in 0..2 {
                let [right, below, corner] = errors[plane];
                let three_quarters = (3 * corner) >> 2;
                left[plane] = [right as i8, three_quarters as i8];
                top[plane] = [below as i8, (corner - three_quarters) as i8];
            }
        }
        self.note_blockiness(segment, &i16);

        let mut modes = BlockModes { segment, uv_mode, ..BlockModes::default() };
        let (y_dc, y_ac) = match i4 {
            Some((i4_modes, candidate)) => {
                modes.is_i4x4 = true;
                modes.modes = i4_modes;
                (candidate.coded_y_dc, candidate.coded_y_ac)
            }
            None => {
                modes.modes[0] = i16_mode;
                (i16.coded_y_dc, i16.coded_y_ac)
            }
        };
        Coded { modes, y_dc, y_ac, uv }
    }

    /// The dequantized residuals the decoder will see for `coded`.
    fn residuals(&self, coded: &Coded) -> Residuals {
        let params = &self.segments[coded.modes.segment];
        let mut out = Residuals { coeffs: [0; 384], non_zero_y: 0, non_zero_uv: 0 };
        let dequantize = |levels: &[i16; 16], matrix: &quant::Matrix, block: &mut [i16]| {
            for (n, &level) in levels.iter().enumerate() {
                let j = super::ZIGZAG[n];
                block[j] = (i32::from(level) * matrix.q[j] as i32) as i16;
            }
        };
        for (n, levels) in coded.y_ac.iter().enumerate() {
            dequantize(levels, &params.y1, &mut out.coeffs[n * 16..n * 16 + 16]);
        }
        if !coded.modes.is_i4x4 {
            let mut dcs = [0i16; 16];
            dequantize(&coded.y_dc, &params.y2, &mut dcs);
            let mut flat = [0i16; 256];
            predict::transform_wht(&dcs, &mut flat);
            for n in 0..16 {
                out.coeffs[n * 16] = flat[n * 16];
            }
        }
        for (b, levels) in coded.uv.iter().enumerate() {
            let start = 256 + b * 16;
            dequantize(levels, &params.uv, &mut out.coeffs[start..start + 16]);
        }
        for n in 0..16 {
            if out.coeffs[n * 16..n * 16 + 16].iter().any(|&c| c != 0) {
                out.non_zero_y |= 3 << (30 - 2 * n);
            }
        }
        for (plane, shift) in [(0, 0), (1, 8)] {
            let start = 256 + plane * 64;
            if out.coeffs[start..start + 64].iter().any(|&c| c != 0) {
                out.non_zero_uv |= 0xff << shift;
            }
        }
        out
    }

    /// Codes every macroblock, refitting probabilities as statistics grow.
    fn run(&mut self) -> Vec<Coded> {
        let (mb_w, mb_h) = (self.mb_w, self.mb_h);
        let refit_interval = ((mb_w * mb_h) >> 3).max(MIN_REFIT_INTERVAL);
        let mut until_refit = refit_interval;
        let mut scratch = vec![0u8; SCRATCH_SIZE];
        let mut top_samples = vec![[0u8; 32]; mb_w];
        let mut top_nz = vec![NonZero::default(); mb_w];
        let mut top_modes = vec![DC_PRED; 4 * mb_w];
        let mut top_errors = vec![DcErrors::default(); mb_w];
        let mut coded = Vec::with_capacity(mb_w * mb_h);
        for mb_y in 0..mb_h {
            super::start_row(&mut scratch, mb_y);
            let mut left_nz = NonZero::default();
            let mut left_modes = [DC_PRED; 4];
            let mut left_errors = DcErrors::default();
            for mb_x in 0..mb_w {
                if until_refit == 0 {
                    self.probs = fit_probabilities(&self.stats, self.costs);
                    self.level_costs.update(self.costs, &self.probs);
                    until_refit = refit_interval;
                }
                until_refit -= 1;
                super::load_borders(&mut scratch, &top_samples, (mb_x, mb_y), mb_w);
                let modes_above = &top_modes[4 * mb_x..4 * mb_x + 4];
                let diffusion = self.diffuse.then_some((&mut top_errors[mb_x], &mut left_errors));
                let block = self.decide(
                    (mb_x, mb_y),
                    &scratch,
                    (&top_nz[mb_x], &left_nz),
                    (modes_above, &left_modes),
                    diffusion,
                );
                put_macroblock(&mut *self.stats, &block, &mut top_nz[mb_x], &mut left_nz);

                let residuals = self.residuals(&block);
                super::predict_and_add(&mut scratch, (mb_x, mb_y), &block.modes, &residuals);
                if mb_y + 1 < mb_h {
                    super::save_bottom(&scratch, &mut top_samples[mb_x]);
                }
                let modes = &block.modes;
                if modes.is_i4x4 {
                    for x in 0..4 {
                        top_modes[4 * mb_x + x] = modes.modes[12 + x];
                    }
                    for (y, left) in left_modes.iter_mut().enumerate() {
                        *left = modes.modes[4 * y + 3];
                    }
                } else {
                    top_modes[4 * mb_x..4 * mb_x + 4].fill(modes.modes[0]);
                    left_modes.fill(modes.modes[0]);
                }
                coded.push(block);
            }
        }
        coded
    }
}

fn y_ac_is_empty(blocks: &[[i16; 16]; 16]) -> bool {
    blocks.iter().all(|block| block.iter().all(|&l| l == 0))
}

/// The segment layout written in the frame header.
struct SegmentHeader {
    /// Absolute quantizer and filter level per segment.
    quantizer: [i32; NUM_SEGMENTS],
    filter_level: [i32; NUM_SEGMENTS],
    /// Probabilities of the segment-id tree, when ids are coded per macroblock.
    probs: Option<[u8; 3]>,
}

fn tree_probability(a: usize, b: usize) -> u8 {
    let total = a + b;
    (255 * a + total / 2).checked_div(total).map_or(255, |p| p as u8)
}

/// The first partition: frame header, probabilities and modes.
fn first_partition(
    params: &Params,
    segments: Option<&SegmentHeader>,
    filter_level: i32,
    probs: &CoefProbs,
    coded: &[Coded],
    mb_w: usize,
) -> Vec<u8> {
    let mut out = BoolEncoder::new();
    out.flag(false); // colour space
    out.flag(false); // clamping
    if out.flag(segments.is_some())
        && let Some(header) = segments
    {
        out.flag(header.probs.is_some());
        out.flag(true); // segment values follow
        out.flag(true); // as absolute values
        header.quantizer.iter().for_each(|&q| out.optional_signed(q, 7));
        header.filter_level.iter().for_each(|&f| out.optional_signed(f, 6));
        for p in header.probs.iter().flatten() {
            if out.flag(*p != 255) {
                out.literal(u32::from(*p), 8);
            }
        }
    }
    out.flag(false); // normal loop filter
    out.literal(filter_level as u32, 6);
    out.literal(0, 3); // sharpness
    out.flag(false); // no filter deltas
    out.literal(0, 2); // one token partition
    out.literal(params.index as u32, 7);
    out.optional_signed(0, 4); // y1 DC
    out.optional_signed(0, 4); // y2 DC
    out.optional_signed(0, 4); // y2 AC
    out.optional_signed(params.uv_dc_delta, 4);
    out.optional_signed(params.uv_ac_delta, 4);
    out.flag(false); // keep the probabilities only for this frame
    for (t, bands) in probs.iter().enumerate() {
        for (b, contexts) in bands.iter().enumerate() {
            for (c, nodes) in contexts.iter().enumerate() {
                for (p, &prob) in nodes.iter().enumerate() {
                    if out.bit(prob != COEF_PROBS[t][b][c][p], COEF_UPDATE_PROBS[t][b][c][p]) {
                        out.literal(u32::from(prob), 8);
                    }
                }
            }
        }
    }
    out.flag(false); // no skip flags

    let segment_probs = segments.and_then(|header| header.probs);
    let mut top_modes = vec![DC_PRED; 4 * mb_w];
    for row in coded.chunks(mb_w) {
        let mut left_modes = [DC_PRED; 4];
        for (mb_x, block) in row.iter().enumerate() {
            let modes = &block.modes;
            if let Some(p) = segment_probs {
                let segment = modes.segment;
                if out.bit(segment >= 2, p[0]) {
                    out.bit(segment & 1 != 0, p[2]);
                } else {
                    out.bit(segment & 1 != 0, p[1]);
                }
            }
            let top = &mut top_modes[4 * mb_x..4 * mb_x + 4];
            if out.bit(!modes.is_i4x4, 145) {
                let mode = modes.modes[0];
                if out.bit(mode == TM_PRED || mode == H_PRED, 156) {
                    out.bit(mode == TM_PRED, 128);
                } else {
                    out.bit(mode == V_PRED, 163);
                }
                top.fill(mode);
                left_modes.fill(mode);
            } else {
                for (y, left) in left_modes.iter_mut().enumerate() {
                    for (x, above) in top.iter_mut().enumerate() {
                        let mode = modes.modes[4 * y + x];
                        let p = &BMODE_PROBS[usize::from(*above)][usize::from(*left)];
                        for &(index, bit) in cost::intra4_mode_path(mode) {
                            out.bit(bit, p[index]);
                        }
                        *above = mode;
                        *left = mode;
                    }
                }
            }
            let uv = modes.uv_mode;
            if out.bit(uv != DC_PRED, 142) && out.bit(uv != V_PRED, 114) {
                out.bit(uv != H_PRED, 183);
            }
        }
    }
    out.finish()
}

/// Parameters per segment, merging segments that came out identical; returns
/// them with the segment map rewritten to match.
fn segment_params(frame: &YuvFrame, quality: u8) -> (Vec<Params>, Vec<u8>) {
    let analysis = analysis::analyse(frame);
    let mut params: Vec<Params> = Vec::new();
    let mut remap = [0u8; NUM_SEGMENTS];
    for (k, slot) in remap.iter_mut().enumerate() {
        let candidate =
            Params::new(quality, analysis.alpha[k], analysis.beta[k], analysis.uv_ac_delta);
        let same =
            |p: &Params| p.index == candidate.index && p.filter_level == candidate.filter_level;
        *slot = match params.iter().position(same) {
            Some(existing) => existing as u8,
            None => {
                params.push(candidate);
                (params.len() - 1) as u8
            }
        };
    }
    let map = analysis.map.iter().map(|&s| remap[usize::from(s)]).collect();
    (params, map)
}

/// Encodes `frame` at `quality` (0..=100) into a VP8 chunk payload. The
/// planes must cover whole macroblocks.
pub fn encode(frame: &YuvFrame, quality: u8) -> Result<Vec<u8>, String> {
    let (mb_w, mb_h) = (frame.width.div_ceil(16), frame.height.div_ceil(16));
    let costs = BitCosts::new();
    let (segments, mut segment_map) = segment_params(frame, quality);
    let mut counts = [0usize; NUM_SEGMENTS];
    segment_map.iter().for_each(|&s| counts[usize::from(s)] += 1);
    let tree = [
        tree_probability(counts[0] + counts[1], counts[2] + counts[3]),
        tree_probability(counts[0], counts[1]),
        tree_probability(counts[2], counts[3]),
    ];
    let code_map = segments.len() > 1 && tree.iter().any(|&p| p != 255);
    if !code_map {
        segment_map.fill(0);
    }
    let mut i4_header_budget = I4_HEADER_BUDGET;
    loop {
        let mut encoder = Encoder {
            frame,
            mb_w,
            mb_h,
            segments: segments.clone(),
            segment_map: segment_map.clone(),
            i16_costs: cost::intra16_mode_costs(&costs),
            uv_costs: cost::chroma_mode_costs(&costs),
            i4_costs: cost::intra4_mode_costs(&costs),
            costs: &costs,
            probs: Box::new(COEF_PROBS),
            level_costs: LevelCosts::new(&costs, &COEF_PROBS),
            stats: Box::new([[[[(0, 0); 11]; 3]; 8]; 4]),
            max_edge: [0; NUM_SEGMENTS],
            i4_header_budget,
            diffuse: quality <= DIFFUSION_QUALITY,
        };
        let coded = encoder.run();
        let probs = fit_probabilities(&encoder.stats, &costs);
        let levels: Vec<i32> = (0..segments.len())
            .map(|s| segments[s].final_filter_level(encoder.max_edge[s]))
            .collect();
        let filter_level = levels.iter().copied().max().unwrap_or(0);
        let header = (segments.len() > 1).then(|| {
            let last = segments.len() - 1;
            SegmentHeader {
                quantizer: std::array::from_fn(|s| segments[s.min(last)].index),
                filter_level: std::array::from_fn(|s| levels[s.min(last)]),
                probs: code_map.then_some(tree),
            }
        });
        let first =
            first_partition(&segments[0], header.as_ref(), filter_level, &probs, &coded, mb_w);
        if first.len() > MAX_FIRST_PARTITION {
            if i4_header_budget == 0 {
                return Err("the image is too large for lossy WebP".into());
            }
            i4_header_budget /= 2;
            continue;
        }

        let mut tokens = BoolEncoder::new();
        let mut writer = Writer { encoder: &mut tokens, probs: &probs };
        let mut top_nz = vec![NonZero::default(); mb_w];
        for row in coded.chunks(mb_w) {
            let mut left_nz = NonZero::default();
            for (mb_x, block) in row.iter().enumerate() {
                put_macroblock(&mut writer, block, &mut top_nz[mb_x], &mut left_nz);
            }
        }
        let tokens = tokens.finish();

        let tag = (1 << 4) | ((first.len() as u32) << 5); // keyframe, shown
        let mut out = Vec::with_capacity(10 + first.len() + tokens.len());
        out.extend_from_slice(&tag.to_le_bytes()[..3]);
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(&(frame.width as u16).to_le_bytes());
        out.extend_from_slice(&(frame.height as u16).to_le_bytes());
        out.extend_from_slice(&first);
        out.extend_from_slice(&tokens);
        return Ok(out);
    }
}
