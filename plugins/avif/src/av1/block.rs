//! Module: mirante_format_avif::av1::block
//! Purpose: Decodes one tile of an intra frame: superblock partitions, block
//! syntax and reconstruction (prediction plus residual) into the frame planes.
//! Created: 2026-12-06
//! Architecture: A port of dav1d's decode_sb, decode_b (intra path),
//! recon_b_intra and intra-edge tree (BSD-2-Clause). Contexts follow dav1d's
//! BlockContext: the above row spans the frame width, the left column one
//! superblock row. Per-4x4 results (MiGrid, segment ids, CDEF indices) are
//! left in the frame for the loop filters, which run after every tile.

use super::cdf_tables::{CoefCdf, ModeCdf};
use super::deblock::{MiGrid, MiInfo, filter_levels};
use super::intrabc::{
    BlockPosition, FrameGeometry, MotionField, MvCdf, TileBounds, clip_mv, predict,
    read_mv_residual,
};
use super::msac::Msac;
use super::obu::{FrameHeader, SequenceHeader};
use super::palette::{BlockPalette, IndexArea, PaletteState, read_indices};
use super::predict::{
    Area, EdgeFlags, PlaneContext, cfl_ac, predict_cfl, predict_filter_intra, predict_intra,
    predict_palette,
};
use super::quant::{dequant_factors, quantizer_matrix};
use super::residual::{
    CoefficientParams, EMPTY_CONTEXT, TxTypeMap, decode_coefficients, decode_inter_coefficients,
};
use super::restoration::{FrameRestoration, RestorationRefs};
use super::transform::inverse_transform_add;
use super::types::{
    CFL_PRED, DC_PRED, PlaneBuf, SMOOTH_H_PRED, SMOOTH_PRED, SMOOTH_V_PRED, TX_4X4, TX_8X8,
    TX_64X64, TX_DIMENSIONS, VERT_LEFT_PRED, VERT_PRED,
};
use mirante_core::DecodeError;

const BL_128X128: usize = 0;
const BL_64X64: usize = 1;
const BL_16X16: usize = 3;
const BL_8X8: usize = 4;

const PARTITION_NONE: usize = 0;
const PARTITION_H: usize = 1;
const PARTITION_V: usize = 2;
const PARTITION_SPLIT: usize = 3;
const PARTITION_T_TOP_SPLIT: usize = 4;
const PARTITION_T_BOTTOM_SPLIT: usize = 5;
const PARTITION_T_LEFT_SPLIT: usize = 6;
const PARTITION_T_RIGHT_SPLIT: usize = 7;
const PARTITION_H4: usize = 8;
const PARTITION_V4: usize = 9;

const BS_128X128: usize = 0;
const BS_64X64: usize = 3;
const BS_4X4: usize = 21;

use super::residual::FILTER_PRED;

const EDGE_I444_TOP_HAS_RIGHT: u8 = 1;
const EDGE_I420_TOP_HAS_RIGHT: u8 = 4;
const EDGE_I444_LEFT_HAS_BOTTOM: u8 = 8;
const EDGE_I422_LEFT_HAS_BOTTOM: u8 = 16;
const EDGE_I420_LEFT_HAS_BOTTOM: u8 = 32;
const EDGE_ALL_TOP_HAS_RIGHT: u8 = 7;
const EDGE_ALL_LEFT_HAS_BOTTOM: u8 = 56;
const EDGE_ALL_TR_AND_BL: u8 = 63;

/// Width and height in 4x4 units, then their log2, per block size.
const BLOCK_DIMENSIONS: [[u8; 4]; 22] = [
    [32, 32, 5, 5],
    [32, 16, 5, 4],
    [16, 32, 4, 5],
    [16, 16, 4, 4],
    [16, 8, 4, 3],
    [16, 4, 4, 2],
    [8, 16, 3, 4],
    [8, 8, 3, 3],
    [8, 4, 3, 2],
    [8, 2, 3, 1],
    [4, 16, 2, 4],
    [4, 8, 2, 3],
    [4, 4, 2, 2],
    [4, 2, 2, 1],
    [4, 1, 2, 0],
    [2, 8, 1, 3],
    [2, 4, 1, 2],
    [2, 2, 1, 1],
    [2, 1, 1, 0],
    [1, 4, 0, 2],
    [1, 2, 0, 1],
    [1, 1, 0, 0],
];

/// Block sizes produced by each partition at each level (dav1d_block_sizes).
const BLOCK_SIZES: [[[u8; 2]; 10]; 5] = [
    [[0, 0], [1, 0], [2, 0], [0, 0], [3, 1], [1, 3], [3, 2], [2, 3], [0, 0], [0, 0]],
    [[3, 0], [4, 0], [6, 0], [0, 0], [7, 4], [4, 7], [7, 6], [6, 7], [5, 0], [10, 0]],
    [[7, 0], [8, 0], [11, 0], [0, 0], [12, 8], [8, 12], [12, 11], [11, 12], [9, 0], [15, 0]],
    [[12, 0], [13, 0], [16, 0], [0, 0], [17, 13], [13, 17], [17, 16], [16, 17], [14, 0], [19, 0]],
    [[17, 0], [18, 0], [20, 0], [21, 0], [0, 0], [0, 0], [0, 0], [0, 0], [0, 0], [0, 0]],
];

/// Partition context written above ([0]) and left ([1]) of each partition.
const AL_PART_CTX: [[[u8; 10]; 5]; 2] = [
    [
        [0x00, 0x00, 0x10, 0, 0x00, 0x10, 0x10, 0x10, 0, 0],
        [0x10, 0x10, 0x18, 0, 0x10, 0x18, 0x18, 0x18, 0x10, 0x1c],
        [0x18, 0x18, 0x1c, 0, 0x18, 0x1c, 0x1c, 0x1c, 0x18, 0x1e],
        [0x1c, 0x1c, 0x1e, 0, 0x1c, 0x1e, 0x1e, 0x1e, 0x1c, 0x1f],
        [0x1e, 0x1e, 0x1f, 0x1f, 0, 0, 0, 0, 0, 0],
    ],
    [
        [0x00, 0x10, 0x00, 0, 0x10, 0x10, 0x00, 0x10, 0, 0],
        [0x10, 0x18, 0x10, 0, 0x18, 0x18, 0x10, 0x18, 0x1c, 0x10],
        [0x18, 0x1c, 0x18, 0, 0x1c, 0x1c, 0x18, 0x1c, 0x1e, 0x18],
        [0x1c, 0x1e, 0x1c, 0, 0x1e, 0x1e, 0x1c, 0x1e, 0x1f, 0x1c],
        [0x1e, 0x1f, 0x1e, 0x1f, 0, 0, 0, 0, 0, 0],
    ],
];

/// Partition symbols minus one per level.
const PARTITION_TYPE_COUNT: [usize; 5] = [7, 9, 9, 9, 3];

/// Largest transform per block size for luma, 4:2:0, 4:2:2 and 4:4:4 chroma.
const MAX_TXFM_SIZE_FOR_BS: [[u8; 4]; 22] = [
    [4, 3, 3, 3],
    [4, 3, 3, 3],
    [4, 3, 0, 3],
    [4, 3, 3, 3],
    [12, 10, 3, 3],
    [18, 16, 10, 10],
    [11, 9, 0, 3],
    [3, 2, 9, 3],
    [10, 8, 2, 10],
    [16, 14, 8, 16],
    [17, 15, 0, 9],
    [9, 7, 0, 9],
    [2, 1, 7, 2],
    [8, 6, 1, 8],
    [14, 6, 6, 14],
    [15, 13, 0, 15],
    [7, 5, 0, 7],
    [1, 0, 5, 1],
    [6, 0, 0, 6],
    [13, 5, 0, 13],
    [5, 0, 0, 5],
    [0, 0, 0, 0],
];

const INTRA_MODE_CONTEXT: [usize; 13] = [0, 1, 2, 3, 4, 4, 4, 4, 3, 0, 1, 2, 0];

/// Block sizes that allow chroma-from-luma: 32x32 and smaller, except 16x64.
const CFL_ALLOWED_MASK: u32 = 0x003F_FB80;

fn corrupt(reason: &str) -> DecodeError {
    DecodeError::corrupt(format!("AV1: {reason}"))
}

/// dav1d's EdgeNode/EdgeBranch/EdgeTip: which corners of each partition of a
/// node have decoded neighbours, computed on the fly instead of from a table.
#[derive(Clone, Copy)]
struct EdgeNode {
    level: usize,
    top_has_right: bool,
    left_has_bottom: bool,
    o: u8,
    h: [u8; 2],
    v: [u8; 2],
    h4: u8,
    v4: u8,
    split: [u8; 3],
}

impl EdgeNode {
    fn new(level: usize, top_has_right: bool, left_has_bottom: bool) -> Self {
        let flags = if top_has_right { EDGE_ALL_TOP_HAS_RIGHT } else { 0 }
            | if left_has_bottom { EDGE_ALL_LEFT_HAS_BOTTOM } else { 0 };
        let mut node = Self {
            level,
            top_has_right,
            left_has_bottom,
            o: flags,
            h: [flags | EDGE_ALL_LEFT_HAS_BOTTOM, 0],
            v: [flags | EDGE_ALL_TOP_HAS_RIGHT, 0],
            h4: 0,
            v4: 0,
            split: [0; 3],
        };
        if level == BL_8X8 {
            node.h[1] = flags & (EDGE_ALL_LEFT_HAS_BOTTOM | EDGE_I420_TOP_HAS_RIGHT);
            node.v[1] = flags
                & (EDGE_ALL_TOP_HAS_RIGHT | EDGE_I420_LEFT_HAS_BOTTOM | EDGE_I422_LEFT_HAS_BOTTOM);
            node.split = [
                (flags & EDGE_ALL_TOP_HAS_RIGHT) | EDGE_I422_LEFT_HAS_BOTTOM,
                flags | EDGE_I444_TOP_HAS_RIGHT,
                flags
                    & (EDGE_I420_TOP_HAS_RIGHT
                        | EDGE_I420_LEFT_HAS_BOTTOM
                        | EDGE_I422_LEFT_HAS_BOTTOM),
            ];
        } else {
            node.h[1] = flags & EDGE_ALL_LEFT_HAS_BOTTOM;
            node.v[1] = flags & EDGE_ALL_TOP_HAS_RIGHT;
            node.h4 = EDGE_ALL_LEFT_HAS_BOTTOM;
            node.v4 = EDGE_ALL_TOP_HAS_RIGHT;
            if level == BL_16X16 {
                node.h4 |= flags & EDGE_I420_TOP_HAS_RIGHT;
                node.v4 |= flags & (EDGE_I420_LEFT_HAS_BOTTOM | EDGE_I422_LEFT_HAS_BOTTOM);
            }
        }
        node
    }

    fn child(&self, n: usize) -> Self {
        Self::new(
            self.level + 1,
            !(n == 3 || (n == 1 && !self.top_has_right)),
            n == 0 || (n == 2 && self.left_has_bottom),
        )
    }
}

/// dav1d's BlockContext, restricted to what intra frames use.
struct Context {
    mode: Vec<u8>,
    lcoef: Vec<u8>,
    ccoef: [Vec<u8>; 2],
    skip: Vec<u8>,
    tx_intra: Vec<i8>,
    /// log2 transform width/height for the block-copy transform tree.
    tx: Vec<u8>,
    partition: Vec<u8>,
    uvmode: Vec<u8>,
}

impl Context {
    fn new(len: usize) -> Self {
        let mut context = Self {
            mode: vec![0; len],
            lcoef: vec![0; len],
            ccoef: [vec![0; len], vec![0; len]],
            skip: vec![0; len],
            tx_intra: vec![0; len],
            tx: vec![0; len],
            partition: vec![0; len],
            uvmode: vec![0; len],
        };
        context.reset(0, len);
        context
    }

    /// reset_context for a key frame, over 4x4 positions start..end.
    fn reset(&mut self, start: usize, end: usize) {
        let end = end.min(self.mode.len());
        self.mode[start..end].fill(DC_PRED as u8);
        self.uvmode[start..end].fill(DC_PRED as u8);
        self.lcoef[start..end].fill(EMPTY_CONTEXT);
        self.ccoef[0][start..end].fill(EMPTY_CONTEXT);
        self.ccoef[1][start..end].fill(EMPTY_CONTEXT);
        self.skip[start..end].fill(0);
        self.tx_intra[start..end].fill(-1);
        self.tx[start..end].fill(TX_64X64 as u8);
        self.partition[start / 2..end.div_ceil(2)].fill(0);
    }
}

/// The frame being reconstructed and the per-4x4 data the filters need.
pub struct FrameState {
    pub planes: Vec<PlaneBuf>,
    pub mi: MiGrid,
    /// Segment id per 4x4 luma unit, `seg_stride` per row.
    pub segments: Vec<u8>,
    pub seg_stride: usize,
    /// CDEF index per 64x64 luma area, -1 where none was coded.
    pub cdef_index: Vec<i8>,
    pub cdef_cols: usize,
    pub restoration: FrameRestoration,
    pub geometry: FrameGeometry,
    /// Vectors of earlier blocks, kept only when intra block copy is on.
    pub motion: Option<MotionField>,
}

/// Frame-wide constants shared by every tile.
pub struct FrameInfo<'a> {
    pub seq: &'a SequenceHeader,
    pub header: &'a FrameHeader,
    /// dav1d's pixel layout: 0 monochrome, 1 4:2:0, 2 4:2:2, 3 4:4:4.
    pub layout: usize,
    pub ss_x: usize,
    pub ss_y: usize,
    /// Frame size in 4x4 units, rounded up to 8 samples (dav1d's bw/bh).
    pub bw: usize,
    pub bh: usize,
    pub bit_depth: u8,
}

/// The modes decode_b reads for one intra block.
#[derive(Clone, Copy, Default)]
struct Block {
    size: usize,
    seg_id: usize,
    skip: bool,
    y_mode: usize,
    y_angle: i8,
    uv_mode: usize,
    uv_angle: i8,
    cfl_alpha: [i8; 2],
    tx: usize,
    uvtx: usize,
}

pub struct Tile<'f, 'd> {
    info: &'f FrameInfo<'f>,
    frame: &'f mut FrameState,
    msac: Msac<'d>,
    mode_cdf: Box<ModeCdf>,
    coef_cdf: Box<CoefCdf>,
    col_start: usize,
    col_end: usize,
    row_start: usize,
    row_end: usize,
    above: Context,
    left: Context,
    last_qidx: u32,
    last_delta_lf: [i8; 4],
    /// [dc, ac] dequantizer steps per segment and plane at `last_qidx`.
    dequant: [[[u16; 2]; 3]; 8],
    restoration_refs: RestorationRefs,
    mv_cdf: MvCdf,
    palette: PaletteState,
    block_palette: BlockPalette,
    palette_indices: [Vec<u8>; 2],
    /// Luma transform types of block-copy blocks, for their chroma.
    tx_types: TxTypeMap,
    coefficients: Vec<i32>,
    bx: usize,
    by: usize,
}

impl<'f, 'd> Tile<'f, 'd> {
    /// A tile covering 4x4 columns `cols` and rows `rows` of the frame.
    pub fn new(
        info: &'f FrameInfo<'f>,
        frame: &'f mut FrameState,
        data: &'d [u8],
        cols: (usize, usize),
        rows: (usize, usize),
        mode_cdf: &ModeCdf,
        coef_cdf: &CoefCdf,
    ) -> Self {
        let header = info.header;
        let above_len = info.bw.next_multiple_of(32) + 32;
        let mut above = Context::new(above_len);
        above.reset(cols.0, (cols.1.next_multiple_of(32) + 32).min(above_len));
        Self {
            info,
            msac: Msac::new(data, header.disable_cdf_update),
            mode_cdf: Box::new(mode_cdf.clone()),
            coef_cdf: Box::new(coef_cdf.clone()),
            col_start: cols.0,
            col_end: cols.1.min(info.bw),
            row_start: rows.0,
            row_end: rows.1.min(info.bh),
            above,
            left: Context::new(32),
            last_qidx: header.base_q,
            last_delta_lf: [0; 4],
            dequant: dequant_table(header, info.bit_depth, header.base_q),
            restoration_refs: RestorationRefs::new(),
            mv_cdf: MvCdf::default(),
            palette: PaletteState::new(cols.0, cols.1.min(info.bw), info.bit_depth),
            block_palette: BlockPalette::default(),
            palette_indices: [Vec::new(), Vec::new()],
            tx_types: TxTypeMap::default(),
            coefficients: vec![0; 64 * 64],
            frame,
            bx: 0,
            by: 0,
        }
    }

    pub fn decode(&mut self) -> Result<(), DecodeError> {
        let sb128 = self.info.seq.sb128;
        let step = if sb128 { 32 } else { 16 };
        let root = if sb128 { BL_128X128 } else { BL_64X64 };
        for by in (self.row_start..self.row_end).step_by(step) {
            self.left.reset(0, 32);
            self.palette.start_superblock_row();
            for bx in (self.col_start..self.col_end).step_by(step) {
                self.bx = bx;
                self.by = by;
                self.frame.restoration.read_superblock(
                    &mut self.msac,
                    &mut self.mode_cdf,
                    &mut self.restoration_refs,
                    by,
                    bx,
                    sb128,
                );
                self.decode_partition(root, EdgeNode::new(root, true, false))?;
            }
        }
        Ok(())
    }

    fn decode_partition(&mut self, level: usize, node: EdgeNode) -> Result<(), DecodeError> {
        let info = self.info;
        let hsz = 16 >> level;
        let have_h_split = info.bw > self.bx + hsz;
        let have_v_split = info.bh > self.by + hsz;
        if !have_h_split && !have_v_split {
            if level >= BL_8X8 {
                return Err(corrupt("partition outside the frame"));
            }
            return self.decode_partition(level + 1, node.child(0));
        }
        let bx8 = self.bx >> 1;
        let by8 = (self.by & 31) >> 1;
        let ctx = usize::from((self.above.partition[bx8] >> (4 - level)) & 1)
            + (usize::from((self.left.partition[by8] >> (4 - level)) & 1) << 1);
        let partition;
        if have_h_split && have_v_split {
            let cdf = &mut self.mode_cdf.partition[level][ctx];
            partition = self.msac.symbol(cdf, PARTITION_TYPE_COUNT[level]);
            if info.layout == 2
                && matches!(
                    partition,
                    PARTITION_V | PARTITION_V4 | PARTITION_T_LEFT_SPLIT | PARTITION_T_RIGHT_SPLIT
                )
            {
                return Err(corrupt("invalid 4:2:2 partition"));
            }
            self.decode_partition_blocks(level, partition, node)?;
        } else {
            let cdf = &self.mode_cdf.partition[level][ctx];
            let probability = if have_h_split {
                gather_top_partition_prob(cdf, level)
            } else {
                gather_left_partition_prob(cdf, level)
            };
            let split = self.msac.bool_fixed(probability);
            if level >= BL_8X8 {
                return Err(corrupt("partition outside the frame"));
            }
            if !split && !have_h_split && info.layout == 2 {
                return Err(corrupt("invalid 4:2:2 partition"));
            }
            if split {
                partition = PARTITION_SPLIT;
                self.decode_partition(level + 1, node.child(0))?;
                if have_h_split {
                    self.bx += hsz;
                    self.decode_partition(level + 1, node.child(1))?;
                    self.bx -= hsz;
                } else {
                    self.by += hsz;
                    self.decode_partition(level + 1, node.child(2))?;
                    self.by -= hsz;
                }
            } else if have_h_split {
                partition = PARTITION_H;
                let size = usize::from(BLOCK_SIZES[level][PARTITION_H][0]);
                self.decode_block(size, node.h[0])?;
            } else {
                partition = PARTITION_V;
                let size = usize::from(BLOCK_SIZES[level][PARTITION_V][0]);
                self.decode_block(size, node.v[0])?;
            }
        }
        if partition != PARTITION_SPLIT || level == BL_8X8 {
            let above = AL_PART_CTX[0][level][partition];
            let left = AL_PART_CTX[1][level][partition];
            self.above.partition[bx8..bx8 + hsz].fill(above);
            self.left.partition[by8..by8 + hsz].fill(left);
        }
        Ok(())
    }

    fn decode_partition_blocks(
        &mut self,
        level: usize,
        partition: usize,
        node: EdgeNode,
    ) -> Result<(), DecodeError> {
        let hsz = 16 >> level;
        let sizes = BLOCK_SIZES[level][partition].map(usize::from);
        match partition {
            PARTITION_NONE => self.decode_block(sizes[0], node.o)?,
            PARTITION_H => {
                self.decode_block(sizes[0], node.h[0])?;
                self.by += hsz;
                self.decode_block(sizes[0], node.h[1])?;
                self.by -= hsz;
            }
            PARTITION_V => {
                self.decode_block(sizes[0], node.v[0])?;
                self.bx += hsz;
                self.decode_block(sizes[0], node.v[1])?;
                self.bx -= hsz;
            }
            PARTITION_SPLIT if level == BL_8X8 => {
                self.decode_block(BS_4X4, EDGE_ALL_TR_AND_BL)?;
                self.bx += 1;
                self.decode_block(BS_4X4, node.split[0])?;
                self.bx -= 1;
                self.by += 1;
                self.decode_block(BS_4X4, node.split[1])?;
                self.bx += 1;
                self.decode_block(BS_4X4, node.split[2])?;
                self.bx -= 1;
                self.by -= 1;
            }
            PARTITION_SPLIT => {
                for n in 0..4 {
                    let (dx, dy) = ((n & 1) * hsz, (n >> 1) * hsz);
                    self.bx += dx;
                    self.by += dy;
                    let result = self.decode_partition(level + 1, node.child(n));
                    self.bx -= dx;
                    self.by -= dy;
                    result?;
                }
            }
            PARTITION_T_TOP_SPLIT => {
                self.decode_block(sizes[0], EDGE_ALL_TR_AND_BL)?;
                self.bx += hsz;
                self.decode_block(sizes[0], node.v[1])?;
                self.bx -= hsz;
                self.by += hsz;
                self.decode_block(sizes[1], node.h[1])?;
                self.by -= hsz;
            }
            PARTITION_T_BOTTOM_SPLIT => {
                self.decode_block(sizes[0], node.h[0])?;
                self.by += hsz;
                self.decode_block(sizes[1], node.v[0])?;
                self.bx += hsz;
                self.decode_block(sizes[1], 0)?;
                self.bx -= hsz;
                self.by -= hsz;
            }
            PARTITION_T_LEFT_SPLIT => {
                self.decode_block(sizes[0], EDGE_ALL_TR_AND_BL)?;
                self.by += hsz;
                self.decode_block(sizes[0], node.h[1])?;
                self.by -= hsz;
                self.bx += hsz;
                self.decode_block(sizes[1], node.v[1])?;
                self.bx -= hsz;
            }
            PARTITION_T_RIGHT_SPLIT => {
                self.decode_block(sizes[0], node.v[0])?;
                self.bx += hsz;
                self.decode_block(sizes[1], node.h[0])?;
                self.by += hsz;
                self.decode_block(sizes[1], 0)?;
                self.by -= hsz;
                self.bx -= hsz;
            }
            PARTITION_H4 => {
                let quarter = hsz >> 1;
                self.decode_block(sizes[0], node.h[0])?;
                self.by += quarter;
                self.decode_block(sizes[0], node.h4)?;
                self.by += quarter;
                self.decode_block(sizes[0], EDGE_ALL_LEFT_HAS_BOTTOM)?;
                self.by += quarter;
                if self.by < self.info.bh {
                    self.decode_block(sizes[0], node.h[1])?;
                }
                self.by -= 3 * quarter;
            }
            PARTITION_V4 => {
                let quarter = hsz >> 1;
                self.decode_block(sizes[0], node.v[0])?;
                self.bx += quarter;
                self.decode_block(sizes[0], node.v4)?;
                self.bx += quarter;
                self.decode_block(sizes[0], EDGE_ALL_TOP_HAS_RIGHT)?;
                self.bx += quarter;
                if self.bx < self.info.bw {
                    self.decode_block(sizes[0], node.v[1])?;
                }
                self.bx -= 3 * quarter;
            }
            _ => return Err(corrupt("invalid partition")),
        }
        Ok(())
    }

    fn decode_block(&mut self, size: usize, edge_flags: u8) -> Result<(), DecodeError> {
        let info = self.info;
        let header = info.header;
        let (ss_x, ss_y) = (info.ss_x, info.ss_y);
        let dim = BLOCK_DIMENSIONS[size];
        let (bw4, bh4) = (usize::from(dim[0]), usize::from(dim[1]));
        let (bx, by) = (self.bx, self.by);
        let by4 = by & 31;
        let has_chroma =
            info.layout != 0 && (bw4 > ss_x || bx & 1 == 1) && (bh4 > ss_y || by & 1 == 1);
        let have_left = bx > self.col_start;
        let have_top = by > self.row_start;
        let mut b = Block { size, ..Block::default() };

        let mut segment_known = false;
        if header.segmentation && header.segment_preskip {
            b.seg_id = self.read_segment_id(have_top, have_left, false);
            segment_known = true;
        }
        b.skip = if segment_known && header.segments[b.seg_id].skip {
            true
        } else {
            let ctx = usize::from(self.above.skip[bx] + self.left.skip[by4]);
            self.msac.bool_adapt(&mut self.mode_cdf.skip[ctx])
        };
        if header.segmentation && !header.segment_preskip {
            b.seg_id = self.read_segment_id(have_top, have_left, b.skip);
        }

        if !b.skip {
            self.read_cdef_index(bw4, bh4);
        }
        let sb_mask = if info.seq.sb128 { 31 } else { 15 };
        if (bx | by) & sb_mask == 0 {
            let root = if info.seq.sb128 { BS_128X128 } else { BS_64X64 };
            self.read_deltas(size != root || !b.skip);
        }

        if header.allow_intrabc && self.msac.bool_adapt(&mut self.mode_cdf.intrabc) {
            self.decode_copy_block(&mut b, has_chroma, edge_flags)?;
        } else {
            self.decode_intra_block(&mut b, has_chroma, edge_flags)?;
        }

        if header.segmentation {
            let stride = self.frame.seg_stride;
            for row in by..(by + bh4).min(info.bh) {
                let start = row * stride + bx;
                let end = row * stride + (bx + bw4).min(info.bw);
                self.frame.segments[start..end].fill(b.seg_id as u8);
            }
        }
        let filter_level = filter_levels(header, b.seg_id, self.last_delta_lf);
        let mi = MiInfo { tx_y: b.tx as u8, tx_uv: b.uvtx as u8, skip: b.skip, filter_level };
        self.frame.mi.fill_block(by, bx, bw4, bh4, mi);
        Ok(())
    }

    /// The intra branch of decode_b: modes, transform size, reconstruction
    /// and the contexts it leaves.
    fn decode_intra_block(
        &mut self,
        b: &mut Block,
        has_chroma: bool,
        edge_flags: u8,
    ) -> Result<(), DecodeError> {
        let info = self.info;
        let header = info.header;
        let (ss_x, ss_y) = (info.ss_x, info.ss_y);
        let dim = BLOCK_DIMENSIONS[b.size];
        let (bw4, bh4) = (usize::from(dim[0]), usize::from(dim[1]));
        let (bx, by) = (self.bx, self.by);
        let by4 = by & 31;
        self.read_intra_modes(b, has_chroma);

        // Transform size.
        if header.lossless[b.seg_id] {
            b.tx = TX_4X4;
            b.uvtx = TX_4X4;
        } else {
            b.tx = usize::from(MAX_TXFM_SIZE_FOR_BS[b.size][0]);
            b.uvtx = usize::from(MAX_TXFM_SIZE_FOR_BS[b.size][info.layout]);
            let dims = TX_DIMENSIONS[b.tx];
            if header.tx_mode_select && dims.max > 0 {
                let ctx = usize::from(self.left.tx_intra[by4] >= dims.lh as i8)
                    + usize::from(self.above.tx_intra[bx] >= dims.lw as i8);
                let cdf = &mut self.mode_cdf.txsz[usize::from(dims.max) - 1][ctx];
                let depth = self.msac.symbol(cdf, usize::from(dims.max).min(2));
                for _ in 0..depth {
                    b.tx = usize::from(TX_DIMENSIONS[b.tx].sub);
                }
            }
        }

        self.reconstruct(b, has_chroma, edge_flags)?;

        // Contexts.
        let t_dim = TX_DIMENSIONS[b.tx];
        let y_mode = (if b.y_mode == FILTER_PRED { DC_PRED } else { b.y_mode }) as u8;
        let (ax, ly) = (bx..bx + bw4, by4..by4 + bh4);
        self.above.tx[ax.clone()].fill(t_dim.lw);
        self.left.tx[ly.clone()].fill(t_dim.lh);
        self.above.tx_intra[ax.clone()].fill(t_dim.lw as i8);
        self.left.tx_intra[ly.clone()].fill(t_dim.lh as i8);
        self.above.mode[ax.clone()].fill(y_mode);
        self.left.mode[ly.clone()].fill(y_mode);
        self.above.skip[ax].fill(u8::from(b.skip));
        self.left.skip[ly].fill(u8::from(b.skip));
        if has_chroma {
            let cbw4 = (bw4 + ss_x) >> ss_x;
            let cbh4 = (bh4 + ss_y) >> ss_y;
            let (cbx4, cby4) = (bx >> ss_x, by4 >> ss_y);
            self.above.uvmode[cbx4..cbx4 + cbw4].fill(b.uv_mode as u8);
            self.left.uvmode[cby4..cby4 + cbh4].fill(b.uv_mode as u8);
        }
        if !has_chroma {
            self.block_palette.u.size = 0;
            self.block_palette.v.size = 0;
        }
        self.palette.finish_block(bx, by, bw4, bh4, &self.block_palette);

        if let Some(motion) = &mut self.frame.motion {
            motion.store_intra(BlockPosition { bx, by, bw4, bh4 });
        }
        Ok(())
    }

    /// The intra block copy branch of decode_b: vector, transform tree,
    /// copy and residual, then the contexts it leaves.
    fn decode_copy_block(
        &mut self,
        b: &mut Block,
        has_chroma: bool,
        edge_flags: u8,
    ) -> Result<(), DecodeError> {
        let info = self.info;
        let (ss_x, ss_y) = (info.ss_x, info.ss_y);
        let dim = BLOCK_DIMENSIONS[b.size];
        let (bw4, bh4) = (usize::from(dim[0]), usize::from(dim[1]));
        let (bx, by) = (self.bx, self.by);
        let by4 = by & 31;
        let block = BlockPosition { bx, by, bw4, bh4 };
        let tile = TileBounds {
            col_start: self.col_start,
            col_end: self.col_end,
            row_start: self.row_start,
            row_end: self.row_end,
        };
        let motion = self
            .frame
            .motion
            .as_ref()
            .ok_or_else(|| corrupt("block copy without a motion field"))?;
        let reference = motion.reference_mv(block, edge_flags, &tile, info.seq.sb128);
        let mv = read_mv_residual(&mut self.msac, &mut self.mv_cdf, reference);
        let mv = clip_mv(mv, block, &tile, &self.frame.geometry)?;
        let (max_ytx, uvtx, masks) = self.read_var_tx(b);
        b.tx = max_ytx;
        b.uvtx = uvtx;
        predict(&mut self.frame.planes, block, mv, &self.frame.geometry);
        self.copy_block_residual(b, has_chroma, (max_ytx, masks))?;
        if let Some(motion) = &mut self.frame.motion {
            motion.store_intrabc(block, mv);
        }

        let (ax, ly) = (bx..bx + bw4, by4..by4 + bh4);
        self.above.tx_intra[ax.clone()].fill(dim[2] as i8);
        self.left.tx_intra[ly.clone()].fill(dim[3] as i8);
        self.above.mode[ax.clone()].fill(DC_PRED as u8);
        self.left.mode[ly.clone()].fill(DC_PRED as u8);
        self.above.skip[ax].fill(u8::from(b.skip));
        self.left.skip[ly].fill(u8::from(b.skip));
        if has_chroma {
            let cbw4 = (bw4 + ss_x) >> ss_x;
            let cbh4 = (bh4 + ss_y) >> ss_y;
            let (cbx4, cby4) = (bx >> ss_x, by4 >> ss_y);
            self.above.uvmode[cbx4..cbx4 + cbw4].fill(DC_PRED as u8);
            self.left.uvmode[cby4..cby4 + cbh4].fill(DC_PRED as u8);
        }
        self.block_palette = BlockPalette::default();
        self.palette.finish_block(bx, by, bw4, bh4, &self.block_palette);
        Ok(())
    }

    fn read_segment_id(&mut self, have_top: bool, have_left: bool, skip: bool) -> usize {
        let header = self.info.header;
        let stride = self.frame.seg_stride;
        let at = self.by * stride + self.bx;
        let map = &self.frame.segments;
        let (predicted, ctx) = if have_left && have_top {
            let (l, a, al) = (map[at - 1], map[at - stride], map[at - stride - 1]);
            let ctx = if l == a && al == l {
                2
            } else if l == a || al == l || a == al {
                1
            } else {
                0
            };
            (if a == al { a } else { l }, ctx)
        } else if have_left {
            (map[at - 1], 0)
        } else if have_top {
            (map[at - stride], 0)
        } else {
            (0, 0)
        };
        if skip {
            return usize::from(predicted);
        }
        let diff = self.msac.symbol(&mut self.mode_cdf.seg_id[ctx], 7) as i32;
        let last_active = header.last_active_segment;
        let id = neg_deinterleave(diff, i32::from(predicted), last_active + 1);
        if id > last_active || !(0..8).contains(&id) { 0 } else { id as usize }
    }

    fn read_cdef_index(&mut self, bw4: usize, bh4: usize) {
        let (row, col) = (self.by >> 4, self.bx >> 4);
        let cols = self.frame.cdef_cols;
        let rows = self.frame.cdef_index.len() / cols;
        if self.frame.cdef_index[row * cols + col] != -1 {
            return;
        }
        let value = self.msac.bools(self.info.header.cdef_bits) as i8;
        let mut set = |r: usize, c: usize| {
            if r < rows && c < cols {
                self.frame.cdef_index[r * cols + c] = value;
            }
        };
        set(row, col);
        if bw4 > 16 {
            set(row, col + 1);
        }
        if bh4 > 16 {
            set(row + 1, col);
        }
        if bw4 == 32 && bh4 == 32 {
            set(row + 1, col + 1);
        }
    }

    fn read_delta(&mut self, cdf: DeltaCdf) -> i32 {
        let cdf = match cdf {
            DeltaCdf::Q => &mut self.mode_cdf.delta_q,
            DeltaCdf::Lf(i) => &mut self.mode_cdf.delta_lf[i],
        };
        let mut delta = self.msac.symbol(cdf, 3) as i32;
        if delta == 3 {
            let bits = 1 + self.msac.bools(3);
            delta = self.msac.bools(bits) as i32 + 1 + (1 << bits);
        }
        if delta != 0 && self.msac.bool_equi() {
            delta = -delta;
        }
        delta
    }

    fn read_deltas(&mut self, have_delta_q: bool) {
        let header = self.info.header;
        if !(header.delta_q_present && have_delta_q) {
            return;
        }
        let delta_q = self.read_delta(DeltaCdf::Q) << header.delta_q_res_log2;
        let qidx = (self.last_qidx as i32 + delta_q).clamp(1, 255) as u32;
        if header.delta_lf_present {
            let count =
                if header.delta_lf_multi { if self.info.layout == 0 { 2 } else { 4 } } else { 1 };
            for i in 0..count {
                let cdf = i + usize::from(header.delta_lf_multi);
                let delta = self.read_delta(DeltaCdf::Lf(cdf)) << header.delta_lf_res_log2;
                self.last_delta_lf[i] =
                    (i32::from(self.last_delta_lf[i]) + delta).clamp(-63, 63) as i8;
            }
        }
        if qidx != self.last_qidx {
            self.last_qidx = qidx;
            self.dequant = dequant_table(header, self.info.bit_depth, qidx);
        }
    }

    fn read_intra_modes(&mut self, b: &mut Block, has_chroma: bool) {
        let info = self.info;
        let header = info.header;
        let dim = BLOCK_DIMENSIONS[b.size];
        let (bw4, bh4) = (usize::from(dim[0]), usize::from(dim[1]));
        let (bx, by) = (self.bx, self.by);
        let by4 = by & 31;
        let directional = |mode: usize| (VERT_PRED..=VERT_LEFT_PRED).contains(&mode);

        let above_ctx = INTRA_MODE_CONTEXT[usize::from(self.above.mode[bx])];
        let left_ctx = INTRA_MODE_CONTEXT[usize::from(self.left.mode[by4])];
        b.y_mode = self.msac.symbol(&mut self.mode_cdf.kfym[above_ctx][left_ctx], 12);
        if dim[2] + dim[3] >= 2 && directional(b.y_mode) {
            let cdf = &mut self.mode_cdf.angle_delta[b.y_mode - VERT_PRED];
            b.y_angle = self.msac.symbol(cdf, 6) as i8 - 3;
        }

        if has_chroma {
            let cbw4 = (bw4 + info.ss_x) >> info.ss_x;
            let cbh4 = (bh4 + info.ss_y) >> info.ss_y;
            let cfl_allowed = if header.lossless[b.seg_id] {
                cbw4 == 1 && cbh4 == 1
            } else {
                CFL_ALLOWED_MASK & (1 << b.size) != 0
            };
            let cdf = &mut self.mode_cdf.uv_mode[usize::from(cfl_allowed)][b.y_mode];
            b.uv_mode = self.msac.symbol(cdf, 13 - usize::from(!cfl_allowed));
            if b.uv_mode == CFL_PRED {
                let sign = self.msac.symbol(&mut self.mode_cdf.cfl_sign, 7) + 1;
                let sign_u = (sign * 0x56) >> 8;
                let sign_v = sign - sign_u * 3;
                for (plane, (own, other)) in
                    [(sign_u, sign_v), (sign_v, sign_u)].into_iter().enumerate()
                {
                    if own == 0 {
                        continue;
                    }
                    let ctx = usize::from(own == 2) * 3 + other;
                    let alpha = self.msac.symbol(&mut self.mode_cdf.cfl_alpha[ctx], 15) as i8 + 1;
                    b.cfl_alpha[plane] = if own == 1 { -alpha } else { alpha };
                }
            } else if dim[2] + dim[3] >= 2 && directional(b.uv_mode) {
                let cdf = &mut self.mode_cdf.angle_delta[b.uv_mode - VERT_PRED];
                b.uv_angle = self.msac.symbol(cdf, 6) as i8 - 3;
            }
        }

        self.block_palette = BlockPalette::default();
        if header.allow_screen_content_tools && bw4.max(bh4) <= 16 && bw4 + bh4 >= 4 {
            let sz_ctx = usize::from(dim[2] + dim[3]) - 2;
            if b.y_mode == DC_PRED {
                let ctx = self.palette.y_context(bx, by);
                if self.msac.bool_adapt(&mut self.mode_cdf.pal_y[sz_ctx][ctx]) {
                    self.block_palette.y =
                        self.palette.read_y(&mut self.msac, &mut self.mode_cdf, sz_ctx, bx, by);
                }
            }
            if has_chroma && b.uv_mode == DC_PRED {
                let ctx = usize::from(self.block_palette.y.size > 0);
                if self.msac.bool_adapt(&mut self.mode_cdf.pal_uv[ctx]) {
                    let [u, v] =
                        self.palette.read_uv(&mut self.msac, &mut self.mode_cdf, sz_ctx, bx, by);
                    self.block_palette.u = u;
                    self.block_palette.v = v;
                }
            }
        }

        if b.y_mode == DC_PRED
            && self.block_palette.y.size == 0
            && dim[2].max(dim[3]) <= 3
            && info.seq.filter_intra
            && self.msac.bool_adapt(&mut self.mode_cdf.use_filter_intra[b.size])
        {
            b.y_mode = FILTER_PRED;
            b.y_angle = self.msac.symbol(&mut self.mode_cdf.filter_intra, 4) as i8;
        }

        let w4 = bw4.min(info.bw - bx);
        let h4 = bh4.min(info.bh - by);
        if self.block_palette.y.size > 0 {
            let area = IndexArea { block_w4: bw4, block_h4: bh4, visible_w4: w4, visible_h4: h4 };
            let size = self.block_palette.y.size;
            self.palette_indices[0] =
                read_indices(&mut self.msac, &mut self.mode_cdf, 0, size, area);
        }
        if has_chroma && self.block_palette.u.size > 0 {
            let (ss_x, ss_y) = (info.ss_x, info.ss_y);
            let area = IndexArea {
                block_w4: (bw4 + ss_x) >> ss_x,
                block_h4: (bh4 + ss_y) >> ss_y,
                visible_w4: (w4 + ss_x) >> ss_x,
                visible_h4: (h4 + ss_y) >> ss_y,
            };
            let size = self.block_palette.u.size;
            self.palette_indices[1] =
                read_indices(&mut self.msac, &mut self.mode_cdf, 1, size, area);
        }
    }

    fn plane_context(&self, plane: usize) -> PlaneContext {
        let info = self.info;
        let (ss_x, ss_y) = if plane == 0 { (0, 0) } else { (info.ss_x, info.ss_y) };
        PlaneContext {
            tile_right: 4 * (self.col_end >> ss_x),
            tile_bottom: 4 * (self.row_end >> ss_y),
            frame_width: (4 * info.bw) >> ss_x,
            frame_height: (4 * info.bh) >> ss_y,
            bit_depth: info.bit_depth,
            filter_edge: info.seq.intra_edge_filter,
        }
    }

    /// dav1d's recon_b_intra: predicts and adds the residual of every
    /// transform block, luma first, in 64x64 steps.
    fn reconstruct(
        &mut self,
        b: &Block,
        has_chroma: bool,
        edge_flags: u8,
    ) -> Result<(), DecodeError> {
        let info = self.info;
        let (ss_x, ss_y) = (info.ss_x, info.ss_y);
        let dim = BLOCK_DIMENSIONS[b.size];
        let (bw4, bh4) = (usize::from(dim[0]), usize::from(dim[1]));
        let (bx, by) = (self.bx, self.by);
        let by4 = by & 31;
        let w4 = bw4.min(info.bw - bx);
        let h4 = bh4.min(info.bh - by);
        let cw4 = (w4 + ss_x) >> ss_x;
        let ch4 = (h4 + ss_y) >> ss_y;
        let cbw4 = (bw4 + ss_x) >> ss_x;
        let cbh4 = (bh4 + ss_y) >> ss_y;
        let t_dim = TX_DIMENSIONS[b.tx];
        let uv_t_dim = TX_DIMENSIONS[b.uvtx];
        let (tw, th) = (usize::from(t_dim.w), usize::from(t_dim.h));
        let (uw, uh) = (usize::from(uv_t_dim.w), usize::from(uv_t_dim.h));
        let luma_context = self.plane_context(0);
        let chroma_context = self.plane_context(1);
        let smooth = |mode: u8, intra: bool| {
            intra && matches!(usize::from(mode), SMOOTH_PRED | SMOOTH_V_PRED | SMOOTH_H_PRED)
        };
        let y_smooth = smooth(self.above.mode[bx], true) || smooth(self.left.mode[by4], true);
        let uv_smooth = has_chroma
            && (smooth(self.above.uvmode[bx >> ss_x], true)
                || smooth(self.left.uvmode[by4 >> ss_y], true));

        for init_y in (0..h4).step_by(16) {
            let sub_h4 = h4.min(init_y + 16);
            let sub_ch4 = ch4.min((init_y + 16) >> ss_y);
            for init_x in (0..w4).step_by(16) {
                if self.block_palette.y.size > 0 {
                    let area = Area { x: 4 * bx, y: 4 * by, width: 4 * bw4, height: 4 * bh4 };
                    predict_palette(
                        &mut self.frame.planes[0],
                        area,
                        self.block_palette.y.colours(),
                        &self.palette_indices[0],
                    );
                }
                let sb_has_tr = if init_x + 16 < w4 {
                    true
                } else if init_y > 0 {
                    false
                } else {
                    edge_flags & EDGE_I444_TOP_HAS_RIGHT != 0
                };
                let sb_has_bl = if init_x > 0 {
                    false
                } else if init_y + 16 < h4 {
                    true
                } else {
                    edge_flags & EDGE_I444_LEFT_HAS_BOTTOM != 0
                };
                let sub_w4 = w4.min(init_x + 16);
                for y in (init_y..sub_h4).step_by(th) {
                    for x in (init_x..sub_w4).step_by(tw) {
                        let (tx_x, tx_y) = (bx + x, by + y);
                        if self.block_palette.y.size == 0 {
                            let edges = EdgeFlags {
                                have_left: tx_x > self.col_start,
                                have_top: tx_y > self.row_start,
                                have_top_right: !((y > init_y || !sb_has_tr) && x + tw >= sub_w4),
                                have_bottom_left: !(x > init_x || (!sb_has_bl && y + th >= sub_h4)),
                            };
                            let area =
                                Area { x: 4 * tx_x, y: 4 * tx_y, width: 4 * tw, height: 4 * th };
                            let plane = &mut self.frame.planes[0];
                            if b.y_mode == FILTER_PRED {
                                let mode = b.y_angle as usize;
                                predict_filter_intra(plane, &luma_context, area, edges, mode);
                            } else {
                                predict_intra(
                                    plane,
                                    &luma_context,
                                    area,
                                    edges,
                                    b.y_mode,
                                    b.y_angle,
                                    y_smooth,
                                );
                            }
                        }
                        let above = tx_x;
                        let left = by4 + y;
                        if b.skip {
                            self.above.lcoef[above..above + tw].fill(EMPTY_CONTEXT);
                            self.left.lcoef[left..left + th].fill(EMPTY_CONTEXT);
                            continue;
                        }
                        let written_w = tw.min(info.bw - tx_x);
                        let written_h = th.min(info.bh - tx_y);
                        self.residual(
                            b,
                            0,
                            b.tx,
                            (above, left),
                            (written_w, written_h),
                            (4 * tx_x, 4 * tx_y),
                            None,
                        )?;
                    }
                }

                if !has_chroma {
                    continue;
                }
                if b.uv_mode == CFL_PRED {
                    let furthest_r = ((cw4 << ss_x) + tw - 1) & !(tw - 1);
                    let furthest_b = ((ch4 << ss_y) + th - 1) & !(th - 1);
                    let area = Area {
                        x: 4 * (bx >> ss_x),
                        y: 4 * (by >> ss_y),
                        width: 4 * cbw4,
                        height: 4 * cbh4,
                    };
                    let ac = cfl_ac(
                        &self.frame.planes[0],
                        area,
                        cbw4 - (furthest_r >> ss_x),
                        cbh4 - (furthest_b >> ss_y),
                        ss_x == 1,
                        ss_y == 1,
                    );
                    let (xpos, ypos) = (bx >> ss_x, by >> ss_y);
                    let edges = EdgeFlags {
                        have_left: xpos > self.col_start >> ss_x,
                        have_top: ypos > self.row_start >> ss_y,
                        have_top_right: false,
                        have_bottom_left: false,
                    };
                    let area = Area { width: 4 * uw, height: 4 * uh, ..area };
                    for plane in 0..2 {
                        if b.cfl_alpha[plane] != 0 {
                            predict_cfl(
                                &mut self.frame.planes[1 + plane],
                                &chroma_context,
                                area,
                                edges,
                                &ac,
                                b.cfl_alpha[plane],
                            );
                        }
                    }
                } else if self.block_palette.u.size > 0 {
                    let area = Area {
                        x: 4 * (bx >> ss_x),
                        y: 4 * (by >> ss_y),
                        width: 4 * cbw4,
                        height: 4 * cbh4,
                    };
                    for (plane, palette) in [(1, self.block_palette.u), (2, self.block_palette.v)] {
                        predict_palette(
                            &mut self.frame.planes[plane],
                            area,
                            palette.colours(),
                            &self.palette_indices[1],
                        );
                    }
                }

                let layout_shift = info.layout - 1;
                let uv_sb_has_tr = if ((init_x + 16) >> ss_x) < cw4 {
                    true
                } else if init_y > 0 {
                    false
                } else {
                    edge_flags & (EDGE_I420_TOP_HAS_RIGHT >> layout_shift) != 0
                };
                let uv_sb_has_bl = if init_x > 0 {
                    false
                } else if ((init_y + 16) >> ss_y) < ch4 {
                    true
                } else {
                    edge_flags & (EDGE_I420_LEFT_HAS_BOTTOM >> layout_shift) != 0
                };
                let sub_cw4 = cw4.min((init_x + 16) >> ss_x);
                let (start_x, start_y) = (init_x >> ss_x, init_y >> ss_y);
                for plane in 0..2 {
                    for y in (start_y..sub_ch4).step_by(uh) {
                        for x in (start_x..sub_cw4).step_by(uw) {
                            let (cx, cy) = ((bx >> ss_x) + x, (by >> ss_y) + y);
                            let luma_x = bx + init_x + ((x - start_x) << ss_x);
                            let luma_y = by + init_y + ((y - start_y) << ss_y);
                            let predicted = (b.uv_mode == CFL_PRED && b.cfl_alpha[plane] != 0)
                                || self.block_palette.u.size > 0;
                            if !predicted {
                                let edges = EdgeFlags {
                                    have_left: cx > self.col_start >> ss_x,
                                    have_top: cy > self.row_start >> ss_y,
                                    have_top_right: !((y > start_y || !uv_sb_has_tr)
                                        && x + uw >= sub_cw4),
                                    have_bottom_left: !(x > start_x
                                        || (!uv_sb_has_bl && y + uh >= sub_ch4)),
                                };
                                let mode = if b.uv_mode == CFL_PRED { DC_PRED } else { b.uv_mode };
                                let area =
                                    Area { x: 4 * cx, y: 4 * cy, width: 4 * uw, height: 4 * uh };
                                predict_intra(
                                    &mut self.frame.planes[1 + plane],
                                    &chroma_context,
                                    area,
                                    edges,
                                    mode,
                                    b.uv_angle,
                                    uv_smooth,
                                );
                            }
                            let above = cx;
                            let left = (by4 >> ss_y) + y;
                            if b.skip {
                                self.above.ccoef[plane][above..above + uw].fill(EMPTY_CONTEXT);
                                self.left.ccoef[plane][left..left + uh].fill(EMPTY_CONTEXT);
                                continue;
                            }
                            let written_w = uw.min((info.bw - luma_x + ss_x) >> ss_x);
                            let written_h = uh.min((info.bh - luma_y + ss_y) >> ss_y);
                            self.residual(
                                b,
                                1 + plane,
                                b.uvtx,
                                (above, left),
                                (written_w, written_h),
                                (4 * cx, 4 * cy),
                                None,
                            )?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// dav1d's read_tx_tree: the split flags of one largest transform of a
    /// block-copy block, which also updates the transform-size contexts.
    fn read_tx_tree(
        &mut self,
        from: usize,
        depth: usize,
        masks: &mut [u16; 2],
        (x_off, y_off): (usize, usize),
    ) {
        let dim = TX_DIMENSIONS[from];
        let (txw, txh) = (dim.lw, dim.lh);
        let (bx, by4) = (self.bx, self.by & 31);
        let split = if depth < 2 && from > TX_4X4 {
            let category = 2 * (TX_64X64 - usize::from(dim.max)) - depth;
            let ctx = usize::from(self.above.tx[bx] < txw) + usize::from(self.left.tx[by4] < txh);
            let split = self.msac.bool_adapt(&mut self.mode_cdf.txpart[category][ctx]);
            if split {
                masks[depth] |= 1 << (y_off * 4 + x_off);
            }
            split
        } else {
            false
        };
        if split && usize::from(dim.max) > TX_8X8 {
            let sub = usize::from(dim.sub);
            let (sw, sh) = (usize::from(TX_DIMENSIONS[sub].w), usize::from(TX_DIMENSIONS[sub].h));
            let (bw, bh) = (self.info.bw, self.info.bh);
            self.read_tx_tree(sub, depth + 1, masks, (x_off * 2, y_off * 2));
            self.bx += sw;
            if txw >= txh && self.bx < bw {
                self.read_tx_tree(sub, depth + 1, masks, (x_off * 2 + 1, y_off * 2));
            }
            self.bx -= sw;
            self.by += sh;
            if txh >= txw && self.by < bh {
                self.read_tx_tree(sub, depth + 1, masks, (x_off * 2, y_off * 2 + 1));
                self.bx += sw;
                if txw >= txh && self.bx < bw {
                    self.read_tx_tree(sub, depth + 1, masks, (x_off * 2 + 1, y_off * 2 + 1));
                }
                self.bx -= sw;
            }
            self.by -= sh;
        } else {
            let (w, h) = (1 << dim.lw, 1 << dim.lh);
            let (value_w, value_h) = if split { (0, 0) } else { (txw, txh) };
            self.above.tx[bx..bx + w].fill(value_w);
            self.left.tx[by4..by4 + h].fill(value_h);
        }
    }

    /// dav1d's read_vartx_tree: the luma transform tree of a block-copy block.
    /// Returns the largest luma transform, the chroma transform and the
    /// split masks of the first two levels.
    fn read_var_tx(&mut self, b: &Block) -> (usize, usize, [u16; 2]) {
        let info = self.info;
        let header = info.header;
        let dim = BLOCK_DIMENSIONS[b.size];
        let (bw4, bh4) = (usize::from(dim[0]), usize::from(dim[1]));
        let (bx, by) = (self.bx, self.by);
        let by4 = by & 31;
        let mut masks = [0; 2];
        let mut max_ytx = usize::from(MAX_TXFM_SIZE_FOR_BS[b.size][0]);
        let mut uvtx = usize::from(MAX_TXFM_SIZE_FOR_BS[b.size][info.layout]);
        if !b.skip && (header.lossless[b.seg_id] || max_ytx == TX_4X4) {
            max_ytx = TX_4X4;
            uvtx = TX_4X4;
            if header.tx_mode_select {
                self.above.tx[bx..bx + bw4].fill(0);
                self.left.tx[by4..by4 + bh4].fill(0);
            }
        } else if !header.tx_mode_select || b.skip {
            if header.tx_mode_select {
                self.above.tx[bx..bx + bw4].fill(dim[2]);
                self.left.tx[by4..by4 + bh4].fill(dim[3]);
            }
        } else {
            let ytx = TX_DIMENSIONS[max_ytx];
            for (y_off, y) in (0..bh4).step_by(usize::from(ytx.h)).enumerate() {
                for (x_off, x) in (0..bw4).step_by(usize::from(ytx.w)).enumerate() {
                    self.bx = bx + x;
                    self.by = by + y;
                    self.read_tx_tree(max_ytx, 0, &mut masks, (x_off, y_off));
                }
            }
            self.bx = bx;
            self.by = by;
        }
        (max_ytx, uvtx, masks)
    }

    /// dav1d's read_coef_tree: the residual of one transform-tree node.
    fn read_coef_tree(
        &mut self,
        b: &Block,
        tx: usize,
        depth: usize,
        masks: [u16; 2],
        (x_off, y_off): (usize, usize),
    ) -> Result<(), DecodeError> {
        let dim = TX_DIMENSIONS[tx];
        let (txw, txh) = (usize::from(dim.w), usize::from(dim.h));
        let bit = y_off * 4 + x_off;
        let split = depth < 2 && bit < 16 && masks[depth] & (1 << bit) != 0;
        let (bw, bh) = (self.info.bw, self.info.bh);
        if split {
            let sub = usize::from(dim.sub);
            let (sw, sh) = (usize::from(TX_DIMENSIONS[sub].w), usize::from(TX_DIMENSIONS[sub].h));
            self.read_coef_tree(b, sub, depth + 1, masks, (x_off * 2, y_off * 2))?;
            self.bx += sw;
            if txw >= txh && self.bx < bw {
                self.read_coef_tree(b, sub, depth + 1, masks, (x_off * 2 + 1, y_off * 2))?;
            }
            self.bx -= sw;
            self.by += sh;
            if txh >= txw && self.by < bh {
                self.read_coef_tree(b, sub, depth + 1, masks, (x_off * 2, y_off * 2 + 1))?;
                self.bx += sw;
                if txw >= txh && self.bx < bw {
                    self.read_coef_tree(b, sub, depth + 1, masks, (x_off * 2 + 1, y_off * 2 + 1))?;
                }
                self.bx -= sw;
            }
            self.by -= sh;
            return Ok(());
        }
        let (bx, by) = (self.bx, self.by);
        let written = (txw.min(bw - bx), txh.min(bh - by));
        let tx_type = self.residual(b, 0, tx, (bx, by & 31), written, (4 * bx, 4 * by), Some(0))?;
        self.tx_types.record(bx, by, tx, tx_type);
        Ok(())
    }

    /// recon_b_inter's residual half for a block-copy block: the luma
    /// transform tree, then both chroma planes, per 64x64 area.
    fn copy_block_residual(
        &mut self,
        b: &Block,
        has_chroma: bool,
        (max_ytx, masks): (usize, [u16; 2]),
    ) -> Result<(), DecodeError> {
        let info = self.info;
        let (ss_x, ss_y) = (info.ss_x, info.ss_y);
        let dim = BLOCK_DIMENSIONS[b.size];
        let (bw4, bh4) = (usize::from(dim[0]), usize::from(dim[1]));
        let (bx, by) = (self.bx, self.by);
        let by4 = by & 31;
        let cbw4 = (bw4 + ss_x) >> ss_x;
        let cbh4 = (bh4 + ss_y) >> ss_y;
        if b.skip {
            self.above.lcoef[bx..bx + bw4].fill(EMPTY_CONTEXT);
            self.left.lcoef[by4..by4 + bh4].fill(EMPTY_CONTEXT);
            if has_chroma {
                let (cbx4, cby4) = (bx >> ss_x, by4 >> ss_y);
                for plane in 0..2 {
                    self.above.ccoef[plane][cbx4..cbx4 + cbw4].fill(EMPTY_CONTEXT);
                    self.left.ccoef[plane][cby4..cby4 + cbh4].fill(EMPTY_CONTEXT);
                }
            }
            return Ok(());
        }
        let w4 = bw4.min(info.bw - bx);
        let h4 = bh4.min(info.bh - by);
        let cw4 = (w4 + ss_x) >> ss_x;
        let ch4 = (h4 + ss_y) >> ss_y;
        let ytx = TX_DIMENSIONS[max_ytx];
        let uv_dim = TX_DIMENSIONS[b.uvtx];
        let (uw, uh) = (usize::from(uv_dim.w), usize::from(uv_dim.h));
        for init_y in (0..bh4).step_by(16) {
            for init_x in (0..bw4).step_by(16) {
                let rows = (init_y..h4.min(init_y + 16)).step_by(usize::from(ytx.h));
                for (row, y) in rows.enumerate() {
                    let cols = (init_x..w4.min(init_x + 16)).step_by(usize::from(ytx.w));
                    for (col, x) in cols.enumerate() {
                        self.bx = bx + x;
                        self.by = by + y;
                        let offsets =
                            (col + usize::from(init_x > 0), row + usize::from(init_y > 0));
                        let result = self.read_coef_tree(b, max_ytx, 0, masks, offsets);
                        self.bx = bx;
                        self.by = by;
                        result?;
                    }
                }
                if !has_chroma {
                    continue;
                }
                let (start_x, start_y) = (init_x >> ss_x, init_y >> ss_y);
                for plane in 0..2 {
                    for y in (start_y..ch4.min((init_y + 16) >> ss_y)).step_by(uh) {
                        for x in (start_x..cw4.min((init_x + 16) >> ss_x)).step_by(uw) {
                            let luma_x = bx + init_x + ((x - start_x) << ss_x);
                            let luma_y = by + init_y + ((y - start_y) << ss_y);
                            let luma_type =
                                self.tx_types.luma_type_at(bx + (x << ss_x), by + (y << ss_y));
                            let (cx, cy) = ((bx >> ss_x) + x, (by >> ss_y) + y);
                            let written = (
                                uw.min((info.bw - luma_x + ss_x) >> ss_x),
                                uh.min((info.bh - luma_y + ss_y) >> ss_y),
                            );
                            self.residual(
                                b,
                                1 + plane,
                                b.uvtx,
                                (cx, (by4 >> ss_y) + y),
                                written,
                                (4 * cx, 4 * cy),
                                Some(luma_type),
                            )?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Decodes one transform block's coefficients, updates the coefficient
    /// contexts over `written` 4x4 units and adds the residual at `position`.
    /// `inter` selects the inter (block copy) syntax and carries the luma
    /// transform type chroma derives its own from. Returns the type.
    #[allow(clippy::too_many_arguments, reason = "the transform block's coordinates")]
    fn residual(
        &mut self,
        b: &Block,
        plane: usize,
        tx: usize,
        (above, left): (usize, usize),
        (written_w, written_h): (usize, usize),
        (x, y): (usize, usize),
        inter: Option<usize>,
    ) -> Result<usize, DecodeError> {
        let info = self.info;
        let header = info.header;
        let dim = TX_DIMENSIONS[tx];
        let (tw, th) = (usize::from(dim.w), usize::from(dim.h));
        let params = CoefficientParams {
            tx_size: tx,
            block_size: b.size,
            plane,
            subsampled_x: info.ss_x == 1,
            subsampled_y: info.ss_y == 1,
            y_mode: b.y_mode,
            filter_mode: if b.y_mode == FILTER_PRED { b.y_angle as usize } else { 0 },
            uv_mode: b.uv_mode,
            lossless: header.lossless[b.seg_id],
            segment_qindex: header.qindex[b.seg_id],
            reduced_tx_set: header.reduced_tx_set,
            dequant: self.dequant[b.seg_id][plane],
            quantizer_matrix: header
                .quantizer_matrix
                .filter(|_| !header.lossless[b.seg_id])
                .and_then(|levels| quantizer_matrix(levels[plane], plane, tx)),
            bit_depth: info.bit_depth,
        };
        let (above_ctx, left_ctx) = if plane == 0 {
            (&mut self.above.lcoef, &mut self.left.lcoef)
        } else {
            (&mut self.above.ccoef[plane - 1], &mut self.left.ccoef[plane - 1])
        };
        let (above_slice, left_slice) = (&above_ctx[above..above + tw], &left_ctx[left..left + th]);
        let decoded = match inter {
            None => decode_coefficients(
                &mut self.msac,
                &mut self.mode_cdf,
                &mut self.coef_cdf,
                above_slice,
                left_slice,
                &params,
                &mut self.coefficients,
            ),
            Some(luma_tx_type) => decode_inter_coefficients(
                &mut self.msac,
                &mut self.mode_cdf,
                &mut self.coef_cdf,
                above_slice,
                left_slice,
                &params,
                luma_tx_type,
                &mut self.coefficients,
            ),
        };
        above_ctx[above..above + written_w].fill(decoded.context);
        left_ctx[left..left + written_h].fill(decoded.context);
        if decoded.eob.is_some() {
            let buffer = &mut self.frame.planes[plane];
            let stride = buffer.stride;
            inverse_transform_add(
                &mut buffer.data[y * stride + x..],
                stride,
                &mut self.coefficients,
                tx,
                decoded.tx_type,
                info.bit_depth,
            );
        }
        Ok(decoded.tx_type)
    }
}

/// dav1d's init_quant_tables: dequantizer steps of every segment.
fn dequant_table(header: &FrameHeader, bit_depth: u8, qindex: u32) -> [[[u16; 2]; 3]; 8] {
    std::array::from_fn(|segment| {
        let delta = if header.segmentation { header.segments[segment].delta_q } else { 0 };
        dequant_factors(bit_depth, qindex, delta, &header.delta_q)
    })
}

enum DeltaCdf {
    Q,
    Lf(usize),
}

/// Probability of a split when only the top half fits (dav1d's
/// gather_top_partition_prob, on inverted CDFs).
fn gather_top_partition_prob(cdf: &[u16], level: usize) -> u32 {
    let at = |i: usize| u32::from(cdf[i]);
    let mut out = at(PARTITION_V - 1) - at(PARTITION_T_TOP_SPLIT);
    out += at(PARTITION_T_LEFT_SPLIT - 1);
    if level != BL_128X128 {
        out += at(PARTITION_V4 - 1) - at(PARTITION_T_RIGHT_SPLIT);
    }
    out
}

/// The same when only the left half fits.
fn gather_left_partition_prob(cdf: &[u16], level: usize) -> u32 {
    let at = |i: usize| u32::from(cdf[i]);
    let mut out = at(PARTITION_H - 1) - at(PARTITION_H);
    out += at(PARTITION_SPLIT - 1) - at(PARTITION_T_LEFT_SPLIT);
    if level != BL_128X128 {
        out += at(PARTITION_H4 - 1) - at(PARTITION_H4);
    }
    out
}

fn neg_deinterleave(diff: i32, reference: i32, max: i32) -> i32 {
    if reference == 0 {
        return diff;
    }
    if reference >= max - 1 {
        return max - diff - 1;
    }
    let near = if 2 * reference < max { 2 * reference } else { 2 * (max - reference - 1) };
    if diff <= near {
        return if diff & 1 == 1 { reference + ((diff + 1) >> 1) } else { reference - (diff >> 1) };
    }
    if 2 * reference < max { diff } else { max - (diff + 1) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cfl_mask_matches_dav1d() {
        let sizes = [7, 8, 9, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21];
        let mask = sizes.iter().fold(0_u32, |mask, &bs| mask | 1 << bs);
        assert_eq!(mask, CFL_ALLOWED_MASK);
    }

    #[test]
    fn edge_tree_matches_dav1d_root() {
        let root = EdgeNode::new(BL_64X64, true, false);
        assert_eq!(root.o, EDGE_ALL_TOP_HAS_RIGHT);
        // The top-right quarter of a root keeps its top-right neighbour only
        // through the root; the bottom-right one never has it.
        assert!(root.child(1).top_has_right);
        assert!(!root.child(3).top_has_right);
        assert!(root.child(0).left_has_bottom);
        assert!(!root.child(2).left_has_bottom);
    }

    #[test]
    fn neg_deinterleave_inverts_the_encoder_mapping() {
        // Reference 3 of 8: diffs alternate around the prediction.
        let decoded: Vec<i32> = (0..8).map(|d| neg_deinterleave(d, 3, 8)).collect();
        assert_eq!(decoded, [3, 4, 2, 5, 1, 6, 0, 7]);
    }
}
