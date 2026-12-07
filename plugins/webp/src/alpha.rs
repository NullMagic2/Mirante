//! Module: mirante_format_webp::alpha
//! Purpose: Decodes the ALPH chunk of lossy WebP files into an alpha plane.
//! Created: 2026-12-07
//! Architecture: A header byte selects raw or VP8L-compressed levels (the green
//! channel of a headerless lossless stream) and a spatial filter, undone row by
//! row exactly like libwebp's unfilters. The optional alpha dithering libwebp
//! offers is off by default and not implemented; ported from libwebp (BSD-3-Clause).

use crate::lossless::decode_image_stream;
use mirante_core::DecodeError;

const COMPRESSION_NONE: u8 = 0;
const COMPRESSION_LOSSLESS: u8 = 1;
const FILTER_NONE: u8 = 0;
const FILTER_HORIZONTAL: u8 = 1;
const FILTER_VERTICAL: u8 = 2;
const FILTER_GRADIENT: u8 = 3;
/// The highest pre-processing value libwebp accepts (quantised levels).
const MAX_PRE_PROCESSING: u8 = 1;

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

/// Undoes `filter` in place over rows of `width` bytes.
fn unfilter(alpha: &mut [u8], width: usize, filter: u8) {
    if filter == FILTER_NONE {
        return;
    }
    let mut rows = alpha.chunks_exact_mut(width);
    let Some(first) = rows.next() else { return };
    // Every filter predicts the first row from the left, starting from zero.
    unfilter_horizontal_row(None, first);
    let mut previous: &[u8] = first;
    for row in rows {
        match filter {
            FILTER_HORIZONTAL => unfilter_horizontal_row(Some(previous), row),
            FILTER_VERTICAL => unfilter_vertical_row(previous, row),
            FILTER_GRADIENT => unfilter_gradient_row(previous, row),
            _ => unreachable!("filters are two bits"),
        }
        previous = row;
    }
}

/// Left prediction; the first pixel predicts from the pixel above (zero on the
/// first row).
fn unfilter_horizontal_row(previous: Option<&[u8]>, row: &mut [u8]) {
    let mut prediction = previous.map_or(0, |previous| previous[0]);
    for value in row.iter_mut() {
        *value = value.wrapping_add(prediction);
        prediction = *value;
    }
}

fn unfilter_vertical_row(previous: &[u8], row: &mut [u8]) {
    for (value, &above) in row.iter_mut().zip(previous) {
        *value = value.wrapping_add(above);
    }
}

fn gradient_predictor(left: u8, top: u8, top_left: u8) -> u8 {
    (i32::from(left) + i32::from(top) - i32::from(top_left)).clamp(0, 255) as u8
}

/// Gradient prediction; the first pixel's left and top-left neighbours are taken
/// to be the pixel above, which reduces it to vertical prediction.
fn unfilter_gradient_row(previous: &[u8], row: &mut [u8]) {
    let mut left = previous[0];
    let mut top_left = previous[0];
    for (value, &top) in row.iter_mut().zip(previous) {
        left = value.wrapping_add(gradient_predictor(left, top, top_left));
        top_left = top;
        *value = left;
    }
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
}
