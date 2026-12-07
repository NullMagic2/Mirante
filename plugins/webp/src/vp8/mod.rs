//! Module: mirante_format_webp::vp8
//! Purpose: Decodes a VP8 keyframe (the lossy WebP bitstream) into Y, U and
//! V planes.
//! Created: 2026-12-07
//! Architecture: Ported from libwebp's dec/vp8_dec.c, tree_dec.c,
//! quant_dec.c and frame_dec.c (BSD-3-Clause). Each macroblock row parses its
//! modes from the first partition and its coefficients from a token
//! partition, then reconstructs into whole-frame planes; the loop filter runs
//! over the finished frame. Dithering, an output option, is not implemented.

mod bool_decoder;
pub mod encode;
mod filter;
mod predict;
mod tables;

use bool_decoder::BoolDecoder;
use filter::{FilterInfo, Plane};
use mirante_core::DecodeError;
use predict::{BPS, Edges, SCRATCH_SIZE, U_OFFSET, V_OFFSET, Y_OFFSET};
use tables::{BMODE_PROBS, COEF_PROBS, COEF_UPDATE_PROBS};

/// A decoded frame. The planes cover whole macroblocks; only the top-left
/// `width` x `height` (half that, rounded up, for chroma) is picture.
pub struct YuvFrame {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub y_stride: usize,
    pub uv_stride: usize,
}

const NUM_SEGMENTS: usize = 4;

fn corrupt(reason: &str) -> DecodeError {
    DecodeError::corrupt(format!("WebP: {reason}"))
}

/// Reads the frame size from a VP8 chunk without decoding it.
pub fn dimensions(data: &[u8]) -> Result<(usize, usize), DecodeError> {
    if data.len() < 10 {
        return Err(corrupt("VP8 header is truncated"));
    }
    if data[3..6] != [0x9d, 0x01, 0x2a] {
        return Err(corrupt("VP8 start code is missing"));
    }
    let width = usize::from(u16::from_le_bytes([data[6], data[7]]) & 0x3fff);
    let height = usize::from(u16::from_le_bytes([data[8], data[9]]) & 0x3fff);
    Ok((width, height))
}

#[derive(Default)]
struct Segmentation {
    enabled: bool,
    update_map: bool,
    absolute: bool,
    quantizer: [i32; NUM_SEGMENTS],
    filter_strength: [i32; NUM_SEGMENTS],
    probs: [u8; 3],
}

#[derive(Default)]
struct FilterHeader {
    simple: bool,
    level: i32,
    sharpness: i32,
    use_deltas: bool,
    ref_delta: i32,
    mode_delta: i32,
}

/// Dequantisation factors for DC (index 0) and AC coefficients.
#[derive(Clone, Copy, Default)]
struct Quant {
    y1: [i32; 2],
    y2: [i32; 2],
    uv: [i32; 2],
}

/// Coefficient probabilities indexed [type][band][context][node].
type CoefProbs = [[[[u8; 11]; 3]; 8]; 4];

/// The band each coefficient position falls in; position 16 is a sentinel.
const BANDS: [usize; 17] = [0, 1, 2, 3, 6, 4, 5, 6, 6, 6, 6, 6, 6, 6, 6, 7, 0];
const ZIGZAG: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];
const CAT3: &[u8] = &[173, 148, 140];
const CAT4: &[u8] = &[176, 155, 140, 135];
const CAT5: &[u8] = &[180, 157, 141, 134, 130];
const CAT6: &[u8] = &[254, 254, 243, 230, 196, 177, 153, 140, 133, 130, 129];

/// Coefficient types.
const TYPE_I16_AC: usize = 0;
const TYPE_I16_DC: usize = 1;
const TYPE_CHROMA: usize = 2;
const TYPE_I4: usize = 3;

static DC_TABLE: [u8; 128] = [
    4, 5, 6, 7, 8, 9, 10, 10, 11, 12, 13, 14, 15, 16, 17, 17, 18, 19, 20, 20, 21, 21, 22, 22, 23,
    23, 24, 25, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 37, 38, 39, 40, 41, 42, 43, 44,
    45, 46, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67,
    68, 69, 70, 71, 72, 73, 74, 75, 76, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 91,
    93, 95, 96, 98, 100, 101, 102, 104, 106, 108, 110, 112, 114, 116, 118, 122, 124, 126, 128, 130,
    132, 134, 136, 138, 140, 143, 145, 148, 151, 154, 157,
];

static AC_TABLE: [u16; 128] = [
    4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28,
    29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52,
    53, 54, 55, 56, 57, 58, 60, 62, 64, 66, 68, 70, 72, 74, 76, 78, 80, 82, 84, 86, 88, 90, 92, 94,
    96, 98, 100, 102, 104, 106, 108, 110, 112, 114, 116, 119, 122, 125, 128, 131, 134, 137, 140,
    143, 146, 149, 152, 155, 158, 161, 164, 167, 170, 173, 177, 181, 185, 189, 193, 197, 201, 205,
    209, 213, 217, 221, 225, 229, 234, 239, 245, 249, 254, 259, 264, 269, 274, 279, 284,
];

/// What the first partition says about one macroblock.
#[derive(Clone, Copy, Default)]
struct BlockModes {
    segment: usize,
    skip: bool,
    is_i4x4: bool,
    /// The 16x16 mode in entry 0, or the sixteen 4x4 modes.
    modes: [u8; 16],
    uv_mode: u8,
}

/// Parsed residuals of one macroblock: 16 luma, 4 U and 4 V blocks.
struct Residuals {
    coeffs: [i16; 384],
    /// Two bits per luma block, most significant first: 0 none, 1 DC only,
    /// 2 up to the third zigzag coefficient, 3 more.
    non_zero_y: u32,
    /// The same for chroma: U in bits 0..8, V in bits 8..16.
    non_zero_uv: u32,
}

/// Non-zero flags of the blocks along a macroblock edge: 4 luma bits and
/// 2 bits each for U and V, plus the second-order DC flag.
#[derive(Clone, Copy, Default)]
struct NonZero {
    flags: u8,
    dc: bool,
}

struct Header<'a> {
    width: usize,
    height: usize,
    mb_w: usize,
    mb_h: usize,
    segmentation: Segmentation,
    filter: FilterHeader,
    quant: [Quant; NUM_SEGMENTS],
    probs: Box<CoefProbs>,
    skip_prob: Option<u8>,
    modes: BoolDecoder<'a>,
    partitions: Vec<BoolDecoder<'a>>,
}

/// Decodes the VP8 chunk payload `data`.
pub fn decode(data: &[u8]) -> Result<YuvFrame, DecodeError> {
    let mut header = parse_header(data)?;
    DecodeError::check_size(header.width as u32, header.height as u32)?;
    let (mb_w, mb_h) = (header.mb_w, header.mb_h);
    let y_stride = mb_w * 16;
    let uv_stride = mb_w * 8;
    let mut frame = YuvFrame {
        width: header.width,
        height: header.height,
        y: vec![0; y_stride * mb_h * 16],
        u: vec![0; uv_stride * mb_h * 8],
        v: vec![0; uv_stride * mb_h * 8],
        y_stride,
        uv_stride,
    };
    let strengths = filter_strengths(&header);
    let filter_type = match (header.filter.level, header.filter.simple) {
        (0, _) => None,
        (_, simple) => Some(simple),
    };
    let mut filter_info = vec![FilterInfo::default(); mb_w * mb_h];

    let mut top_nz = vec![NonZero::default(); mb_w];
    let mut top_modes = vec![predict::DC_PRED; 4 * mb_w];
    // The unfiltered bottom row of the macroblock row above: 16 Y, 8 U, 8 V.
    let mut top_samples = vec![[0u8; 32]; mb_w];
    let mut scratch = vec![0u8; SCRATCH_SIZE];
    let mut row_modes = vec![BlockModes::default(); mb_w];
    let mut residuals = Residuals { coeffs: [0; 384], non_zero_y: 0, non_zero_uv: 0 };
    let partition_count = header.partitions.len();

    for mb_y in 0..mb_h {
        let mut left_modes = [predict::DC_PRED; 4];
        for (mb_x, modes) in row_modes.iter_mut().enumerate() {
            *modes =
                parse_modes(&mut header, &mut top_modes[4 * mb_x..4 * mb_x + 4], &mut left_modes);
        }
        if header.modes.eof() {
            return Err(corrupt("the first VP8 partition ends early"));
        }
        let mut left_nz = NonZero::default();
        start_row(&mut scratch, mb_y);
        for mb_x in 0..mb_w {
            let modes = row_modes[mb_x];
            let token_index = mb_y & (partition_count - 1);
            let skip = if header.skip_prob.is_some() && modes.skip {
                left_nz.flags = 0;
                top_nz[mb_x].flags = 0;
                if !modes.is_i4x4 {
                    left_nz.dc = false;
                    top_nz[mb_x].dc = false;
                }
                residuals.non_zero_y = 0;
                residuals.non_zero_uv = 0;
                true
            } else {
                let quant = &header.quant[modes.segment];
                let tokens = &mut header.partitions[token_index];
                parse_residuals(
                    tokens,
                    &header.probs,
                    quant,
                    modes.is_i4x4,
                    (&mut top_nz[mb_x], &mut left_nz),
                    &mut residuals,
                )
            };
            if header.partitions[token_index].eof() {
                return Err(corrupt("a VP8 token partition ends early"));
            }
            if filter_type.is_some() {
                let mut info = strengths[modes.segment][usize::from(modes.is_i4x4)];
                info.inner |= !skip;
                filter_info[mb_y * mb_w + mb_x] = info;
            }
            reconstruct(
                &mut scratch,
                &mut top_samples,
                (mb_x, mb_y),
                (mb_w, mb_h),
                &modes,
                &residuals,
            );
            store(&scratch, &mut frame, mb_x, mb_y);
        }
    }

    if let Some(simple) = filter_type {
        apply_loop_filter(&mut frame, &filter_info, mb_w, mb_h, simple);
    }
    Ok(frame)
}

fn parse_header(data: &[u8]) -> Result<Header<'_>, DecodeError> {
    let (width, height) = dimensions(data)?;
    let bits = u32::from(data[0]) | u32::from(data[1]) << 8 | u32::from(data[2]) << 16;
    if bits & 1 != 0 {
        return Err(DecodeError::unsupported("WebP: VP8 interframes"));
    }
    if (bits >> 1) & 7 > 3 {
        return Err(corrupt("unknown VP8 profile"));
    }
    if (bits >> 4) & 1 == 0 {
        return Err(DecodeError::unsupported("WebP: invisible VP8 frame"));
    }
    if width == 0 || height == 0 {
        return Err(corrupt("VP8 frame has no pixels"));
    }
    let partition_length = (bits >> 5) as usize;
    let rest = &data[10..];
    if partition_length > rest.len() {
        return Err(corrupt("bad VP8 partition length"));
    }
    let (first, tokens) = rest.split_at(partition_length);
    let mut modes = BoolDecoder::new(first);
    let _colour_space = modes.bit(0x80);
    let _clamping = modes.bit(0x80);

    let mut segmentation = Segmentation { absolute: true, probs: [255; 3], ..Default::default() };
    segmentation.enabled = modes.bit(0x80);
    if segmentation.enabled {
        segmentation.update_map = modes.bit(0x80);
        if modes.bit(0x80) {
            segmentation.absolute = modes.bit(0x80);
            for value in &mut segmentation.quantizer {
                *value = modes.optional_signed(7);
            }
            for value in &mut segmentation.filter_strength {
                *value = modes.optional_signed(6);
            }
        }
        if segmentation.update_map {
            for prob in &mut segmentation.probs {
                *prob = if modes.bit(0x80) { modes.literal(8) as u8 } else { 255 };
            }
        }
    }

    let mut filter = FilterHeader {
        simple: modes.bit(0x80),
        level: modes.literal(6) as i32,
        sharpness: modes.literal(3) as i32,
        use_deltas: modes.bit(0x80),
        ..Default::default()
    };
    if filter.use_deltas && modes.bit(0x80) {
        // Keyframes use only the intra reference delta and the 4x4 mode delta.
        for index in 0..4 {
            if modes.bit(0x80) {
                let value = modes.signed_literal(6);
                if index == 0 {
                    filter.ref_delta = value;
                }
            }
        }
        for index in 0..4 {
            if modes.bit(0x80) {
                let value = modes.signed_literal(6);
                if index == 0 {
                    filter.mode_delta = value;
                }
            }
        }
    }
    if modes.eof() {
        return Err(corrupt("VP8 frame header is truncated"));
    }

    let partitions = split_partitions(&mut modes, tokens)?;
    let quant = parse_quant(&mut modes, &segmentation);
    let _refresh_probabilities = modes.bit(0x80);
    let mut probs = Box::new(COEF_PROBS);
    for (t, bands) in probs.iter_mut().enumerate() {
        for (b, contexts) in bands.iter_mut().enumerate() {
            for (c, nodes) in contexts.iter_mut().enumerate() {
                for (p, prob) in nodes.iter_mut().enumerate() {
                    if modes.bit(COEF_UPDATE_PROBS[t][b][c][p]) {
                        *prob = modes.literal(8) as u8;
                    }
                }
            }
        }
    }
    let skip_prob = modes.bit(0x80).then(|| modes.literal(8) as u8);
    Ok(Header {
        width,
        height,
        mb_w: width.div_ceil(16),
        mb_h: height.div_ceil(16),
        segmentation,
        filter,
        quant,
        probs,
        skip_prob,
        modes,
        partitions,
    })
}

fn split_partitions<'a>(
    modes: &mut BoolDecoder<'_>,
    data: &'a [u8],
) -> Result<Vec<BoolDecoder<'a>>, DecodeError> {
    let count = 1usize << modes.literal(2);
    let last = count - 1;
    if data.len() < 3 * last {
        return Err(corrupt("VP8 partition table is truncated"));
    }
    let (sizes, mut rest) = data.split_at(3 * last);
    let mut partitions = Vec::with_capacity(count);
    for size in sizes.chunks_exact(3) {
        let size = (usize::from(size[0]) | usize::from(size[1]) << 8 | usize::from(size[2]) << 16)
            .min(rest.len());
        let (partition, tail) = rest.split_at(size);
        partitions.push(BoolDecoder::new(partition));
        rest = tail;
    }
    if rest.is_empty() {
        return Err(corrupt("the last VP8 partition is empty"));
    }
    partitions.push(BoolDecoder::new(rest));
    Ok(partitions)
}

fn parse_quant(modes: &mut BoolDecoder<'_>, segmentation: &Segmentation) -> [Quant; NUM_SEGMENTS] {
    let base = modes.literal(7) as i32;
    let y1_dc = modes.optional_signed(4);
    let y2_dc = modes.optional_signed(4);
    let y2_ac = modes.optional_signed(4);
    let uv_dc = modes.optional_signed(4);
    let uv_ac = modes.optional_signed(4);
    let dc = |q: i32, limit: i32| i32::from(DC_TABLE[q.clamp(0, limit) as usize]);
    let ac = |q: i32| i32::from(AC_TABLE[q.clamp(0, 127) as usize]);
    std::array::from_fn(|segment| {
        let q = if segmentation.enabled {
            segmentation.quantizer[segment] + if segmentation.absolute { 0 } else { base }
        } else {
            base
        };
        Quant {
            y1: [dc(q + y1_dc, 127), ac(q)],
            y2: [dc(q + y2_dc, 127) * 2, ((ac(q + y2_ac) * 101581) >> 16).max(8)],
            uv: [dc(q + uv_dc, 117), ac(q + uv_ac)],
        }
    })
}

/// Filter settings for each segment, for 16x16 (index 0) and 4x4 blocks.
fn filter_strengths(header: &Header<'_>) -> [[FilterInfo; 2]; NUM_SEGMENTS] {
    let filter = &header.filter;
    let segmentation = &header.segmentation;
    std::array::from_fn(|segment| {
        let base = if segmentation.enabled {
            segmentation.filter_strength[segment]
                + if segmentation.absolute { 0 } else { filter.level }
        } else {
            filter.level
        };
        std::array::from_fn(|i4x4| {
            let mut level = base;
            if filter.use_deltas {
                level += filter.ref_delta;
                if i4x4 == 1 {
                    level += filter.mode_delta;
                }
            }
            let level = level.clamp(0, 63);
            let mut info = FilterInfo { inner: i4x4 == 1, ..Default::default() };
            if level > 0 {
                let mut interior = level;
                if filter.sharpness > 0 {
                    interior >>= if filter.sharpness > 4 { 2 } else { 1 };
                    interior = interior.min(9 - filter.sharpness);
                }
                let interior = interior.max(1);
                info.interior_limit = interior as u8;
                info.limit = (2 * level + interior) as u8;
                info.hev_threshold = match level {
                    40.. => 2,
                    15.. => 1,
                    _ => 0,
                };
            }
            info
        })
    })
}

fn parse_modes(header: &mut Header<'_>, top: &mut [u8], left: &mut [u8; 4]) -> BlockModes {
    let reader = &mut header.modes;
    let mut block = BlockModes::default();
    if header.segmentation.update_map {
        let probs = header.segmentation.probs;
        block.segment = if !reader.bit(probs[0]) {
            usize::from(reader.bit(probs[1]))
        } else {
            usize::from(reader.bit(probs[2])) + 2
        };
    }
    if let Some(prob) = header.skip_prob {
        block.skip = reader.bit(prob);
    }
    block.is_i4x4 = !reader.bit(145);
    if !block.is_i4x4 {
        let mode = if reader.bit(156) {
            if reader.bit(128) { predict::TM_PRED } else { predict::H_PRED }
        } else if reader.bit(163) {
            predict::V_PRED
        } else {
            predict::DC_PRED
        };
        block.modes[0] = mode;
        top.fill(mode);
        left.fill(mode);
    } else {
        for (y, left_mode) in left.iter_mut().enumerate() {
            let mut mode = *left_mode;
            for top_mode in top.iter_mut() {
                let probs = &BMODE_PROBS[usize::from(*top_mode)][usize::from(mode)];
                mode = read_4x4_mode(reader, probs);
                *top_mode = mode;
            }
            block.modes[4 * y..4 * y + 4].copy_from_slice(top);
            *left_mode = mode;
        }
    }
    block.uv_mode = if !reader.bit(142) {
        predict::DC_PRED
    } else if !reader.bit(114) {
        predict::V_PRED
    } else if reader.bit(183) {
        predict::TM_PRED
    } else {
        predict::H_PRED
    };
    block
}

fn read_4x4_mode(reader: &mut BoolDecoder<'_>, p: &[u8; 9]) -> u8 {
    use predict::*;
    if !reader.bit(p[0]) {
        DC_PRED
    } else if !reader.bit(p[1]) {
        TM_PRED
    } else if !reader.bit(p[2]) {
        V_PRED
    } else if !reader.bit(p[3]) {
        if !reader.bit(p[4]) {
            H_PRED
        } else if !reader.bit(p[5]) {
            RD_PRED
        } else {
            VR_PRED
        }
    } else if !reader.bit(p[6]) {
        LD_PRED
    } else if !reader.bit(p[7]) {
        VL_PRED
    } else if !reader.bit(p[8]) {
        HD_PRED
    } else {
        HU_PRED
    }
}

/// Magnitudes of 2 and above (DCT_CAT tokens and the small literals).
fn large_value(reader: &mut BoolDecoder<'_>, p: &[u8; 11]) -> i32 {
    if !reader.bit(p[3]) {
        if !reader.bit(p[4]) { 2 } else { 3 + i32::from(reader.bit(p[5])) }
    } else if !reader.bit(p[6]) {
        if !reader.bit(p[7]) {
            5 + i32::from(reader.bit(159))
        } else {
            7 + 2 * i32::from(reader.bit(165)) + i32::from(reader.bit(145))
        }
    } else {
        let bit1 = usize::from(reader.bit(p[8]));
        let bit0 = usize::from(reader.bit(p[9 + bit1]));
        let category = 2 * bit1 + bit0;
        let extra = [CAT3, CAT4, CAT5, CAT6][category];
        let value =
            extra.iter().fold(0, |value, &prob| value + value + i32::from(reader.bit(prob)));
        value + 3 + (8 << category)
    }
}

/// Reads one block's coefficients from position `first`, dequantised into
/// `out` in raster order; returns one past the last coefficient read, or 0.
fn read_coefficients(
    reader: &mut BoolDecoder<'_>,
    probs: &[[[u8; 11]; 3]; 8],
    context: usize,
    dq: [i32; 2],
    first: usize,
    out: &mut [i16],
) -> usize {
    let mut n = first;
    let mut p = &probs[BANDS[n]][context];
    while n < 16 {
        if !reader.bit(p[0]) {
            return n;
        }
        while !reader.bit(p[1]) {
            n += 1;
            if n == 16 {
                return 16;
            }
            p = &probs[BANDS[n]][0];
        }
        let next = &probs[BANDS[n + 1]];
        let magnitude = if !reader.bit(p[2]) {
            p = &next[1];
            1
        } else {
            let value = large_value(reader, p);
            p = &next[2];
            value
        };
        let factor = dq[usize::from(n > 0)];
        // libwebp keeps coefficients in 16 bits; out-of-range values wrap.
        out[ZIGZAG[n]] = (reader.signed(magnitude).wrapping_mul(factor)) as i16;
        n += 1;
    }
    16
}

fn non_zero_code(code: u32, count: usize, dc_non_zero: bool) -> u32 {
    let bits = match count {
        4.. => 3,
        2..=3 => 2,
        _ => u32::from(dc_non_zero),
    };
    (code << 2) | bits
}

/// Parses a macroblock's coefficients; returns true when all are zero.
fn parse_residuals(
    reader: &mut BoolDecoder<'_>,
    probs: &CoefProbs,
    quant: &Quant,
    is_i4x4: bool,
    (top, left): (&mut NonZero, &mut NonZero),
    out: &mut Residuals,
) -> bool {
    let coeffs = &mut out.coeffs;
    coeffs.fill(0);
    let (first, ac_type) = if is_i4x4 {
        (0, TYPE_I4)
    } else {
        let mut dc = [0i16; 16];
        let context = usize::from(top.dc) + usize::from(left.dc);
        let count = read_coefficients(reader, &probs[TYPE_I16_DC], context, quant.y2, 0, &mut dc);
        top.dc = count > 0;
        left.dc = count > 0;
        if count > 1 {
            predict::transform_wht(&dc, coeffs);
        } else {
            let dc0 = (i32::from(dc[0]) + 3) >> 3;
            for i in (0..256).step_by(16) {
                coeffs[i] = dc0 as i16;
            }
        }
        (1, TYPE_I16_AC)
    };

    let mut tnz = u32::from(top.flags & 0x0f);
    let mut lnz = u32::from(left.flags & 0x0f);
    let mut non_zero_y = 0u32;
    for y in 0..4 {
        let mut l = lnz & 1;
        let mut code = 0u32;
        for x in 0..4 {
            let block = &mut coeffs[(y * 4 + x) * 16..][..16];
            let context = (l + (tnz & 1)) as usize;
            let count = read_coefficients(reader, &probs[ac_type], context, quant.y1, first, block);
            l = u32::from(count > first);
            tnz = (tnz >> 1) | (l << 7);
            code = non_zero_code(code, count, block[0] != 0);
        }
        tnz >>= 4;
        lnz = (lnz >> 1) | (l << 7);
        non_zero_y = (non_zero_y << 8) | code;
    }
    let mut out_tnz = tnz;
    let mut out_lnz = lnz >> 4;

    let mut non_zero_uv = 0u32;
    for ch in [0, 2] {
        let mut code = 0u32;
        let mut tnz = u32::from(top.flags) >> (4 + ch);
        let mut lnz = u32::from(left.flags) >> (4 + ch);
        for y in 0..2 {
            let mut l = lnz & 1;
            for x in 0..2 {
                let index = 16 + ch * 2 + y * 2 + x;
                let block = &mut coeffs[index * 16..][..16];
                let context = (l + (tnz & 1)) as usize;
                let count =
                    read_coefficients(reader, &probs[TYPE_CHROMA], context, quant.uv, 0, block);
                l = u32::from(count > 0);
                tnz = (tnz >> 1) | (l << 3);
                code = non_zero_code(code, count, block[0] != 0);
            }
            tnz >>= 2;
            lnz = (lnz >> 1) | (l << 5);
        }
        non_zero_uv |= code << (4 * ch);
        out_tnz |= (tnz << 4) << ch;
        out_lnz |= (lnz & 0xf0) << ch;
    }
    top.flags = out_tnz as u8;
    left.flags = out_lnz as u8;
    out.non_zero_y = non_zero_y;
    out.non_zero_uv = non_zero_uv;
    non_zero_y | non_zero_uv == 0
}

/// Sets the scratch block's borders for the first macroblock of a row.
fn start_row(scratch: &mut [u8], mb_y: usize) {
    for (offset, rows) in [(Y_OFFSET, 16), (U_OFFSET, 8), (V_OFFSET, 8)] {
        for j in 0..rows {
            scratch[offset + j * BPS - 1] = 129;
        }
        if mb_y > 0 {
            scratch[offset - BPS - 1] = 129;
        } else {
            let width = if offset == Y_OFFSET { 16 + 4 + 1 } else { 8 + 1 };
            scratch[offset - BPS - 1..offset - BPS - 1 + width].fill(127);
        }
    }
}

fn reconstruct(
    scratch: &mut [u8],
    top_samples: &mut [[u8; 32]],
    (mb_x, mb_y): (usize, usize),
    (mb_w, mb_h): (usize, usize),
    modes: &BlockModes,
    residuals: &Residuals,
) {
    load_borders(scratch, top_samples, (mb_x, mb_y), mb_w);
    predict_and_add(scratch, (mb_x, mb_y), modes, residuals);
    if mb_y + 1 < mb_h {
        save_bottom(scratch, &mut top_samples[mb_x]);
    }
}

/// Fills the scratch block's left, top and top-right borders for a macroblock.
fn load_borders(
    scratch: &mut [u8],
    top_samples: &[[u8; 32]],
    (mb_x, mb_y): (usize, usize),
    mb_w: usize,
) {
    // The previous macroblock's right columns become this one's left border.
    if mb_x > 0 {
        for j in -1..16isize {
            let row = Y_OFFSET.wrapping_add_signed(j * BPS as isize);
            scratch.copy_within(row + 12..row + 16, row - 4);
        }
        for offset in [U_OFFSET, V_OFFSET] {
            for j in -1..8isize {
                let row = offset.wrapping_add_signed(j * BPS as isize);
                scratch.copy_within(row + 4..row + 8, row - 4);
            }
        }
    }
    let top_right = Y_OFFSET - BPS + 16;
    if mb_y > 0 {
        let top = &top_samples[mb_x];
        scratch[Y_OFFSET - BPS..Y_OFFSET - BPS + 16].copy_from_slice(&top[..16]);
        scratch[U_OFFSET - BPS..U_OFFSET - BPS + 8].copy_from_slice(&top[16..24]);
        scratch[V_OFFSET - BPS..V_OFFSET - BPS + 8].copy_from_slice(&top[24..32]);
        let right: [u8; 4] = if mb_x + 1 >= mb_w {
            [top[15]; 4]
        } else {
            top_samples[mb_x + 1][..4].try_into().expect("four samples")
        };
        scratch[top_right..top_right + 4].copy_from_slice(&right);
    }
    // 4x4 blocks on the right edge all see the macroblock's top-right samples.
    for k in 1..4 {
        scratch.copy_within(top_right..top_right + 4, top_right + 4 * k * BPS);
    }
}

/// Predicts the macroblock in the scratch block and adds its residuals.
fn predict_and_add(
    scratch: &mut [u8],
    (mb_x, mb_y): (usize, usize),
    modes: &BlockModes,
    residuals: &Residuals,
) {
    let coeffs = &residuals.coeffs;
    let mut bits = residuals.non_zero_y;
    if modes.is_i4x4 {
        for n in 0..16 {
            let at = Y_OFFSET + (n / 4) * 4 * BPS + (n % 4) * 4;
            predict::predict_4x4(scratch, at, modes.modes[n]);
            add_residual(bits, &coeffs[n * 16..n * 16 + 16], scratch, at);
            bits <<= 2;
        }
    } else {
        let edges = Edges::at(mb_x, mb_y);
        predict::predict_block(scratch, Y_OFFSET, 16, modes.modes[0], edges);
        if bits != 0 {
            for n in 0..16 {
                let at = Y_OFFSET + (n / 4) * 4 * BPS + (n % 4) * 4;
                add_residual(bits, &coeffs[n * 16..n * 16 + 16], scratch, at);
                bits <<= 2;
            }
        }
    }
    let edges = Edges::at(mb_x, mb_y);
    predict::predict_block(scratch, U_OFFSET, 8, modes.uv_mode, edges);
    predict::predict_block(scratch, V_OFFSET, 8, modes.uv_mode, edges);
    add_chroma_residual(residuals.non_zero_uv, &coeffs[256..320], scratch, U_OFFSET);
    add_chroma_residual(residuals.non_zero_uv >> 8, &coeffs[320..384], scratch, V_OFFSET);
}

/// Keeps the macroblock's unfiltered bottom row for the row below.
fn save_bottom(scratch: &[u8], top: &mut [u8; 32]) {
    top[..16].copy_from_slice(&scratch[Y_OFFSET + 15 * BPS..Y_OFFSET + 15 * BPS + 16]);
    top[16..24].copy_from_slice(&scratch[U_OFFSET + 7 * BPS..U_OFFSET + 7 * BPS + 8]);
    top[24..32].copy_from_slice(&scratch[V_OFFSET + 7 * BPS..V_OFFSET + 7 * BPS + 8]);
}

/// Adds one luma block's residual; the top two bits of `bits` say how much
/// of the block is coded.
fn add_residual(bits: u32, coeffs: &[i16], scratch: &mut [u8], at: usize) {
    match bits >> 30 {
        3 => predict::transform(coeffs, scratch, at),
        2 => predict::transform_ac3(coeffs, scratch, at),
        1 => predict::transform_dc(coeffs, scratch, at),
        _ => {}
    }
}

fn add_chroma_residual(bits: u32, coeffs: &[i16], scratch: &mut [u8], at: usize) {
    if bits & 0xff == 0 {
        return;
    }
    let offsets = [at, at + 4, at + 4 * BPS, at + 4 * BPS + 4];
    for (block, &offset) in offsets.iter().enumerate() {
        let coeffs = &coeffs[block * 16..block * 16 + 16];
        if bits & 0xaa != 0 {
            predict::transform(coeffs, scratch, offset);
        } else if coeffs[0] != 0 {
            predict::transform_dc(coeffs, scratch, offset);
        }
    }
}

fn store(scratch: &[u8], frame: &mut YuvFrame, mb_x: usize, mb_y: usize) {
    for j in 0..16 {
        let to = (mb_y * 16 + j) * frame.y_stride + mb_x * 16;
        let from = Y_OFFSET + j * BPS;
        frame.y[to..to + 16].copy_from_slice(&scratch[from..from + 16]);
    }
    for j in 0..8 {
        let to = (mb_y * 8 + j) * frame.uv_stride + mb_x * 8;
        frame.u[to..to + 8].copy_from_slice(&scratch[U_OFFSET + j * BPS..U_OFFSET + j * BPS + 8]);
        frame.v[to..to + 8].copy_from_slice(&scratch[V_OFFSET + j * BPS..V_OFFSET + j * BPS + 8]);
    }
}

fn apply_loop_filter(
    frame: &mut YuvFrame,
    info: &[FilterInfo],
    mb_w: usize,
    mb_h: usize,
    simple: bool,
) {
    let (y_stride, uv_stride) = (frame.y_stride, frame.uv_stride);
    let mut planes = [
        Plane { data: &mut frame.y, stride: y_stride },
        Plane { data: &mut frame.u, stride: uv_stride },
        Plane { data: &mut frame.v, stride: uv_stride },
    ];
    for mb_y in 0..mb_h {
        for mb_x in 0..mb_w {
            let info = info[mb_y * mb_w + mb_x];
            if info.limit == 0 {
                continue;
            }
            if simple {
                filter::simple_macroblock(&mut planes[0], mb_x, mb_y, info);
            } else {
                filter::normal_macroblock(&mut planes, mb_x, mb_y, info);
            }
        }
    }
}
