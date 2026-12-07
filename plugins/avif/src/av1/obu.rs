//! Module: mirante_format_avif::av1::obu
//! Purpose: OBU framing, the sequence header and the frame header of key
//! and intra-only frames, and the tile layout.
//! Created: 2026-12-06
//! Architecture: Ported from dav1d's obu.c (BSD-2-Clause). Only what a
//! still image needs is kept; inter frames, super-resolution, intra block
//! copy and multiple operating points are reported as unsupported.

use super::bits::BitReader;
use mirante_core::DecodeError;

pub const OBU_SEQUENCE_HEADER: u8 = 1;
pub const OBU_FRAME_HEADER: u8 = 3;
pub const OBU_TILE_GROUP: u8 = 4;
pub const OBU_FRAME: u8 = 6;
const FRAME_TYPE_KEY: u32 = 0;
const FRAME_TYPE_INTRA_ONLY: u32 = 2;
pub const MAX_SEGMENTS: usize = 8;
const MAX_TILE_COLS: usize = 64;
const MAX_TILE_ROWS: usize = 64;
/// sRGB colour description that implies 4:4:4 without a subsampling field.
const PRIMARIES_BT709: u32 = 1;
const TRANSFER_SRGB: u32 = 13;
const MATRIX_IDENTITY: u32 = 0;

fn unsupported(what: &str) -> DecodeError {
    DecodeError::unsupported(format!("AV1 {what}"))
}

fn corrupt(what: &str) -> DecodeError {
    DecodeError::corrupt(format!("AV1 {what}"))
}

/// One OBU: its type and payload.
pub struct Obu<'a> {
    pub kind: u8,
    pub payload: &'a [u8],
}

/// Splits a temporal unit into OBUs.
pub fn obus(mut data: &[u8]) -> Result<Vec<Obu<'_>>, DecodeError> {
    let mut list = Vec::new();
    while !data.is_empty() {
        let mut reader = BitReader::new(data);
        reader.bit();
        let kind = reader.bits(4) as u8;
        let extension = reader.flag();
        let has_size = reader.flag();
        reader.bit();
        if extension {
            reader.bits(8);
        }
        let size = if has_size {
            reader.leb128() as usize
        } else {
            data.len().saturating_sub(reader.byte_position())
        };
        let start = reader.byte_position();
        if !reader.ok() || start.checked_add(size).is_none_or(|end| end > data.len()) {
            return Err(corrupt("OBU overruns its data"));
        }
        list.push(Obu { kind, payload: &data[start..start + size] });
        data = &data[start + size..];
    }
    Ok(list)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SequenceHeader {
    pub profile: u32,
    pub reduced_still_picture_header: bool,
    pub width_bits: u32,
    pub height_bits: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub frame_id_numbers: bool,
    pub frame_id_bits: u32,
    pub sb128: bool,
    pub filter_intra: bool,
    pub intra_edge_filter: bool,
    /// 0 off, 1 on, 2 chosen per frame.
    pub screen_content_tools: u32,
    pub force_integer_mv: u32,
    pub order_hint_bits: u32,
    pub super_res: bool,
    pub cdef: bool,
    pub restoration: bool,
    pub bit_depth: u8,
    pub monochrome: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    /// H.273 colour description (2 = unspecified) and range.
    pub primaries: u32,
    pub transfer: u32,
    pub matrix: u32,
    pub full_range: bool,
    pub separate_uv_delta_q: bool,
    pub film_grain: bool,
    pub decoder_model_info: bool,
    pub equal_picture_interval: bool,
    pub frame_presentation_delay_bits: u32,
    pub buffer_removal_delay_bits: u32,
    pub operating_point_has_decoder_model: Vec<(u32, bool)>,
}

const ADAPTIVE: u32 = 2;

pub fn sequence_header(payload: &[u8]) -> Result<SequenceHeader, DecodeError> {
    let mut r = BitReader::new(payload);
    let mut h = SequenceHeader { profile: r.bits(3), ..SequenceHeader::default() };
    if h.profile > 2 {
        return Err(unsupported("profile"));
    }
    let still = r.flag();
    h.reduced_still_picture_header = r.flag();
    if h.reduced_still_picture_header && !still {
        return Err(corrupt("sequence header"));
    }
    if h.reduced_still_picture_header {
        r.bits(5);
    } else {
        let timing = r.flag();
        let mut delay_bits = 0;
        if timing {
            r.bits(32);
            r.bits(32);
            h.equal_picture_interval = r.flag();
            if h.equal_picture_interval {
                r.uvlc();
            }
            h.decoder_model_info = r.flag();
            if h.decoder_model_info {
                delay_bits = r.bits(5) + 1;
                r.bits(32);
                h.buffer_removal_delay_bits = r.bits(5) + 1;
                h.frame_presentation_delay_bits = r.bits(5) + 1;
            }
        }
        let display_model = r.flag();
        let points = r.bits(5) + 1;
        for _ in 0..points {
            let idc = r.bits(12);
            let major = 2 + r.bits(3);
            r.bits(2);
            if major > 3 {
                r.bit();
            }
            let mut model = false;
            if h.decoder_model_info {
                model = r.flag();
                if model {
                    r.bits(delay_bits);
                    r.bits(delay_bits);
                    r.bit();
                }
            }
            if display_model && r.flag() {
                r.bits(4);
            }
            h.operating_point_has_decoder_model.push((idc, model));
        }
    }
    h.width_bits = r.bits(4) + 1;
    h.height_bits = r.bits(4) + 1;
    h.max_width = r.bits(h.width_bits) + 1;
    h.max_height = r.bits(h.height_bits) + 1;
    if !h.reduced_still_picture_header {
        h.frame_id_numbers = r.flag();
        if h.frame_id_numbers {
            let delta = r.bits(4) + 2;
            h.frame_id_bits = r.bits(3) + delta + 1;
        }
    }
    h.sb128 = r.flag();
    h.filter_intra = r.flag();
    h.intra_edge_filter = r.flag();
    if h.reduced_still_picture_header {
        h.screen_content_tools = ADAPTIVE;
        h.force_integer_mv = ADAPTIVE;
    } else {
        r.bits(4);
        let order_hint = r.flag();
        if order_hint {
            r.bits(2);
        }
        h.screen_content_tools = if r.flag() { ADAPTIVE } else { r.bits(1) };
        h.force_integer_mv = if h.screen_content_tools != 0 {
            if r.flag() { ADAPTIVE } else { r.bits(1) }
        } else {
            ADAPTIVE
        };
        if order_hint {
            h.order_hint_bits = r.bits(3) + 1;
        }
    }
    h.super_res = r.flag();
    h.cdef = r.flag();
    h.restoration = r.flag();
    let mut high_depth = u8::from(r.flag());
    if h.profile == 2 && high_depth == 1 {
        high_depth += u8::from(r.flag());
    }
    h.bit_depth = 8 + 2 * high_depth;
    if h.profile != 1 {
        h.monochrome = r.flag();
    }
    let (mut primaries, mut transfer, mut matrix) = (2, 2, 2);
    if r.flag() {
        (primaries, transfer, matrix) = (r.bits(8), r.bits(8), r.bits(8));
    }
    (h.primaries, h.transfer, h.matrix) = (primaries, transfer, matrix);
    if h.monochrome {
        h.full_range = r.flag();
        (h.subsampling_x, h.subsampling_y) = (true, true);
    } else if primaries == PRIMARIES_BT709 && transfer == TRANSFER_SRGB && matrix == MATRIX_IDENTITY
    {
        h.full_range = true;
        (h.subsampling_x, h.subsampling_y) = (false, false);
    } else {
        h.full_range = r.flag();
        match h.profile {
            0 => (h.subsampling_x, h.subsampling_y) = (true, true),
            1 => {}
            _ => {
                if h.bit_depth == 12 {
                    h.subsampling_x = r.flag();
                    if h.subsampling_x {
                        h.subsampling_y = r.flag();
                    }
                } else {
                    h.subsampling_x = true;
                }
            }
        }
        if h.subsampling_x && h.subsampling_y {
            r.bits(2);
        }
    }
    if !h.monochrome {
        h.separate_uv_delta_q = r.flag();
    }
    h.film_grain = r.flag();
    if !r.ok() {
        return Err(corrupt("sequence header is truncated"));
    }
    Ok(h)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tiling {
    pub cols: usize,
    pub rows: usize,
    pub log2_cols: u32,
    pub log2_rows: u32,
    /// Start of each tile column/row in superblocks, plus the end.
    pub col_starts: Vec<usize>,
    pub row_starts: Vec<usize>,
    pub size_bytes: usize,
    pub context_update: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Segment {
    pub delta_q: i32,
    /// y-vertical, y-horizontal, u, v.
    pub delta_lf: [i32; 4],
    pub skip: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FrameHeader {
    pub width: usize,
    pub height: usize,
    pub disable_cdf_update: bool,
    pub allow_screen_content_tools: bool,
    /// Intra block copy: blocks may copy earlier parts of the frame; all
    /// loop filters are then off.
    pub allow_intrabc: bool,
    pub tiling: Tiling,
    pub base_q: u32,
    /// DC and AC deltas for y, u, v.
    pub delta_q: [[i32; 2]; 3],
    pub quantizer_matrix: Option<[u32; 3]>,
    pub segmentation: bool,
    pub segments: [Segment; MAX_SEGMENTS],
    pub last_active_segment: i32,
    pub segment_preskip: bool,
    pub delta_q_present: bool,
    pub delta_q_res_log2: u32,
    pub delta_lf_present: bool,
    pub delta_lf_res_log2: u32,
    pub delta_lf_multi: bool,
    pub qindex: [u32; MAX_SEGMENTS],
    pub lossless: [bool; MAX_SEGMENTS],
    pub all_lossless: bool,
    /// y-vertical, y-horizontal, u, v.
    pub filter_level: [u32; 4],
    pub sharpness: u32,
    /// The intra reference frame's loop filter delta (mode deltas do not apply).
    pub intra_ref_delta: i32,
    pub mode_ref_delta_enabled: bool,
    pub cdef_damping: u32,
    pub cdef_bits: u32,
    pub cdef_y: Vec<u32>,
    pub cdef_uv: Vec<u32>,
    /// Per plane, as coded (and as dav1d's enum): 0 none, 1 switchable,
    /// 2 Wiener, 3 self-guided.
    pub restoration_type: [u32; 3],
    pub restoration_unit_log2: [u32; 2],
    pub tx_mode_select: bool,
    pub reduced_tx_set: bool,
    pub film_grain: bool,
}

pub fn frame_header(r: &mut BitReader, seq: &SequenceHeader) -> Result<FrameHeader, DecodeError> {
    let mut h = FrameHeader { last_active_segment: -1, ..FrameHeader::default() };
    let mut show_frame = true;
    let mut frame_type = FRAME_TYPE_KEY;
    if !seq.reduced_still_picture_header {
        if r.flag() {
            return Err(unsupported("show_existing_frame"));
        }
        frame_type = r.bits(2);
        show_frame = r.flag();
    }
    if frame_type != FRAME_TYPE_KEY && frame_type != FRAME_TYPE_INTRA_ONLY {
        return Err(unsupported("inter frames"));
    }
    if show_frame {
        if seq.decoder_model_info && !seq.equal_picture_interval {
            r.bits(seq.frame_presentation_delay_bits);
        }
    } else {
        r.bit();
    }
    let error_resilient = (frame_type == FRAME_TYPE_KEY && show_frame)
        || seq.reduced_still_picture_header
        || r.flag();
    let _ = error_resilient;
    h.disable_cdf_update = r.flag();
    h.allow_screen_content_tools =
        if seq.screen_content_tools == ADAPTIVE { r.flag() } else { seq.screen_content_tools == 1 };
    if h.allow_screen_content_tools && seq.force_integer_mv == ADAPTIVE {
        r.bit();
    }
    if seq.frame_id_numbers {
        r.bits(seq.frame_id_bits);
    }
    let size_override = !seq.reduced_still_picture_header && r.flag();
    r.bits(seq.order_hint_bits);
    if seq.decoder_model_info && r.flag() {
        for &(idc, model) in &seq.operating_point_has_decoder_model {
            // Single-layer streams: every operating point covers layer 0.
            let covers = idc == 0 || (idc & 1 != 0 && idc & 0x100 != 0);
            if model && covers {
                r.bits(seq.buffer_removal_delay_bits);
            }
        }
    }
    let refresh = if frame_type == FRAME_TYPE_KEY && show_frame { 0xFF } else { r.bits(8) };
    if refresh != 0xFF && error_resilient && seq.order_hint_bits > 0 {
        for _ in 0..8 {
            r.bits(seq.order_hint_bits);
        }
    }
    if size_override {
        h.width = r.bits(seq.width_bits) as usize + 1;
        h.height = r.bits(seq.height_bits) as usize + 1;
    } else {
        h.width = seq.max_width as usize;
        h.height = seq.max_height as usize;
    }
    if seq.super_res && r.flag() {
        return Err(unsupported("super-resolution"));
    }
    if r.flag() {
        r.bits(16);
        r.bits(16);
    }
    h.allow_intrabc = h.allow_screen_content_tools && r.flag();
    if !seq.reduced_still_picture_header && !h.disable_cdf_update {
        r.bit();
    }
    h.tiling = tiling(r, seq, h.width, h.height)?;
    quantization(r, seq, &mut h);
    segmentation(r, &mut h);
    if h.base_q > 0 {
        h.delta_q_present = r.flag();
        if h.delta_q_present {
            h.delta_q_res_log2 = r.bits(2);
            h.delta_lf_present = !h.allow_intrabc && r.flag();
            if h.delta_lf_present {
                h.delta_lf_res_log2 = r.bits(2);
                h.delta_lf_multi = r.flag();
            }
        }
    }
    let delta_lossless = h.delta_q.iter().flatten().all(|&d| d == 0);
    h.all_lossless = true;
    for i in 0..MAX_SEGMENTS {
        let q = if h.segmentation {
            (h.base_q as i32 + h.segments[i].delta_q).clamp(0, 255) as u32
        } else {
            h.base_q
        };
        h.qindex[i] = q;
        h.lossless[i] = q == 0 && delta_lossless;
        h.all_lossless &= h.lossless[i];
    }
    loop_filter(r, seq, &mut h);
    if !h.all_lossless && !h.allow_intrabc && seq.cdef {
        h.cdef_damping = r.bits(2) + 3;
        h.cdef_bits = r.bits(2);
        for _ in 0..1 << h.cdef_bits {
            h.cdef_y.push(r.bits(6));
            h.cdef_uv.push(if seq.monochrome { 0 } else { r.bits(6) });
        }
    } else {
        // CDEF off: one entry of zero strength, as the specification sets.
        h.cdef_damping = 3;
        h.cdef_y = vec![0];
        h.cdef_uv = vec![0];
    }
    if !h.all_lossless && !h.allow_intrabc && seq.restoration {
        h.restoration_type[0] = r.bits(2);
        if !seq.monochrome {
            h.restoration_type[1] = r.bits(2);
            h.restoration_type[2] = r.bits(2);
        }
        if h.restoration_type.iter().any(|&t| t != 0) {
            let mut log2 = 6 + u32::from(seq.sb128);
            if r.flag() {
                log2 += 1;
                if !seq.sb128 {
                    log2 += u32::from(r.flag());
                }
            }
            h.restoration_unit_log2 = [log2, log2];
            let chroma = h.restoration_type[1] != 0 || h.restoration_type[2] != 0;
            if chroma && seq.subsampling_x && seq.subsampling_y {
                h.restoration_unit_log2[1] -= u32::from(r.flag());
            }
        }
    }
    if !h.all_lossless {
        h.tx_mode_select = r.flag();
    }
    h.reduced_tx_set = r.flag();
    if seq.film_grain && show_frame {
        h.film_grain = r.flag();
        if h.film_grain {
            // Read past the grain parameters: a still image is shown without synthetic grain.
            skip_film_grain(r, seq);
        }
    }
    if !r.ok() {
        return Err(corrupt("frame header is truncated"));
    }
    Ok(h)
}

/// The film grain parameters of a key frame (which always carries new ones).
fn skip_film_grain(r: &mut BitReader, seq: &SequenceHeader) {
    r.bits(16);
    let y_points = r.bits(4);
    r.bits(16 * y_points);
    let from_luma = !seq.monochrome && r.flag();
    let mut uv_points = [0, 0];
    if !(seq.monochrome || from_luma || (seq.subsampling_x && seq.subsampling_y && y_points == 0)) {
        for points in &mut uv_points {
            *points = r.bits(4);
            r.bits(16 * *points);
        }
    }
    r.bits(2);
    let lag = r.bits(2);
    let positions = 2 * lag * (lag + 1);
    if y_points > 0 {
        r.bits(8 * positions);
    }
    for &points in &uv_points {
        if points > 0 || from_luma {
            r.bits(8 * (positions + u32::from(y_points > 0)));
        }
    }
    r.bits(4);
    for &points in &uv_points {
        if points > 0 {
            r.bits(25);
        }
    }
    r.bits(2);
}

fn tile_log2(block: usize, target: usize) -> u32 {
    let mut k = 0;
    while (block << k) < target {
        k += 1;
    }
    k
}

fn tiling(
    r: &mut BitReader,
    seq: &SequenceHeader,
    width: usize,
    height: usize,
) -> Result<Tiling, DecodeError> {
    let uniform = r.flag();
    let sb_log2 = 6 + u32::from(seq.sb128);
    let sb_w = (width + (1 << sb_log2) - 1) >> sb_log2;
    let sb_h = (height + (1 << sb_log2) - 1) >> sb_log2;
    let max_tile_width = 4096 >> sb_log2;
    let max_tile_area = (4096 * 2304) >> (2 * sb_log2);
    let min_log2_cols = tile_log2(max_tile_width, sb_w);
    let max_log2_cols = tile_log2(1, sb_w.min(MAX_TILE_COLS));
    let max_log2_rows = tile_log2(1, sb_h.min(MAX_TILE_ROWS));
    let min_log2_tiles = tile_log2(max_tile_area, sb_w * sb_h).max(min_log2_cols);
    let mut t = Tiling::default();
    if uniform {
        t.log2_cols = min_log2_cols;
        while t.log2_cols < max_log2_cols && r.flag() {
            t.log2_cols += 1;
        }
        let tile_w = 1 + ((sb_w - 1) >> t.log2_cols);
        t.col_starts = (0..sb_w).step_by(tile_w).collect();
        let min_log2_rows = min_log2_tiles.saturating_sub(t.log2_cols);
        t.log2_rows = min_log2_rows;
        while t.log2_rows < max_log2_rows && r.flag() {
            t.log2_rows += 1;
        }
        let tile_h = 1 + ((sb_h - 1) >> t.log2_rows);
        t.row_starts = (0..sb_h).step_by(tile_h).collect();
    } else {
        let mut widest = 0;
        let mut x = 0;
        while x < sb_w && t.col_starts.len() < MAX_TILE_COLS {
            let available = (sb_w - x).min(max_tile_width);
            let w = if available > 1 { 1 + r.uniform(available as u32) as usize } else { 1 };
            t.col_starts.push(x);
            x += w;
            widest = widest.max(w);
        }
        t.log2_cols = tile_log2(1, t.col_starts.len());
        let mut area = sb_w * sb_h;
        if min_log2_tiles > 0 {
            area >>= min_log2_tiles + 1;
        }
        let max_tile_height = (area / widest.max(1)).max(1);
        let mut y = 0;
        while y < sb_h && t.row_starts.len() < MAX_TILE_ROWS {
            let available = (sb_h - y).min(max_tile_height);
            let h = if available > 1 { 1 + r.uniform(available as u32) as usize } else { 1 };
            t.row_starts.push(y);
            y += h;
        }
        t.log2_rows = tile_log2(1, t.row_starts.len());
    }
    t.cols = t.col_starts.len();
    t.rows = t.row_starts.len();
    t.col_starts.push(sb_w);
    t.row_starts.push(sb_h);
    if t.log2_cols + t.log2_rows > 0 {
        t.context_update = r.bits(t.log2_cols + t.log2_rows) as usize;
        if t.context_update >= t.cols * t.rows {
            return Err(corrupt("tile layout"));
        }
        t.size_bytes = r.bits(2) as usize + 1;
    }
    Ok(t)
}

fn quantization(r: &mut BitReader, seq: &SequenceHeader, h: &mut FrameHeader) {
    let delta = |r: &mut BitReader| if r.flag() { r.signed(6) } else { 0 };
    h.base_q = r.bits(8);
    h.delta_q[0][0] = delta(r);
    if !seq.monochrome {
        let separate = seq.separate_uv_delta_q && r.flag();
        h.delta_q[1] = [delta(r), delta(r)];
        h.delta_q[2] = if separate { [delta(r), delta(r)] } else { h.delta_q[1] };
    }
    if r.flag() {
        let y = r.bits(4);
        let u = r.bits(4);
        let v = if seq.separate_uv_delta_q { r.bits(4) } else { u };
        h.quantizer_matrix = Some([y, u, v]);
    }
}

fn segmentation(r: &mut BitReader, h: &mut FrameHeader) {
    h.segmentation = r.flag();
    if !h.segmentation {
        return;
    }
    for i in 0..MAX_SEGMENTS {
        let segment = &mut h.segments[i];
        let mut active = false;
        if r.flag() {
            segment.delta_q = r.signed(8);
            active = true;
        }
        for lf in &mut segment.delta_lf {
            if r.flag() {
                *lf = r.signed(6);
                active = true;
            }
        }
        if r.flag() {
            r.bits(3);
            active = true;
            h.segment_preskip = true;
        }
        if r.flag() {
            segment.skip = true;
            active = true;
            h.segment_preskip = true;
        }
        if r.flag() {
            active = true;
            h.segment_preskip = true;
        }
        if active {
            h.last_active_segment = i as i32;
        }
    }
}

fn loop_filter(r: &mut BitReader, seq: &SequenceHeader, h: &mut FrameHeader) {
    // Default reference deltas: the intra frame's is 1.
    h.intra_ref_delta = 1;
    h.mode_ref_delta_enabled = true;
    if h.all_lossless || h.allow_intrabc {
        return;
    }
    h.filter_level[0] = r.bits(6);
    h.filter_level[1] = r.bits(6);
    if !seq.monochrome && (h.filter_level[0] != 0 || h.filter_level[1] != 0) {
        h.filter_level[2] = r.bits(6);
        h.filter_level[3] = r.bits(6);
    }
    h.sharpness = r.bits(3);
    h.mode_ref_delta_enabled = r.flag();
    if h.mode_ref_delta_enabled && r.flag() {
        for i in 0..8 {
            if r.flag() {
                let value = r.signed(6);
                if i == 0 {
                    h.intra_ref_delta = value;
                }
            }
        }
        for _ in 0..2 {
            if r.flag() {
                r.signed(6);
            }
        }
    }
}

/// Byte ranges of each tile in a tile group, in raster order.
pub fn tiles<'a>(
    r: &mut BitReader,
    data: &'a [u8],
    tiling: &Tiling,
) -> Result<Vec<&'a [u8]>, DecodeError> {
    let count = tiling.cols * tiling.rows;
    let (mut start, end) = (0, count - 1);
    if count > 1 && r.flag() {
        let bits = tiling.log2_cols + tiling.log2_rows;
        start = r.bits(bits) as usize;
        let last = r.bits(bits) as usize;
        if start != 0 || last != end {
            return Err(unsupported("tiles split over several tile groups"));
        }
    }
    r.align();
    let mut rest = data.get(r.byte_position()..).ok_or_else(|| corrupt("tile group"))?;
    let mut list = Vec::with_capacity(count);
    for tile in start..=end {
        let size = if tile == end {
            rest.len()
        } else {
            let bytes = rest.get(..tiling.size_bytes).ok_or_else(|| corrupt("tile size"))?;
            let size = bytes.iter().rev().fold(0_usize, |v, &b| v << 8 | usize::from(b)) + 1;
            rest = &rest[tiling.size_bytes..];
            size
        };
        let tile_data = rest.get(..size).ok_or_else(|| corrupt("tile overruns its group"))?;
        list.push(tile_data);
        rest = &rest[size..];
    }
    Ok(list)
}
