//! Module: mirante_format_avif::av1::residual
//! Purpose: Reads one transform block's coefficients: skip flag, transform
//! type, end of block, tokens, signs and Golomb tails, then dequantizes them.
//! Created: 2026-12-06
//! Architecture: Port of decode_coefs and its context helpers from dav1d's
//! recon_tmpl.c (BSD-2-Clause), intra path only. Tokens are kept in dav1d's
//! transposed order (column * coded_height + row) while reading; the output is
//! natural row-major, as transform::inverse_transform_add takes it.

use super::cdf_tables::{CoefCdf, ModeCdf};
use super::msac::Msac;
use super::scan::scan;
use super::types::{
    ADST_ADST, ADST_DCT, ADST_FLIPADST, DC_PRED, DCT_ADST, DCT_DCT, DCT_FLIPADST, FLIPADST_ADST,
    FLIPADST_DCT, FLIPADST_FLIPADST, H_ADST, H_DCT, H_FLIPADST, HOR_DOWN_PRED, HOR_PRED, IDTX,
    RTX_4X8, TX_16X16, TX_32X32, TX_64X64, TX_DIMENSIONS, TxInfo, V_ADST, V_DCT, V_FLIPADST,
    VERT_PRED, WHT_WHT,
};

/// dav1d's y_mode value for filter intra; the filter mode then sits in y_angle.
pub const FILTER_PRED: usize = 13;
/// Above/left context byte of a transform block without coefficients.
pub const EMPTY_CONTEXT: u8 = 0x40;

/// Context byte layout: bits 0-5 the clipped level sum, bits 6-7 the DC sign.
const CONTEXT_LEVEL_MAX: u32 = 63;
const DC_SIGN_SHIFT: u32 = 6;
const DC_SIGN_POSITIVE: u8 = 2 << DC_SIGN_SHIFT;
const DC_SIGN_NEGATIVE: u8 = 0;
/// Tokens at this value continue with an Exp-Golomb tail.
const GOLOMB_TOKEN: u32 = 15;
const GOLOMB_MAX_LENGTH: u32 = 32;
const TOKEN_MASK: u32 = 0xF_FFFF;
const DEQUANT_MASK: u32 = 0xFF_FFFF;
/// Quantizer matrix entries are Q5.
const MATRIX_SHIFT: u32 = 5;
/// Each pending token is stored as token << 11 | next position (0 ends).
const TOKEN_SHIFT: u32 = 11;
const POSITION_MASK: u16 = 0x3FF;
/// Level bytes hold min(token, 15) in bits 0-5 and min(token, 3) in bits 6-7.
const LOW_TOKEN_SHIFT: u32 = 6;
const MAX_CODED_SIDE: usize = 32;
/// Rows of dav1d's 1-D class level buffer.
const LEVEL_STRIDE_1D: usize = 16;
const LEVEL_BUFFER: usize = MAX_CODED_SIDE * (MAX_CODED_SIDE + 2);

/// dav1d_tx_types_per_set (intra sets): Intra2 at 0, Intra1 at 5.
const INTRA_SET_TYPES: [usize; 12] = [
    IDTX, DCT_DCT, ADST_ADST, ADST_DCT, DCT_ADST, IDTX, DCT_DCT, V_DCT, H_DCT, ADST_ADST, ADST_DCT,
    DCT_ADST,
];
const INTRA1_SET_OFFSET: usize = 5;
/// dav1d_tx_types_per_set's Inter2 and Inter1 sets.
const INTER2_SET_TYPES: [usize; 12] = [
    IDTX,
    V_DCT,
    H_DCT,
    DCT_DCT,
    ADST_DCT,
    DCT_ADST,
    FLIPADST_DCT,
    DCT_FLIPADST,
    ADST_ADST,
    FLIPADST_FLIPADST,
    ADST_FLIPADST,
    FLIPADST_ADST,
];
const INTER1_SET_TYPES: [usize; 16] = [
    IDTX,
    V_DCT,
    H_DCT,
    V_ADST,
    H_ADST,
    V_FLIPADST,
    H_FLIPADST,
    DCT_DCT,
    ADST_DCT,
    DCT_ADST,
    FLIPADST_DCT,
    DCT_FLIPADST,
    ADST_ADST,
    FLIPADST_FLIPADST,
    ADST_FLIPADST,
    FLIPADST_ADST,
];
/// Side of dav1d's transform type map, in 4-sample units (one 128x128 area).
const TX_TYPE_MAP_SIDE: usize = 32;

/// dav1d_txtp_from_uvmode; CFL (13) uses DCT_DCT.
const UV_MODE_TX_TYPES: [usize; 14] = [
    DCT_DCT, ADST_DCT, DCT_ADST, DCT_DCT, ADST_ADST, ADST_DCT, DCT_ADST, DCT_ADST, ADST_DCT,
    ADST_ADST, ADST_DCT, DCT_ADST, ADST_ADST, DCT_DCT,
];

/// dav1d_filter_mode_to_y_mode.
const FILTER_MODE_Y_MODES: [usize; 5] = [DC_PRED, VERT_PRED, HOR_PRED, HOR_DOWN_PRED, DC_PRED];

const SKIP_CONTEXTS: [[u8; 5]; 5] =
    [[1, 2, 2, 2, 3], [2, 4, 4, 4, 5], [2, 4, 4, 4, 5], [2, 4, 4, 4, 5], [3, 5, 5, 5, 6]];

/// dav1d_lo_ctx_offsets for square, wide and tall transforms.
const LO_CONTEXT_OFFSETS: [[[u8; 5]; 5]; 3] = [
    [[0, 1, 6, 6, 21], [1, 6, 6, 21, 21], [6, 6, 21, 21, 21], [6, 21, 21, 21, 21], [21; 5]],
    [
        [0, 16, 6, 6, 21],
        [16, 16, 6, 21, 21],
        [16, 16, 21, 21, 21],
        [16, 16, 21, 21, 21],
        [16, 16, 21, 21, 21],
    ],
    [[0, 11, 11, 11, 11], [11; 5], [6, 6, 21, 21, 21], [6, 21, 21, 21, 21], [21; 5]],
];
/// Contexts of the 1-D classes start after the 2-D ones.
const LO_CONTEXT_1D_BASE: usize = 26;

/// log2 of block width and height in 4-sample units, by dav1d BlockSize.
const BLOCK_LOG2_SIZES: [(u8, u8); 22] = [
    (5, 5),
    (5, 4),
    (4, 5),
    (4, 4),
    (4, 3),
    (4, 2),
    (3, 4),
    (3, 3),
    (3, 2),
    (3, 1),
    (2, 4),
    (2, 3),
    (2, 2),
    (2, 1),
    (2, 0),
    (1, 3),
    (1, 2),
    (1, 1),
    (1, 0),
    (0, 2),
    (0, 1),
    (0, 0),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TxClass {
    TwoD,
    Horizontal,
    Vertical,
}

fn tx_class(tx_type: usize) -> TxClass {
    match tx_type {
        V_DCT | V_ADST | V_FLIPADST => TxClass::Vertical,
        H_DCT | H_ADST | H_FLIPADST => TxClass::Horizontal,
        _ => TxClass::TwoD,
    }
}

/// Everything about the block and frame that coefficient reading depends on.
#[derive(Clone, Copy, Debug)]
pub struct CoefficientParams<'a> {
    pub tx_size: usize,
    /// dav1d's BlockSize (BS_128x128 = 0 ... BS_4x4 = 21).
    pub block_size: usize,
    /// 0 luma, 1 and 2 chroma.
    pub plane: usize,
    pub subsampled_x: bool,
    pub subsampled_y: bool,
    pub y_mode: usize,
    /// The filter intra mode (dav1d's y_angle) when `y_mode` is FILTER_PRED.
    pub filter_mode: usize,
    pub uv_mode: usize,
    pub lossless: bool,
    /// The segment's frame-level qindex (dav1d's segmentation.qidx).
    pub segment_qindex: u32,
    pub reduced_tx_set: bool,
    /// [dc, ac] dequantizer steps of this plane, from quant::dequant_factors.
    pub dequant: [u16; 2],
    /// From quant::quantizer_matrix; only applied to 2-D non-identity types.
    pub quantizer_matrix: Option<&'a [u8]>,
    pub bit_depth: u8,
}

/// How the block was predicted; inter (and intra block copy) blocks code
/// their transform types differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prediction {
    Intra,
    /// `luma_tx_type` is the co-located luma type that inter chroma derives from.
    Inter {
        luma_tx_type: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedCoefficients {
    /// Scan index of the last coefficient; None when the block has none.
    pub eob: Option<usize>,
    pub tx_type: usize,
    /// Byte to write over the block's above and left contexts.
    pub context: u8,
}

/// Reads one transform block (dav1d's decode_coefs, intra). `above`/`left` cover
/// its width/height in 4-sample units; `coefficients` gets the dequantized
/// values over its true-size row-major prefix, zeros included.
pub fn decode_coefficients(
    msac: &mut Msac,
    mode_cdf: &mut ModeCdf,
    coef_cdf: &mut CoefCdf,
    above: &[u8],
    left: &[u8],
    params: &CoefficientParams,
    coefficients: &mut [i32],
) -> DecodedCoefficients {
    let cdfs = (mode_cdf, coef_cdf);
    decode(msac, cdfs, (above, left), params, Prediction::Intra, coefficients)
}

/// decode_coefficients for inter and intra block copy blocks (decode_coefs
/// with intra = 0). Chroma needs `luma_tx_type` from TxTypeMap::luma_type_at;
/// luma ignores it. Record every luma result in the map.
#[allow(clippy::too_many_arguments)]
pub fn decode_inter_coefficients(
    msac: &mut Msac,
    mode_cdf: &mut ModeCdf,
    coef_cdf: &mut CoefCdf,
    above: &[u8],
    left: &[u8],
    params: &CoefficientParams,
    luma_tx_type: usize,
    coefficients: &mut [i32],
) -> DecodedCoefficients {
    let prediction = Prediction::Inter { luma_tx_type };
    decode(msac, (mode_cdf, coef_cdf), (above, left), params, prediction, coefficients)
}

fn decode(
    msac: &mut Msac,
    (mode_cdf, coef_cdf): (&mut ModeCdf, &mut CoefCdf),
    (above, left): (&[u8], &[u8]),
    params: &CoefficientParams,
    prediction: Prediction,
    coefficients: &mut [i32],
) -> DecodedCoefficients {
    let dim = TX_DIMENSIONS[params.tx_size];
    let chroma = usize::from(params.plane > 0);
    let width = 4 * usize::from(dim.w);
    coefficients[..width * 4 * usize::from(dim.h)].fill(0);

    let skip_context = skip_context(&dim, params, above, left);
    let all_skip = msac.bool_adapt(&mut coef_cdf.skip[usize::from(dim.ctx)][skip_context]);
    if all_skip {
        let tx_type = if params.lossless { WHT_WHT } else { DCT_DCT };
        return DecodedCoefficients { eob: None, tx_type, context: EMPTY_CONTEXT };
    }
    let tx_type = read_tx_type(msac, mode_cdf, &dim, params, prediction);
    let mut reader = TokenReader::new(params.tx_size, tx_type);
    let eob = reader.read_eob(msac, coef_cdf, chroma);
    let (dc_token, first_ac) = reader.read_tokens(msac, coef_cdf, chroma, eob);

    let dequantizer = Dequantizer {
        steps: params.dequant,
        matrix: params.quantizer_matrix.filter(|_| tx_type < IDTX),
        shift: u32::from(dim.ctx).saturating_sub(2),
        max: (128 << params.bit_depth) - 1,
    };
    let mut level_sum = 0;
    let mut dc_sign_level = 1 << DC_SIGN_SHIFT;
    if dc_token != 0 {
        let sign_context = dc_sign_context(&dim, above, left);
        let negative = msac.bool_adapt(&mut coef_cdf.dc_sign[chroma][sign_context]);
        dc_sign_level = if negative { DC_SIGN_NEGATIVE } else { DC_SIGN_POSITIVE };
        let (token, value) = dequantizer.apply(msac, dc_token, 0, negative);
        level_sum = token;
        coefficients[0] = value;
    }
    let mut position = first_ac;
    while position != 0 {
        let negative = msac.bool_equi();
        let pending = reader.pending[usize::from(position)];
        let (token, value) =
            dequantizer.apply(msac, u32::from(pending) >> TOKEN_SHIFT, position, negative);
        level_sum += token;
        coefficients[reader.natural_index(position, width)] = value;
        position = pending & POSITION_MASK;
    }
    let context = level_sum.min(CONTEXT_LEVEL_MAX) as u8 | dc_sign_level;
    DecodedCoefficients { eob: Some(eob), tx_type, context }
}

/// dav1d's get_skip_ctx.
fn skip_context(dim: &TxInfo, params: &CoefficientParams, above: &[u8], left: &[u8]) -> usize {
    let (block_lw, block_lh) = BLOCK_LOG2_SIZES[params.block_size];
    let above = &above[..usize::from(dim.w)];
    let left = &left[..usize::from(dim.h)];
    if params.plane > 0 {
        let chroma_lw = block_lw - u8::from(block_lw > 0 && params.subsampled_x);
        let chroma_lh = block_lh - u8::from(block_lh > 0 && params.subsampled_y);
        let not_one_block = chroma_lw > dim.lw || chroma_lh > dim.lh;
        let coded = |context: &[u8]| usize::from(context.iter().any(|&byte| byte != EMPTY_CONTEXT));
        7 + 3 * usize::from(not_one_block) + coded(above) + coded(left)
    } else if block_lw == dim.lw && block_lh == dim.lh {
        0
    } else {
        let merged = |context: &[u8]| {
            let level = context.iter().fold(0, |merged, &byte| merged | byte) & 0x3F;
            usize::from(level.min(4))
        };
        usize::from(SKIP_CONTEXTS[merged(above)][merged(left)])
    }
}

/// dav1d's get_dc_sign_ctx: the sign balance of the neighbouring DCs.
fn dc_sign_context(dim: &TxInfo, above: &[u8], left: &[u8]) -> usize {
    let above = &above[..usize::from(dim.w)];
    let left = &left[..usize::from(dim.h)];
    let balance: i32 =
        above.iter().chain(left).map(|&byte| i32::from(byte >> DC_SIGN_SHIFT) - 1).sum();
    usize::from(balance != 0) + usize::from(balance > 0)
}

/// The transform type: implicit for lossless, large and chroma blocks.
fn read_tx_type(
    msac: &mut Msac,
    mode_cdf: &mut ModeCdf,
    dim: &TxInfo,
    params: &CoefficientParams,
    prediction: Prediction,
) -> usize {
    let intra = usize::from(prediction == Prediction::Intra);
    if params.lossless {
        WHT_WHT
    } else if usize::from(dim.max) + intra >= TX_64X64 {
        DCT_DCT
    } else if params.plane > 0 {
        match prediction {
            Prediction::Intra => UV_MODE_TX_TYPES[params.uv_mode],
            Prediction::Inter { luma_tx_type } => chroma_inter_tx_type(dim, luma_tx_type),
        }
    } else if params.segment_qindex == 0 {
        DCT_DCT
    } else if prediction != Prediction::Intra {
        read_inter_tx_type(msac, mode_cdf, dim, params.reduced_tx_set)
    } else {
        let y_mode = if params.y_mode == FILTER_PRED {
            FILTER_MODE_Y_MODES[params.filter_mode]
        } else {
            params.y_mode
        };
        let min = usize::from(dim.min);
        if params.reduced_tx_set || min == TX_16X16 {
            INTRA_SET_TYPES[msac.symbol(&mut mode_cdf.txtp_intra2[min][y_mode], 4)]
        } else {
            let index = msac.symbol(&mut mode_cdf.txtp_intra1[min][y_mode], 6);
            INTRA_SET_TYPES[INTRA1_SET_OFFSET + index]
        }
    }
}

fn read_inter_tx_type(
    msac: &mut Msac,
    mode_cdf: &mut ModeCdf,
    dim: &TxInfo,
    reduced_tx_set: bool,
) -> usize {
    let min = usize::from(dim.min);
    if reduced_tx_set || usize::from(dim.max) == TX_32X32 {
        let is_dct = msac.bool_adapt(&mut mode_cdf.txtp_inter3[min]);
        if is_dct { DCT_DCT } else { IDTX }
    } else if min == TX_16X16 {
        INTER2_SET_TYPES[msac.symbol(&mut mode_cdf.txtp_inter2, 11)]
    } else {
        INTER1_SET_TYPES[msac.symbol(&mut mode_cdf.txtp_inter1[min], 15)]
    }
}

/// dav1d's get_uv_inter_txtp: chroma follows luma where its set allows.
fn chroma_inter_tx_type(dim: &TxInfo, luma_tx_type: usize) -> usize {
    if usize::from(dim.max) == TX_32X32 {
        if luma_tx_type == IDTX { IDTX } else { DCT_DCT }
    } else if usize::from(dim.min) == TX_16X16
        && matches!(luma_tx_type, H_FLIPADST | V_FLIPADST | H_ADST | V_ADST)
    {
        DCT_DCT
    } else {
        luma_tx_type
    }
}

/// dav1d's txtp_map: the luma transform type of each 4x4 unit of the current
/// 128x128 area, which inter chroma blocks derive their types from.
#[derive(Clone, Debug)]
pub struct TxTypeMap {
    types: [u8; TX_TYPE_MAP_SIDE * TX_TYPE_MAP_SIDE],
}

impl Default for TxTypeMap {
    fn default() -> Self {
        Self { types: [DCT_DCT as u8; TX_TYPE_MAP_SIDE * TX_TYPE_MAP_SIDE] }
    }
}

impl TxTypeMap {
    /// Records a decoded luma transform block (skipped ones included) at luma
    /// 4x4 position (`x4`, `y4`) over its whole size, as read_coef_tree does.
    pub fn record(&mut self, x4: usize, y4: usize, tx_size: usize, tx_type: usize) {
        let dim = TX_DIMENSIONS[tx_size];
        let (x, y) = (x4 % TX_TYPE_MAP_SIDE, y4 % TX_TYPE_MAP_SIDE);
        for row in y..y + usize::from(dim.h) {
            let start = row * TX_TYPE_MAP_SIDE + x;
            self.types[start..start + usize::from(dim.w)].fill(tx_type as u8);
        }
    }

    /// The luma type at luma 4x4 position (`x4`, `y4`).
    pub fn luma_type_at(&self, x4: usize, y4: usize) -> usize {
        let (x, y) = (x4 % TX_TYPE_MAP_SIDE, y4 % TX_TYPE_MAP_SIDE);
        usize::from(self.types[y * TX_TYPE_MAP_SIDE + x])
    }
}

/// Token-reading state of one block: dav1d's levels buffer and the pending
/// tokens chained in scan order, both in its transposed layout.
struct TokenReader {
    tx_size: usize,
    dim: TxInfo,
    class: TxClass,
    /// log2 of the coded width and height (sides capped at 32).
    log2_width: u32,
    log2_height: u32,
    levels: [u8; LEVEL_BUFFER],
    pending: [u16; MAX_CODED_SIDE * MAX_CODED_SIDE],
}

impl TokenReader {
    fn new(tx_size: usize, tx_type: usize) -> Self {
        let dim = TX_DIMENSIONS[tx_size];
        Self {
            tx_size,
            dim,
            class: tx_class(tx_type),
            log2_width: u32::from(dim.lw.min(3)) + 2,
            log2_height: u32::from(dim.lh.min(3)) + 2,
            levels: [0; LEVEL_BUFFER],
            pending: [0; MAX_CODED_SIDE * MAX_CODED_SIDE],
        }
    }

    fn size_context(&self) -> u32 {
        self.log2_width + self.log2_height - 4
    }

    /// End of block: a bin class, then its high bit and the remaining bits.
    fn read_eob(&self, msac: &mut Msac, cdf: &mut CoefCdf, chroma: usize) -> usize {
        let is_1d = usize::from(self.class != TxClass::TwoD);
        let size_context = self.size_context();
        let last_symbol = 4 + size_context as usize;
        let bin = match size_context {
            0 => msac.symbol(&mut cdf.eob_bin_16[chroma][is_1d], last_symbol),
            1 => msac.symbol(&mut cdf.eob_bin_32[chroma][is_1d], last_symbol),
            2 => msac.symbol(&mut cdf.eob_bin_64[chroma][is_1d], last_symbol),
            3 => msac.symbol(&mut cdf.eob_bin_128[chroma][is_1d], last_symbol),
            4 => msac.symbol(&mut cdf.eob_bin_256[chroma][is_1d], last_symbol),
            5 => msac.symbol(&mut cdf.eob_bin_512[chroma], last_symbol),
            _ => msac.symbol(&mut cdf.eob_bin_1024[chroma], last_symbol),
        };
        if bin <= 1 {
            return bin;
        }
        let extra_bits = bin - 2;
        let hi_cdf = &mut cdf.eob_hi_bit[usize::from(self.dim.ctx)][chroma][extra_bits];
        let hi_bit = usize::from(msac.bool_adapt(hi_cdf));
        ((hi_bit | 2) << extra_bits) | msac.bools(extra_bits as u32) as usize
    }

    /// Scan position `index` as (x, y, pending index, level index) in dav1d's
    /// per-class coordinates.
    fn locate(&self, index: usize) -> (usize, usize, usize, usize) {
        let height_mask = (1 << self.log2_height) - 1;
        let width_mask = (1 << self.log2_width) - 1;
        match self.class {
            TxClass::TwoD => {
                let position = usize::from(scan(self.tx_size)[index]);
                let x = position >> self.log2_height;
                (x, position & height_mask, position, position)
            }
            TxClass::Horizontal => {
                let (x, y) = (index & height_mask, index >> self.log2_height);
                (x, y, index, x * LEVEL_STRIDE_1D + y)
            }
            TxClass::Vertical => {
                let (x, y) = (index & width_mask, index >> self.log2_width);
                (x, y, (x << self.log2_height) | y, x * LEVEL_STRIDE_1D + y)
            }
        }
    }

    fn level_stride(&self) -> usize {
        if self.class == TxClass::TwoD { 1 << self.log2_height } else { LEVEL_STRIDE_1D }
    }

    /// dav1d's get_lo_ctx; also returns the magnitude the high-token context uses.
    fn lo_context(&self, at: usize, x: usize, y: usize) -> (usize, u32) {
        let stride = self.level_stride();
        let level = |offset: usize| u32::from(self.levels[at + offset]);
        let mut magnitude = level(1) + level(stride);
        if self.class == TxClass::TwoD {
            magnitude += level(stride + 1);
            let high_magnitude = magnitude;
            magnitude += level(2) + level(2 * stride);
            let shape = if self.tx_size >= RTX_4X8 { 1 + (self.tx_size & 1) } else { 0 };
            let offset = LO_CONTEXT_OFFSETS[shape][y.min(4)][x.min(4)];
            (usize::from(offset) + magnitude_context(magnitude), high_magnitude)
        } else {
            magnitude += level(2);
            let high_magnitude = magnitude;
            magnitude += level(3) + level(4);
            let offset = LO_CONTEXT_1D_BASE + if y > 1 { 10 } else { y * 5 };
            (offset + magnitude_context(magnitude), high_magnitude)
        }
    }

    /// Reads the base and range tokens from the end of block back to the DC.
    /// Returns the DC token and the first non-zero AC position (0 if none).
    fn read_tokens(
        &mut self,
        msac: &mut Msac,
        cdf: &mut CoefCdf,
        chroma: usize,
        eob: usize,
    ) -> (u32, u16) {
        let ctx = usize::from(self.dim.ctx);
        let hi_cdf = &mut cdf.br_tok[ctx.min(3)][chroma];
        if eob == 0 {
            let base = msac.symbol(&mut cdf.eob_base_tok[ctx][chroma][0], 2) as u32;
            let dc_token = if base == 2 { msac.hi_tok(&mut hi_cdf[0]) } else { 1 + base };
            return (dc_token, 0);
        }
        let lo_cdf = &mut cdf.base_tok[ctx][chroma];
        let size_context = self.size_context();
        let eob_context =
            1 + usize::from(eob > (2 << size_context)) + usize::from(eob > (4 << size_context));
        // dav1d's padding: two zero columns past the last one it reads from.
        let columns = match self.class {
            TxClass::Horizontal => 1 << self.log2_height,
            _ => 1 << self.log2_width,
        };
        let padded = self.level_stride() * (columns + 2);
        self.levels[..padded].fill(0);

        let eob_token = msac.symbol(&mut cdf.eob_base_tok[ctx][chroma][eob_context], 2) as u32;
        let (x, y, mut chain, level_at) = self.locate(eob);
        let (token, level) = if eob_token == 2 {
            let far = if self.class == TxClass::TwoD { (x | y) > 1 } else { y != 0 };
            let token = msac.hi_tok(&mut hi_cdf[if far { 14 } else { 7 }]);
            (token, token + (3 << LOW_TOKEN_SHIFT))
        } else {
            (eob_token + 1, (eob_token + 1) * 0x41)
        };
        self.pending[chain] = (token << TOKEN_SHIFT) as u16;
        self.levels[level_at] = level as u8;

        for index in (1..eob).rev() {
            let (x, y, position, level_at) = self.locate(index);
            let (context, high_magnitude) = self.lo_context(level_at, x, y);
            let far_y = if self.class == TxClass::TwoD { y | x } else { y };
            let token = msac.symbol(&mut lo_cdf[context], 3) as u32;
            if token == 3 {
                let magnitude = high_magnitude & 63;
                let near = usize::from(self.class == TxClass::TwoD);
                let context = if far_y > near { 14 } else { 7 } + high_context(magnitude);
                let token = msac.hi_tok(&mut hi_cdf[context]);
                self.levels[level_at] = (token + (3 << LOW_TOKEN_SHIFT)) as u8;
                self.pending[position] = ((token << TOKEN_SHIFT) as u16) | chain as u16;
                chain = position;
            } else if token != 0 {
                self.levels[level_at] = (token * 0x41) as u8;
                self.pending[position] = ((token << TOKEN_SHIFT) as u16) | chain as u16;
                chain = position;
            } else {
                self.levels[level_at] = 0;
            }
        }

        let (context, mut high_magnitude) =
            if self.class == TxClass::TwoD { (0, 0) } else { self.lo_context(0, 0, 0) };
        let mut dc_token = msac.symbol(&mut lo_cdf[context], 3) as u32;
        if dc_token == 3 {
            if self.class == TxClass::TwoD {
                let stride = self.level_stride();
                high_magnitude = [1, stride, stride + 1]
                    .iter()
                    .map(|&offset| u32::from(self.levels[offset]))
                    .sum();
            }
            dc_token = msac.hi_tok(&mut hi_cdf[high_context(high_magnitude & 63)]);
        }
        (dc_token, chain as u16)
    }

    /// Our row-major index of dav1d position `position` in a block `width` wide.
    fn natural_index(&self, position: u16, width: usize) -> usize {
        let position = usize::from(position);
        let row = position & ((1 << self.log2_height) - 1);
        let column = position >> self.log2_height;
        row * width + column
    }
}

fn magnitude_context(magnitude: u32) -> usize {
    if magnitude > 512 { 4 } else { ((magnitude + 64) >> 7) as usize }
}

fn high_context(magnitude: u32) -> usize {
    if magnitude > 12 { 6 } else { ((magnitude + 1) >> 1) as usize }
}

/// Turns tokens into coefficient values (dav1d's dequantization, 7.12.3).
struct Dequantizer<'a> {
    steps: [u16; 2],
    matrix: Option<&'a [u8]>,
    shift: u32,
    max: u32,
}

impl Dequantizer<'_> {
    /// Reads a Golomb tail when needed; returns the token and signed value.
    fn apply(&self, msac: &mut Msac, token: u32, position: u16, negative: bool) -> (u32, i32) {
        let mut step = u32::from(self.steps[usize::from(position != 0)]);
        if let Some(matrix) = self.matrix {
            let weight = u32::from(matrix[usize::from(position)]);
            step = (step * weight + (1 << (MATRIX_SHIFT - 1))) >> MATRIX_SHIFT;
        }
        let token = if token >= GOLOMB_TOKEN {
            read_golomb(msac).wrapping_add(GOLOMB_TOKEN) & TOKEN_MASK
        } else {
            token
        };
        let value = (step.wrapping_mul(token) & DEQUANT_MASK) >> self.shift;
        let value = value.min(self.max + u32::from(negative)) as i32;
        (token, if negative { -value } else { value })
    }
}

/// dav1d's read_golomb: Exp-Golomb with at most 32 leading zeros.
fn read_golomb(msac: &mut Msac) -> u32 {
    let mut length = 0;
    while !msac.bool_equi() && length < GOLOMB_MAX_LENGTH {
        length += 1;
    }
    let mut value: u32 = 1;
    for _ in 0..length {
        value = (value << 1) | u32::from(msac.bool_equi());
    }
    value.wrapping_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::av1::cdf_tables::{DEFAULT_COEF, DEFAULT_MODE};
    use crate::av1::types::{RTX_8X16, RTX_16X8, RTX_32X16, TX_4X4, TX_8X8};

    const BS_8X8: usize = 17;
    const BS_4X4: usize = 21;

    /// A minimal AV1 range encoder (libaom's od_ec), adapting CDFs as Msac does.
    struct Encoder {
        low: u64,
        rng: u32,
        count: i32,
        precarry: Vec<u16>,
    }

    impl Encoder {
        fn new() -> Self {
            Self { low: 0, rng: 0x8000, count: -9, precarry: Vec::new() }
        }

        fn encode(&mut self, fl: u32, fh: u32, symbol: u32, last: u32) {
            let r = self.rng;
            let scaled = |f: u32, k: u32| (((r >> 8) * (f >> 6)) >> 1) + 4 * k;
            let (mut low, rng) = (self.low, r - scaled(fh, last - symbol));
            if fl < 32768 {
                let u = scaled(fl, last + 1 - symbol);
                low += u64::from(r - u);
                self.normalize(low, u - scaled(fh, last - symbol));
            } else {
                self.normalize(low, rng);
            }
        }

        fn normalize(&mut self, mut low: u64, rng: u32) {
            let d = rng.leading_zeros() as i32 - 16;
            let mut c = self.count;
            let mut s = c + d;
            if s >= 0 {
                c += 16;
                let mut mask = (1u64 << c) - 1;
                if s >= 8 {
                    self.precarry.push((low >> c) as u16);
                    low &= mask;
                    c -= 8;
                    mask >>= 8;
                }
                self.precarry.push((low >> c) as u16);
                s = c + d - 24;
                low &= mask;
            }
            self.low = low << d;
            self.rng = rng << d;
            self.count = s;
        }

        fn symbol(&mut self, cdf: &mut [u16], last: usize, symbol: usize) {
            let fl = if symbol > 0 { u32::from(cdf[symbol - 1]) } else { 32768 };
            let fh = if symbol < last { u32::from(cdf[symbol]) } else { 0 };
            self.encode(fl, fh, symbol as u32, last as u32);
            let count = cdf[last];
            let rate = 4 + (count >> 4) + u16::from(last > 2);
            for (i, p) in cdf[..last].iter_mut().enumerate() {
                if i < symbol {
                    *p += (32768 - *p) >> rate;
                } else {
                    *p -= *p >> rate;
                }
            }
            cdf[last] = count + u16::from(count < 32);
        }

        fn bool_adapt(&mut self, cdf: &mut [u16], bit: bool) {
            self.symbol(cdf, 1, usize::from(bit));
        }

        fn bool_equi(&mut self, bit: bool) {
            let (fl, fh) = if bit { (16384, 0) } else { (32768, 16384) };
            self.encode(fl, fh, u32::from(bit), 1);
        }

        fn hi_tok(&mut self, cdf: &mut [u16], token: u32) {
            let mut rest = token - 3;
            for _ in 0..4 {
                let part = rest.min(3);
                self.symbol(cdf, 3, part as usize);
                rest -= part;
                if part < 3 {
                    break;
                }
            }
        }

        fn golomb(&mut self, value: u32) {
            let coded = value + 1;
            let length = 31 - coded.leading_zeros();
            (0..length).for_each(|_| self.bool_equi(false));
            self.bool_equi(true);
            (0..length).rev().for_each(|bit| self.bool_equi(coded >> bit & 1 == 1));
        }

        fn finish(mut self) -> Vec<u8> {
            let mut c = self.count;
            let mask = 0x3FFFu64;
            let mut e = ((self.low + mask) & !mask) | (mask + 1);
            let mut s = c + 10;
            if s > 0 {
                let mut n = (1u64 << (c + 16)) - 1;
                while s > 0 {
                    self.precarry.push((e >> (c + 16)) as u16);
                    e &= n;
                    s -= 8;
                    c -= 8;
                    n >>= 8;
                }
            }
            let mut carry = 0u32;
            let mut bytes = vec![0; self.precarry.len()];
            for (byte, &word) in bytes.iter_mut().zip(&self.precarry).rev() {
                carry += u32::from(word);
                *byte = carry as u8;
                carry >>= 8;
            }
            bytes
        }
    }

    fn luma_params(tx_size: usize, block_size: usize) -> CoefficientParams<'static> {
        CoefficientParams {
            tx_size,
            block_size,
            plane: 0,
            subsampled_x: true,
            subsampled_y: true,
            y_mode: DC_PRED,
            filter_mode: 0,
            uv_mode: DC_PRED,
            lossless: false,
            segment_qindex: 0,
            reduced_tx_set: false,
            dequant: [10, 12],
            quantizer_matrix: None,
            bit_depth: 8,
        }
    }

    /// Writes a DCT_DCT block (implicit type) whose tokens are given by scan
    /// index, mirroring decode_coefficients' order, and returns the stream.
    fn encode_block(tx_size: usize, tokens: &[u32], negative: &[bool]) -> Vec<u8> {
        let mut cdf = DEFAULT_COEF[0].clone();
        let mut encoder = Encoder::new();
        let dim = TX_DIMENSIONS[tx_size];
        let ctx = usize::from(dim.ctx);
        encoder.bool_adapt(&mut cdf.skip[ctx][0], false);

        let mut reader = TokenReader::new(tx_size, DCT_DCT);
        let eob = tokens.len() - 1;
        let size_context = reader.size_context() as usize;
        let bin = if eob <= 1 { eob } else { eob.ilog2() as usize + 1 };
        encoder.symbol(&mut cdf.eob_bin_64[0][0][..], 4 + size_context, bin);
        assert_eq!(size_context, 2, "the helper only writes 8x8 end-of-block bins");
        if bin > 1 {
            let extra = bin - 2;
            encoder.bool_adapt(&mut cdf.eob_hi_bit[ctx][0][extra], eob >> extra & 1 == 1);
            (0..extra).rev().for_each(|bit| encoder.bool_equi(eob >> bit & 1 == 1));
        }

        let eob_context =
            1 + usize::from(eob > 2 << size_context) + usize::from(eob > 4 << size_context);
        let (x, y, _, level_at) = reader.locate(eob);
        let last = tokens[eob];
        if last >= 3 {
            encoder.symbol(&mut cdf.eob_base_tok[ctx][0][eob_context], 2, 2);
            let far = (x | y) > 1;
            encoder.hi_tok(&mut cdf.br_tok[ctx][0][if far { 14 } else { 7 }], last.min(15));
            reader.levels[level_at] = (last.min(15) + (3 << 6)) as u8;
        } else {
            encoder.symbol(&mut cdf.eob_base_tok[ctx][0][eob_context], 2, last as usize - 1);
            reader.levels[level_at] = (last * 0x41) as u8;
        }
        for index in (1..eob).rev() {
            let (x, y, _, level_at) = reader.locate(index);
            let (context, high_magnitude) = reader.lo_context(level_at, x, y);
            let token = tokens[index].min(15);
            encoder.symbol(&mut cdf.base_tok[ctx][0][context], 3, token.min(3) as usize);
            reader.levels[level_at] = if token >= 3 {
                let context = if (x | y) > 1 { 14 } else { 7 } + high_context(high_magnitude & 63);
                encoder.hi_tok(&mut cdf.br_tok[ctx][0][context], token);
                (token + (3 << 6)) as u8
            } else {
                (token * 0x41) as u8
            };
        }
        let dc = tokens[0].min(15);
        encoder.symbol(&mut cdf.base_tok[ctx][0][0], 3, dc.min(3) as usize);
        if dc >= 3 {
            let stride = reader.level_stride();
            let magnitude: u32 =
                [1, stride, stride + 1].iter().map(|&at| u32::from(reader.levels[at])).sum();
            encoder.hi_tok(&mut cdf.br_tok[ctx][0][high_context(magnitude & 63)], dc);
        }

        for (index, &token) in tokens.iter().enumerate().filter(|&(_, &token)| token != 0) {
            if index == 0 {
                encoder.bool_adapt(&mut cdf.dc_sign[0][0], negative[0]);
            } else {
                encoder.bool_equi(negative[index]);
            }
            if token >= 15 {
                encoder.golomb(token - 15);
            }
        }
        encoder.finish()
    }

    fn decode(stream: &[u8], params: &CoefficientParams, out: &mut [i32]) -> DecodedCoefficients {
        let mut msac = Msac::new(stream, false);
        let mut mode = DEFAULT_MODE.clone();
        let mut coef = DEFAULT_COEF[0].clone();
        let neutral = [EMPTY_CONTEXT; 16];
        decode_coefficients(&mut msac, &mut mode, &mut coef, &neutral, &neutral, params, out)
    }

    #[test]
    fn scans_are_permutations_of_the_coded_area() {
        for (tx_size, dim) in TX_DIMENSIONS.iter().enumerate() {
            let coded = usize::from(dim.w.min(8)) * usize::from(dim.h.min(8)) * 16;
            let mut seen = vec![false; coded];
            scan(tx_size).iter().for_each(|&position| seen[usize::from(position)] = true);
            assert!(seen.iter().all(|&hit| hit) && scan(tx_size).len() == coded);
        }
    }

    #[test]
    fn skipped_blocks_report_no_coefficients() {
        let mut cdf = DEFAULT_COEF[0].clone();
        let mut encoder = Encoder::new();
        encoder.bool_adapt(&mut cdf.skip[0][0], true);
        let stream = encoder.finish();
        let mut out = [7; 16];
        let mut params = luma_params(TX_4X4, BS_4X4);
        params.lossless = true;
        let decoded = decode(&stream, &params, &mut out);
        assert_eq!(decoded, DecodedCoefficients { eob: None, tx_type: WHT_WHT, context: 0x40 });
        assert_eq!(out, [0; 16]);
    }

    #[test]
    fn tokens_signs_and_golomb_tails_land_in_row_major_order() {
        // Scan 0, 2, 4, 6 of 8x8 are positions (0,0), (1,0), (1,1), (0,3) as
        // (row, column); the last one carries a Golomb tail of 2.
        let tokens = [2, 0, 1, 0, 3, 0, 17];
        let negative = [false, false, true, false, false, false, true];
        let stream = encode_block(TX_8X8, &tokens, &negative);
        let mut out = [0; 64];
        let decoded = decode(&stream, &luma_params(TX_8X8, BS_8X8), &mut out);
        assert_eq!(decoded.eob, Some(6));
        assert_eq!(decoded.tx_type, DCT_DCT);
        assert_eq!(decoded.context, (2 + 1 + 3 + 17) | DC_SIGN_POSITIVE);
        let mut expected = [0; 64];
        expected[0] = 20;
        expected[8] = -12;
        expected[9] = 36;
        expected[3] = -12 * 17;
        assert_eq!(out, expected);
    }

    #[test]
    fn a_dc_only_block_reads_its_golomb_tail_and_sign() {
        let mut cdf = DEFAULT_COEF[0].clone();
        let mut encoder = Encoder::new();
        encoder.bool_adapt(&mut cdf.skip[0][0], false);
        encoder.symbol(&mut cdf.eob_bin_16[0][0][..], 4, 0);
        encoder.symbol(&mut cdf.eob_base_tok[0][0][0], 2, 2);
        encoder.hi_tok(&mut cdf.br_tok[0][0][0], 15);
        encoder.bool_adapt(&mut cdf.dc_sign[0][0], true);
        encoder.golomb(5);
        let stream = encoder.finish();
        let mut out = [0; 16];
        let decoded = decode(&stream, &luma_params(TX_4X4, BS_4X4), &mut out);
        assert_eq!(decoded.eob, Some(0));
        assert_eq!(decoded.context, 20 | DC_SIGN_NEGATIVE);
        assert_eq!(out[0], -200);
        assert!(out[1..].iter().all(|&value| value == 0));
    }

    #[test]
    fn inter_luma_reads_its_type_from_the_inter_sets() {
        // Inter1 index 3 is V_ADST (a 1-D class); a reduced set codes IDTX as "not DCT".
        for (reduced_tx_set, expected) in [(false, V_ADST), (true, IDTX)] {
            let mut mode = DEFAULT_MODE.clone();
            let mut cdf = DEFAULT_COEF[0].clone();
            let mut encoder = Encoder::new();
            encoder.bool_adapt(&mut cdf.skip[1][0], false);
            if reduced_tx_set {
                encoder.bool_adapt(&mut mode.txtp_inter3[1], false);
            } else {
                encoder.symbol(&mut mode.txtp_inter1[1], 15, 3);
            }
            let is_1d = usize::from(expected == V_ADST);
            encoder.symbol(&mut cdf.eob_bin_64[0][is_1d][..], 6, 0);
            encoder.symbol(&mut cdf.eob_base_tok[1][0][0], 2, 0);
            encoder.bool_adapt(&mut cdf.dc_sign[0][0], false);
            let stream = encoder.finish();

            let mut params = luma_params(TX_8X8, BS_8X8);
            params.segment_qindex = 40;
            params.reduced_tx_set = reduced_tx_set;
            let mut msac = Msac::new(&stream, false);
            let (mut mode, mut coef) = (DEFAULT_MODE.clone(), DEFAULT_COEF[0].clone());
            let neutral = [EMPTY_CONTEXT; 16];
            let mut out = [0; 64];
            let decoded = decode_inter_coefficients(
                &mut msac, &mut mode, &mut coef, &neutral, &neutral, &params, DCT_DCT, &mut out,
            );
            assert_eq!((decoded.tx_type, decoded.eob, out[0]), (expected, Some(0), 10));
        }
    }

    #[test]
    fn inter_chroma_types_follow_the_recorded_luma_type() {
        let mut map = TxTypeMap::default();
        map.record(33, 2, RTX_16X8, V_ADST);
        assert_eq!((map.luma_type_at(36, 3), map.luma_type_at(37, 2)), (V_ADST, DCT_DCT));
        let dim = |tx_size: usize| TX_DIMENSIONS[tx_size];
        assert_eq!(chroma_inter_tx_type(&dim(TX_32X32), IDTX), IDTX);
        assert_eq!(chroma_inter_tx_type(&dim(RTX_32X16), ADST_ADST), DCT_DCT);
        assert_eq!(chroma_inter_tx_type(&dim(TX_16X16), V_ADST), DCT_DCT);
        assert_eq!(chroma_inter_tx_type(&dim(TX_16X16), ADST_ADST), ADST_ADST);
        assert_eq!(chroma_inter_tx_type(&dim(RTX_8X16), H_FLIPADST), H_FLIPADST);
    }
}
