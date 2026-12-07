//! Module: mirante_format_avif::av1::frame
//! Purpose: Decodes one AV1 intra frame (what an AVIF image item holds) into
//! sample planes cropped to the picture size.
//! Created: 2026-12-06
//! Architecture: Parses the OBUs, decodes every tile into the full frame,
//! then runs the loop filters over the whole frame in dav1d's order:
//! deblocking, CDEF, loop restoration. Film grain is not synthesised.

use super::bits::BitReader;
use super::block::{FrameInfo, FrameState, Tile};
use super::cdef::{CdefParams, cdef};
use super::cdf_tables::{DEFAULT_COEF, DEFAULT_MODE};
use super::deblock::{FrameFormat, MiGrid, deblock};
use super::intrabc::{FrameGeometry, MotionField};
use super::obu::{
    FrameHeader, OBU_FRAME, OBU_FRAME_HEADER, OBU_SEQUENCE_HEADER, OBU_TILE_GROUP, SequenceHeader,
    frame_header, obus, sequence_header, tiles,
};
use super::restoration::{FrameRestoration, restore};
use super::types::PlaneBuf;
use mirante_core::DecodeError;

/// A decoded frame: one plane for monochrome, otherwise Y, U and V, each
/// cropped to its picture size.
pub struct Picture {
    pub bit_depth: u8,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub planes: Vec<PlaneBuf>,
}

fn corrupt(reason: &str) -> DecodeError {
    DecodeError::corrupt(format!("AV1: {reason}"))
}

/// Decodes the frame in `data`; `config` holds the configuration OBUs of
/// the av1C box, which usually repeat the sequence header.
pub fn decode(config: &[u8], data: &[u8]) -> Result<Picture, DecodeError> {
    let mut seq: Option<SequenceHeader> = None;
    let mut frame: Option<(FrameHeader, Vec<&[u8]>)> = None;
    for chunk in [config, data] {
        for obu in obus(chunk)? {
            match obu.kind {
                OBU_SEQUENCE_HEADER => seq = Some(sequence_header(obu.payload)?),
                OBU_FRAME_HEADER | OBU_FRAME if frame.is_none() => {
                    let seq =
                        seq.as_ref().ok_or_else(|| corrupt("frame before sequence header"))?;
                    let mut reader = BitReader::new(obu.payload);
                    let header = frame_header(&mut reader, seq)?;
                    let list = if obu.kind == OBU_FRAME {
                        reader.align();
                        tiles(&mut reader, obu.payload, &header.tiling)?
                    } else {
                        Vec::new()
                    };
                    frame = Some((header, list));
                }
                OBU_TILE_GROUP => {
                    let (header, list) =
                        frame.as_mut().ok_or_else(|| corrupt("tile group before frame header"))?;
                    if !list.is_empty() {
                        return Err(DecodeError::unsupported("AV1 frames in several tile groups"));
                    }
                    let mut reader = BitReader::new(obu.payload);
                    *list = tiles(&mut reader, obu.payload, &header.tiling)?;
                }
                _ => {}
            }
        }
    }
    let seq = seq.ok_or_else(|| corrupt("no sequence header"))?;
    let (header, list) = frame.ok_or_else(|| corrupt("no frame"))?;
    if list.is_empty() {
        return Err(corrupt("no tile data"));
    }
    reconstruct(&seq, &header, &list)
}

fn reconstruct(
    seq: &SequenceHeader,
    header: &FrameHeader,
    tile_data: &[&[u8]],
) -> Result<Picture, DecodeError> {
    let (width, height) = (header.width, header.height);
    let (ssx, ssy) = (seq.subsampling_x, seq.subsampling_y);
    let layout = match (seq.monochrome, ssx, ssy) {
        (true, ..) => 0,
        (false, true, true) => 1,
        (false, true, false) => 2,
        (false, false, false) => 3,
        (false, false, true) => return Err(corrupt("invalid subsampling")),
    };
    let info = FrameInfo {
        seq,
        header,
        layout,
        ss_x: usize::from(ssx),
        ss_y: usize::from(ssy),
        bw: width.div_ceil(8) * 2,
        bh: height.div_ceil(8) * 2,
        bit_depth: seq.bit_depth,
    };
    let plane_count = if layout == 0 { 1 } else { 3 };
    let mut plane_sizes = vec![(width, height)];
    if plane_count == 3 {
        let chroma = ((width + info.ss_x) >> info.ss_x, (height + info.ss_y) >> info.ss_y);
        plane_sizes.extend([chroma, chroma]);
    }

    // Planes cover whole superblocks: transform blocks never cross one.
    let sb = if seq.sb128 { 128 } else { 64 };
    let (alloc_w, alloc_h) =
        ((4 * info.bw).next_multiple_of(sb), (4 * info.bh).next_multiple_of(sb));
    let planes = (0..plane_count)
        .map(|plane| {
            let (sx, sy) = if plane == 0 { (0, 0) } else { (info.ss_x, info.ss_y) };
            PlaneBuf::new(alloc_w >> sx, alloc_h >> sy)
        })
        .collect();
    let cdef_cols = info.bw.div_ceil(16);
    let geometry =
        FrameGeometry::new(width, height, plane_count == 3, (ssx, ssy), seq.bit_depth, seq.sb128);
    let motion = header.allow_intrabc.then(|| MotionField::new(&geometry));
    let mut state = FrameState {
        planes,
        mi: MiGrid::new(info.bw, info.bh),
        segments: vec![0; info.bw * info.bh],
        seg_stride: info.bw,
        cdef_index: vec![-1; cdef_cols * info.bh.div_ceil(16)],
        cdef_cols,
        restoration: FrameRestoration::new(
            header.restoration_type,
            header.restoration_unit_log2,
            &plane_sizes,
            ssx,
            ssy,
        )?,
        geometry,
        motion,
    };

    let qcat = usize::from(header.base_q > 20)
        + usize::from(header.base_q > 60)
        + usize::from(header.base_q > 120);
    let coef_cdf = &DEFAULT_COEF[qcat];
    let tiling = &header.tiling;
    if tile_data.len() != tiling.cols * tiling.rows {
        return Err(corrupt("tile count"));
    }
    let shift = if seq.sb128 { 5 } else { 4 };
    for (index, data) in tile_data.iter().enumerate() {
        let (row, col) = (index / tiling.cols, index % tiling.cols);
        let cols = (tiling.col_starts[col] << shift, tiling.col_starts[col + 1] << shift);
        let rows = (tiling.row_starts[row] << shift, tiling.row_starts[row + 1] << shift);
        Tile::new(&info, &mut state, data, cols, rows, &DEFAULT_MODE, coef_cdf).decode()?;
    }

    let format = FrameFormat {
        width,
        height,
        subsampling_x: ssx,
        subsampling_y: ssy,
        bit_depth: u32::from(seq.bit_depth),
    };
    let mut planes = state.planes;
    if header.filter_level[0] != 0 || header.filter_level[1] != 0 {
        deblock(&mut planes, &state.mi, &format, header.sharpness)?;
    }
    let restoring = state.restoration.planes.iter().any(Option::is_some);
    let deblocked = if seq.cdef || restoring { planes.clone() } else { Vec::new() };
    if seq.cdef {
        let params = CdefParams {
            damping: header.cdef_damping,
            y_strengths: &header.cdef_y,
            uv_strengths: &header.cdef_uv,
            cdef_index: &state.cdef_index,
        };
        cdef(&deblocked, &mut planes, &state.mi, &format, &params)?;
    }
    if restoring {
        restore(
            &mut planes,
            &deblocked,
            &plane_sizes,
            ssy,
            seq.bit_depth,
            &state.restoration.planes,
        )?;
    }

    let planes = planes
        .iter()
        .zip(&plane_sizes)
        .map(|(plane, &(w, h))| {
            let mut out = PlaneBuf::new(w, h);
            for y in 0..h {
                out.data[y * w..(y + 1) * w]
                    .copy_from_slice(&plane.data[y * plane.stride..y * plane.stride + w]);
            }
            out
        })
        .collect();
    Ok(Picture { bit_depth: seq.bit_depth, subsampling_x: ssx, subsampling_y: ssy, planes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// The first frame of an IVF file.
    fn ivf_frame(file: &[u8]) -> &[u8] {
        let header = usize::from(u16::from_le_bytes([file[6], file[7]]));
        let size = u32::from_le_bytes(file[header..header + 4].try_into().unwrap()) as usize;
        &file[header + 12..header + 12 + size]
    }

    /// Our planes in the layout ffmpeg writes raw video: plane after plane,
    /// one byte per sample at 8 bits, little-endian u16 above.
    fn raw(picture: &Picture) -> Vec<u8> {
        let mut out = Vec::new();
        for plane in &picture.planes {
            for &sample in &plane.data {
                if picture.bit_depth == 8 {
                    out.push(sample as u8);
                } else {
                    out.extend(sample.to_le_bytes());
                }
            }
        }
        out
    }

    fn describe_mismatch(picture: &Picture, ours: &[u8], reference: &[u8]) -> String {
        let bytes = if picture.bit_depth == 8 { 1 } else { 2 };
        let first = ours.iter().zip(reference).position(|(a, b)| a != b).unwrap_or(0) / bytes;
        let differing = ours.iter().zip(reference).filter(|(a, b)| a != b).count();
        let mut offset = first;
        for (index, plane) in picture.planes.iter().enumerate() {
            if offset < plane.data.len() {
                let (x, y) = (offset % plane.width, offset / plane.width);
                return format!(
                    "plane {index} first differs at ({x}, {y}); {differing} bytes differ"
                );
            }
            offset -= plane.data.len();
        }
        format!("sizes differ: {} vs {}", ours.len(), reference.len())
    }

    /// Decodes every `*.ivf` in MIRANTE_AV1_CASES and compares it with the
    /// matching `*.yuv` that dav1d produced.
    #[test]
    #[ignore = "needs MIRANTE_AV1_CASES: IVF files with dav1d reference decodes"]
    fn matches_reference_decodes() {
        let dir = std::env::var("MIRANTE_AV1_CASES").expect("MIRANTE_AV1_CASES");
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "ivf"))
            .collect();
        entries.sort();
        let only = std::env::var("MIRANTE_AV1_ONLY").ok();
        let mut failures = Vec::new();
        for path in entries {
            let name = path.file_stem().unwrap().to_string_lossy().into_owned();
            if only.as_ref().is_some_and(|only| !name.contains(only.as_str())) {
                continue;
            }
            let reference = std::fs::read(Path::new(&dir).join(format!("{name}.yuv"))).unwrap();
            let file = std::fs::read(&path).unwrap();
            let outcome = std::panic::catch_unwind(|| decode(&[], ivf_frame(&file)));
            let verdict = match outcome {
                Err(_) => "panicked".to_owned(),
                Ok(Err(error)) => format!("error: {error}"),
                Ok(Ok(picture)) => {
                    let ours = raw(&picture);
                    if ours == reference {
                        "ok".to_owned()
                    } else {
                        describe_mismatch(&picture, &ours, &reference)
                    }
                }
            };
            println!("{name}: {verdict}");
            if verdict != "ok" {
                failures.push(name);
            }
        }
        assert!(failures.is_empty(), "mismatches: {failures:?}");
    }
}
