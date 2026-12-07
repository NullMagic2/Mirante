//! Module: mirante_format_avif::av1::quant
//! Purpose: Dequantizer steps per plane and the quantizer matrix of a block.
//! Created: 2026-12-06
//! Architecture: Ports decode.c's init_quant_tables and qm.c's table choice
//! from dav1d (BSD-2-Clause) over the generated quant_tables.rs.

use super::quant_tables::{
    DQ_TABLE, QM_4X4, QM_4X8, QM_4X16, QM_8X4, QM_8X8, QM_8X16, QM_8X32, QM_16X4, QM_16X8,
    QM_16X16, QM_16X32, QM_32X8, QM_32X16, QM_32X32,
};
use super::types::{
    RTX_4X8, RTX_4X16, RTX_8X4, RTX_8X16, RTX_8X32, RTX_16X4, RTX_16X8, RTX_16X32, RTX_16X64,
    RTX_32X8, RTX_32X16, RTX_32X64, RTX_64X16, RTX_64X32, TX_4X4, TX_8X8, TX_16X16, TX_32X32,
    TX_64X64,
};

const MAX_QINDEX: i32 = 255;
/// Quantizer matrix level 15 means flat, i.e. no matrix.
const FLAT_MATRIX_LEVEL: u32 = 15;

/// [dc, ac] steps of the y, u, v planes. `qindex` is base_q or the superblock's
/// delta_q-adjusted qindex; `segment_delta_q` is 0 without segmentation;
/// `plane_deltas` are the header's [dc, ac] deltas (luma's AC delta is unused).
pub fn dequant_factors(
    bit_depth: u8,
    qindex: u32,
    segment_delta_q: i32,
    plane_deltas: &[[i32; 2]; 3],
) -> [[u16; 2]; 3] {
    let depth_index = usize::from((bit_depth - 8) / 2);
    let clip = |value: i32| value.clamp(0, MAX_QINDEX) as usize;
    let y_ac = clip(qindex as i32 + segment_delta_q);
    std::array::from_fn(|plane| {
        let [dc_delta, ac_delta] = plane_deltas[plane];
        let ac = if plane == 0 { y_ac } else { clip(y_ac as i32 + ac_delta) };
        let dc = clip(y_ac as i32 + dc_delta);
        [DQ_TABLE[depth_index][dc][0], DQ_TABLE[depth_index][ac][1]]
    })
}

/// The quantizer matrix of `level` (the header's qm_y/qm_u/qm_v) for a plane
/// and transform size, in dav1d's transposed coefficient order; None if flat.
/// Rectangles take the matrix named the other way round because of that order.
pub fn quantizer_matrix(level: u32, plane: usize, tx_size: usize) -> Option<&'static [u8]> {
    if level >= FLAT_MATRIX_LEVEL {
        return None;
    }
    let level = level as usize;
    let chroma = usize::from(plane > 0);
    let matrix: &'static [u8] = match tx_size {
        TX_4X4 => &QM_4X4[level][chroma],
        TX_8X8 => &QM_8X8[level][chroma],
        TX_16X16 => &QM_16X16[level][chroma],
        TX_32X32 | TX_64X64 | RTX_32X64 | RTX_64X32 => &QM_32X32[level][chroma],
        RTX_4X8 => &QM_8X4[level][chroma],
        RTX_8X4 => &QM_4X8[level][chroma],
        RTX_4X16 => &QM_16X4[level][chroma],
        RTX_16X4 => &QM_4X16[level][chroma],
        RTX_8X16 => &QM_16X8[level][chroma],
        RTX_16X8 => &QM_8X16[level][chroma],
        RTX_8X32 => &QM_32X8[level][chroma],
        RTX_32X8 => &QM_8X32[level][chroma],
        RTX_16X32 | RTX_16X64 => &QM_32X16[level][chroma],
        RTX_32X16 | RTX_64X16 => &QM_16X32[level][chroma],
        _ => panic!("no transform size {tx_size}"),
    };
    Some(matrix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dequant_steps_match_dav1d_table() {
        // dav1d_dq_tbl[0][0] = {4, 4}, [0][255] = {1336, 1828}, [2][255] = {21387, 29247}.
        let none = [[0; 2]; 3];
        assert_eq!(dequant_factors(8, 0, 0, &none), [[4, 4]; 3]);
        assert_eq!(dequant_factors(8, 255, 0, &none)[0], [1336, 1828]);
        assert_eq!(dequant_factors(12, 250, 20, &none)[2], [21387, 29247]);
        // Deltas apply on top of the segment's qindex and clip to 0..=255.
        let deltas = [[-10, 99], [5, -3], [0, 0]];
        let steps = dequant_factors(10, 20, -15, &deltas);
        assert_eq!(steps[0], [DQ_TABLE[1][0][0], DQ_TABLE[1][5][1]]);
        assert_eq!(steps[1], [DQ_TABLE[1][10][0], DQ_TABLE[1][2][1]]);
    }

    #[test]
    fn matrices_cover_the_coded_area() {
        for (tx_size, info) in crate::av1::types::TX_DIMENSIONS.iter().enumerate() {
            let coded = usize::from(info.w.min(8)) * usize::from(info.h.min(8)) * 16;
            assert_eq!(quantizer_matrix(0, 1, tx_size).map(<[u8]>::len), Some(coded));
        }
        assert!(quantizer_matrix(FLAT_MATRIX_LEVEL, 0, TX_4X4).is_none());
    }
}
