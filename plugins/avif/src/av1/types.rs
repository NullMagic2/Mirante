//! Module: mirante_format_avif::av1::types
//! Purpose: Sizes, modes and the sample-plane buffer shared by every AV1 stage.
//! Created: 2026-12-06
//! Architecture: Numbering follows dav1d's levels.h (and so the AV1 spec), so
//! tables ported from dav1d index the same way. Samples are u16 at any depth.

/// Square transform sizes, then rectangular ones (dav1d's TxfmSize/RectTxfmSize).
pub const TX_4X4: usize = 0;
pub const TX_8X8: usize = 1;
pub const TX_16X16: usize = 2;
pub const TX_32X32: usize = 3;
pub const TX_64X64: usize = 4;
pub const RTX_4X8: usize = 5;
pub const RTX_8X4: usize = 6;
pub const RTX_8X16: usize = 7;
pub const RTX_16X8: usize = 8;
pub const RTX_16X32: usize = 9;
pub const RTX_32X16: usize = 10;
pub const RTX_32X64: usize = 11;
pub const RTX_64X32: usize = 12;
pub const RTX_4X16: usize = 13;
pub const RTX_16X4: usize = 14;
pub const RTX_8X32: usize = 15;
pub const RTX_32X8: usize = 16;
pub const RTX_16X64: usize = 17;
pub const RTX_64X16: usize = 18;
pub const TX_SIZES: usize = 19;

/// Transform types (dav1d's TxfmType); the first word is the vertical one.
pub const DCT_DCT: usize = 0;
pub const ADST_DCT: usize = 1;
pub const DCT_ADST: usize = 2;
pub const ADST_ADST: usize = 3;
pub const FLIPADST_DCT: usize = 4;
pub const DCT_FLIPADST: usize = 5;
pub const FLIPADST_FLIPADST: usize = 6;
pub const ADST_FLIPADST: usize = 7;
pub const FLIPADST_ADST: usize = 8;
pub const IDTX: usize = 9;
pub const V_DCT: usize = 10;
pub const H_DCT: usize = 11;
pub const V_ADST: usize = 12;
pub const H_ADST: usize = 13;
pub const V_FLIPADST: usize = 14;
pub const H_FLIPADST: usize = 15;
pub const WHT_WHT: usize = 16;

/// Intra prediction modes (dav1d's IntraPredMode).
pub const DC_PRED: usize = 0;
pub const VERT_PRED: usize = 1;
pub const HOR_PRED: usize = 2;
#[allow(dead_code, reason = "completes dav1d's numbering; only used as a range")]
pub const DIAG_DOWN_LEFT_PRED: usize = 3;
#[allow(dead_code, reason = "completes dav1d's numbering; only used as a range")]
pub const DIAG_DOWN_RIGHT_PRED: usize = 4;
#[allow(dead_code, reason = "completes dav1d's numbering; only used as a range")]
pub const VERT_RIGHT_PRED: usize = 5;
pub const HOR_DOWN_PRED: usize = 6;
#[allow(dead_code, reason = "completes dav1d's numbering; only used as a range")]
pub const HOR_UP_PRED: usize = 7;
pub const VERT_LEFT_PRED: usize = 8;
pub const SMOOTH_PRED: usize = 9;
pub const SMOOTH_V_PRED: usize = 10;
pub const SMOOTH_H_PRED: usize = 11;
pub const PAETH_PRED: usize = 12;
pub const CFL_PRED: usize = 13;

/// Width, height (in 4-sample units), their log2, and the next smaller size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxInfo {
    pub w: u8,
    pub h: u8,
    pub lw: u8,
    pub lh: u8,
    pub min: u8,
    pub max: u8,
    pub sub: u8,
    pub ctx: u8,
}

#[allow(clippy::too_many_arguments, reason = "one field per argument of a table row")]
const fn tx(w: u8, h: u8, lw: u8, lh: u8, min: u8, max: u8, sub: u8, ctx: u8) -> TxInfo {
    TxInfo { w, h, lw, lh, min, max, sub, ctx }
}

/// dav1d_txfm_dimensions.
pub const TX_DIMENSIONS: [TxInfo; TX_SIZES] = [
    tx(1, 1, 0, 0, 0, 0, 0, 0),
    tx(2, 2, 1, 1, 1, 1, TX_4X4 as u8, 1),
    tx(4, 4, 2, 2, 2, 2, TX_8X8 as u8, 2),
    tx(8, 8, 3, 3, 3, 3, TX_16X16 as u8, 3),
    tx(16, 16, 4, 4, 4, 4, TX_32X32 as u8, 4),
    tx(1, 2, 0, 1, 0, 1, TX_4X4 as u8, 1),
    tx(2, 1, 1, 0, 0, 1, TX_4X4 as u8, 1),
    tx(2, 4, 1, 2, 1, 2, TX_8X8 as u8, 2),
    tx(4, 2, 2, 1, 1, 2, TX_8X8 as u8, 2),
    tx(4, 8, 2, 3, 2, 3, TX_16X16 as u8, 3),
    tx(8, 4, 3, 2, 2, 3, TX_16X16 as u8, 3),
    tx(8, 16, 3, 4, 3, 4, TX_32X32 as u8, 4),
    tx(16, 8, 4, 3, 3, 4, TX_32X32 as u8, 4),
    tx(1, 4, 0, 2, 0, 2, RTX_4X8 as u8, 1),
    tx(4, 1, 2, 0, 0, 2, RTX_8X4 as u8, 1),
    tx(2, 8, 1, 3, 1, 3, RTX_8X16 as u8, 2),
    tx(8, 2, 3, 1, 1, 3, RTX_16X8 as u8, 2),
    tx(4, 16, 2, 4, 2, 4, RTX_16X32 as u8, 3),
    tx(16, 4, 4, 2, 2, 4, RTX_32X16 as u8, 3),
];

/// One plane of samples. `stride` may exceed `width`; rows are `stride` apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaneBuf {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub data: Vec<u16>,
}

impl PlaneBuf {
    pub fn new(width: usize, height: usize) -> Self {
        Self { width, height, stride: width, data: vec![0; width * height] }
    }

    pub fn get(&self, x: usize, y: usize) -> u16 {
        self.data[y * self.stride + x]
    }

    pub fn set(&mut self, x: usize, y: usize, value: u16) {
        self.data[y * self.stride + x] = value;
    }
}
