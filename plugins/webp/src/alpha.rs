//! Module: mirante_format_webp::alpha
//! Purpose: Decodes and encodes the ALPH chunk of lossy WebP files.
//! Created: 2026-12-07
//! Architecture: A header byte selects raw or VP8L-compressed levels (the green
//! channel of a headerless lossless stream) and a spatial filter. One prediction
//! function defines the filters for both directions, as in libwebp's filters.
//! The encoder tries the estimated best filter and no filter and keeps the
//! smaller. Alpha dithering is not implemented; ported from libwebp (BSD-3-Clause).

use crate::lossless::{decode_image_stream, encode_image_stream};
use mirante_core::DecodeError;

const COMPRESSION_NONE: u8 = 0;
const COMPRESSION_LOSSLESS: u8 = 1;
const FILTER_NONE: u8 = 0;
const FILTER_HORIZONTAL: u8 = 1;
const FILTER_VERTICAL: u8 = 2;
const FILTER_GRADIENT: u8 = 3;
/// The highest pre-processing value libwebp accepts (quantised levels).
const MAX_PRE_PROCESSING: u8 = 1;
/// Planes with at most this many levels compress best unfiltered.
const MAX_LEVELS_FOR_NO_FILTER: usize = 16;
/// The filter estimate buckets absolute differences by their top four bits.
const DIFF_BUCKET_SHIFT: u32 = 4;
const DIFF_BUCKETS: usize = 16;

/// Decodes an ALPH chunk payload into `width * height` alpha values.
pub fn decode_alpha(data: &[u8], width: usize, height: usize) -> Result<Vec<u8>, DecodeError> {
    let to_u32 = |size: usize| u32::try_from(size).unwrap_or(u32::MAX);
    let pixel_count = DecodeError::check_size(to_u32(width), to_u32(height))?;
    let (&header, payload) = data.split_first().ok_or_else(|| corrupt("empty ALPH chunk"))?;
    if payload.is_empty() {
        return Err(corrupt("empty ALPH chunk"));
    }
    let compression = header & 0x03;
    let filter = (header >> 2) & 0x03;
    let pre_processing = (header >> 4) & 0x03;
    let reserved = header >> 6;
    // The pre-processing hint only matters for dithering, but libwebp refuses
    // values it does not know, and so do we.
    if pre_processing > MAX_PRE_PROCESSING || reserved != 0 {
        return Err(corrupt("bad ALPH header"));
    }

    let mut alpha = match compression {
        COMPRESSION_NONE => {
            payload.get(..pixel_count).ok_or_else(|| corrupt("truncated ALPH data"))?.to_vec()
        }
        COMPRESSION_LOSSLESS => decode_image_stream(payload, width, height)?
            .into_iter()
            .map(|argb| (argb >> 8) as u8)
            .collect(),
        _ => return Err(corrupt("unknown ALPH compression")),
    };
    unfilter(&mut alpha, width, filter);
    Ok(alpha)
}

fn corrupt(reason: &str) -> DecodeError {
    DecodeError::corrupt(format!("WebP: {reason}"))
}

fn gradient_predictor(left: u8, top: u8, top_left: u8) -> u8 {
    (i32::from(left) + i32::from(top) - i32::from(top_left)).clamp(0, 255) as u8
}

/// The prediction of pixel `x` of `row` under `filter`, from the row above (if
/// any) and `row[..x]`. Every filter predicts the first row from the left
/// (starting from zero) and the first column from above.
fn prediction(filter: u8, previous: Option<&[u8]>, row: &[u8], x: usize) -> u8 {
    match (filter, previous) {
        (FILTER_NONE, _) => 0,
        (_, None) => x.checked_sub(1).map_or(0, |left| row[left]),
        (_, Some(previous)) if x == 0 => previous[0],
        (FILTER_HORIZONTAL, Some(_)) => row[x - 1],
        (FILTER_VERTICAL, Some(previous)) => previous[x],
        (FILTER_GRADIENT, Some(previous)) => {
            gradient_predictor(row[x - 1], previous[x], previous[x - 1])
        }
        _ => unreachable!("filters are two bits"),
    }
}

/// Undoes `filter` in place over rows of `width` bytes.
fn unfilter(alpha: &mut [u8], width: usize, filter: u8) {
    if filter == FILTER_NONE || width == 0 {
        return;
    }
    for y in 0..alpha.len() / width {
        let (above, rest) = alpha.split_at_mut(y * width);
        let previous = (y > 0).then(|| &above[(y - 1) * width..]);
        let row = &mut rest[..width];
        for x in 0..width {
            let predicted = prediction(filter, previous, row, x);
            row[x] = row[x].wrapping_add(predicted);
        }
    }
}

/// Replaces each value by its difference from the prediction of `filter`.
fn apply_filter(alpha: &[u8], width: usize, filter: u8) -> Vec<u8> {
    let mut residuals = Vec::with_capacity(alpha.len());
    for (y, row) in alpha.chunks_exact(width).enumerate() {
        let previous = (y > 0).then(|| &alpha[(y - 1) * width..y * width]);
        for (x, &value) in row.iter().enumerate() {
            residuals.push(value.wrapping_sub(prediction(filter, previous, row, x)));
        }
    }
    residuals
}

/// Guesses the best filter from which predictions leave the fewest large
/// residuals on a sample of every other pixel and row, as libwebp does.
fn estimate_filter(alpha: &[u8], width: usize, height: usize) -> u8 {
    let filters = [FILTER_NONE, FILTER_HORIZONTAL, FILTER_VERTICAL, FILTER_GRADIENT];
    let mut seen = [[false; DIFF_BUCKETS]; 4];
    let bucket = |a: u8, b: u8| usize::from(a.abs_diff(b)) >> DIFF_BUCKET_SHIFT;
    for y in (2..height.saturating_sub(1)).step_by(2) {
        let row = &alpha[y * width..][..width];
        let above = &alpha[(y - 1) * width..][..width];
        let mut mean = row[0];
        for x in (2..width.saturating_sub(1)).step_by(2) {
            let value = row[x];
            let gradient = gradient_predictor(row[x - 1], above[x], above[x - 1]);
            seen[0][bucket(value, mean)] = true;
            seen[1][bucket(value, row[x - 1])] = true;
            seen[2][bucket(value, above[x])] = true;
            seen[3][bucket(value, gradient)] = true;
            mean = ((3 * u32::from(mean) + u32::from(value) + 2) >> 2) as u8;
        }
    }
    let score = |buckets: &[bool; DIFF_BUCKETS]| -> usize {
        buckets.iter().enumerate().filter(|(_, seen)| **seen).map(|(bucket, _)| bucket).sum()
    };
    let mut best = 0;
    for index in 1..filters.len() {
        if score(&seen[index]) < score(&seen[best]) {
            best = index;
        }
    }
    filters[best]
}

/// Encodes `width * height` alpha values as an ALPH chunk payload: lossless
/// compression, with whichever of no filter and the estimated best filter
/// gives the smaller stream.
pub fn encode_alpha(alpha: &[u8], width: usize, height: usize) -> Vec<u8> {
    let mut levels = [false; 256];
    alpha.iter().for_each(|&value| levels[usize::from(value)] = true);
    let level_count = levels.iter().filter(|&&used| used).count();
    let mut filters = vec![FILTER_NONE];
    if level_count > MAX_LEVELS_FOR_NO_FILTER {
        let estimate = estimate_filter(alpha, width, height);
        if estimate != FILTER_NONE {
            filters.push(estimate);
        }
    }
    let mut best: Option<Vec<u8>> = None;
    for filter in filters {
        let filtered = apply_filter(alpha, width, filter);
        let pixels: Vec<u32> =
            filtered.iter().map(|&value| 0xff00_0000 | (u32::from(value) << 8)).collect();
        let mut chunk = vec![COMPRESSION_LOSSLESS | (filter << 2)];
        chunk.extend(encode_image_stream(&pixels, width, height));
        if best.as_ref().is_none_or(|best| chunk.len() < best.len()) {
            best = Some(chunk);
        }
    }
    best.expect("at least one filter is tried")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(compression: u8, filter: u8) -> u8 {
        compression | (filter << 2)
    }

    #[test]
    fn raw_unfiltered_alpha_is_copied() {
        let data = [header(0, 0), 1, 2, 3, 4, 5, 6, 99];
        assert_eq!(decode_alpha(&data, 3, 2).unwrap(), [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn horizontal_unfilter_predicts_first_column_from_above() {
        let data = [header(0, 1), 10, 1, 1, 5, 2, 2];
        assert_eq!(decode_alpha(&data, 3, 2).unwrap(), [10, 11, 12, 15, 17, 19]);
    }

    #[test]
    fn vertical_unfilter_uses_left_prediction_on_first_row() {
        let data = [header(0, 2), 10, 1, 1, 5, 250, 2];
        assert_eq!(decode_alpha(&data, 3, 2).unwrap(), [10, 11, 12, 15, 5, 14]);
    }

    #[test]
    fn gradient_unfilter_clips_predictions() {
        // Row 0 decodes to 10, 200, 250. Row 1: the first pixel predicts 10 (from
        // above); then 15 + 200 - 10 = 205; then 205 + 250 - 200 clips to 255,
        // and the residual 1 wraps it to 0.
        let data = [header(0, 3), 10, 190, 50, 5, 0, 1];
        assert_eq!(decode_alpha(&data, 3, 2).unwrap(), [10, 200, 250, 15, 205, 0]);
    }

    #[test]
    fn rejects_bad_headers_and_short_data() {
        assert!(decode_alpha(&[], 1, 1).is_err());
        assert!(decode_alpha(&[0], 1, 1).is_err());
        assert!(decode_alpha(&[0x40, 0], 1, 1).is_err());
        assert!(decode_alpha(&[0x20, 0], 1, 1).is_err());
        assert!(decode_alpha(&[0x02, 0], 1, 1).is_err());
        assert!(decode_alpha(&[0, 1, 2, 3], 2, 2).is_err());
        assert!(decode_alpha(&[0x10, 7], 1, 1).is_ok());
    }

    #[test]
    fn lossless_alpha_takes_the_green_channel() {
        // One-pixel image: no transform, no cache, no entropy image, then five
        // simple one-symbol codes (green 0x7f, others 0x00), with no pixel bits.
        let mut bits: Vec<(u32, u32)> = vec![(0, 1), (0, 1), (0, 1)];
        for symbol in [0x7f, 0, 0, 0, 0] {
            bits.extend([(1, 1), (0, 1), (1, 1), (symbol, 8)]);
        }
        let mut data = vec![header(1, 0)];
        let (mut acc, mut used) = (0u64, 0u32);
        for (value, count) in bits {
            acc |= u64::from(value) << used;
            used += count;
        }
        data.extend_from_slice(&acc.to_le_bytes()[..used.div_ceil(8) as usize]);
        assert_eq!(decode_alpha(&data, 1, 1).unwrap(), [0x7f]);
    }

    #[test]
    fn filters_invert_their_unfilters() {
        let (width, height) = (9, 7);
        let alpha: Vec<u8> = (0..width * height).map(|i| (i * 37 % 251) as u8).collect();
        for filter in [FILTER_NONE, FILTER_HORIZONTAL, FILTER_VERTICAL, FILTER_GRADIENT] {
            let mut restored = apply_filter(&alpha, width, filter);
            unfilter(&mut restored, width, filter);
            assert_eq!(restored, alpha);
        }
    }

    #[test]
    fn encoded_alpha_round_trips() {
        let (width, height) = (31, 18);
        let smooth: Vec<u8> =
            (0..width * height).map(|i| ((i % width) * 7 + (i / width) * 5) as u8).collect();
        let levels: Vec<u8> = (0..width * height).map(|i| [0, 255, 128][i / 40 % 3]).collect();
        let mut state = 0x1234_5678u32;
        let noise: Vec<u8> = (0..width * height)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect();
        for alpha in [smooth, levels, noise, vec![200; 1]] {
            let (width, height) = if alpha.len() == 1 { (1, 1) } else { (width, height) };
            let chunk = encode_alpha(&alpha, width, height);
            assert_eq!(chunk[0] & 0xf3, COMPRESSION_LOSSLESS);
            assert_eq!(decode_alpha(&chunk, width, height).unwrap(), alpha);
        }
    }
}
