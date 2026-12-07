//! Module: mirante_format_webp::yuv
//! Purpose: Turns a decoded VP8 frame into RGBA bytes.
//! Created: 2026-12-07
//! Architecture: Ported from libwebp's "fancy" upsampler and its 14-bit
//! fixed-point BT.601 conversion (dsp/upsampling.c, dsp/yuv.h; BSD-3-Clause),
//! libwebp's default output path, so colours match its decoder exactly.
//! Chroma is interpolated 9-3-3-1 between the four nearest chroma samples.

use crate::vp8::YuvFrame;

fn mult_hi(value: i32, coeff: i32) -> i32 {
    (value * coeff) >> 8
}

fn clip8(value: i32) -> u8 {
    const MASK: i32 = (256 << 6) - 1;
    if value & !MASK == 0 {
        (value >> 6) as u8
    } else if value < 0 {
        0
    } else {
        255
    }
}

fn to_rgb(y: u8, u: u32, v: u32) -> [u8; 3] {
    let (y, u, v) = (i32::from(y), u as i32, v as i32);
    let luma = mult_hi(y, 19077);
    [
        clip8(luma + mult_hi(v, 26149) - 14234),
        clip8(luma - mult_hi(u, 6419) - mult_hi(v, 13320) + 8708),
        clip8(luma + mult_hi(u, 33050) - 17685),
    ]
}

/// Packs U in the low half and V in the high half so both interpolate at once.
fn load_uv(u: u8, v: u8) -> u32 {
    u32::from(u) | (u32::from(v) << 16)
}

fn put(dst: &mut [u8], x: usize, y: u8, uv: u32) {
    let rgb = to_rgb(y, uv & 0xff, uv >> 16);
    dst[4 * x..4 * x + 3].copy_from_slice(&rgb);
}

/// One output row of luma with the chroma rows above and below it.
struct Row<'a> {
    y: &'a [u8],
    dst: &'a mut [u8],
}

/// Converts a pair of output rows lying between chroma rows `top` and `cur`
/// (UpsampleRgbaLinePair); the first row is nearer `top`, the second `cur`.
fn upsample_pair(
    first: Row<'_>,
    mut second: Option<Row<'_>>,
    (top_u, top_v): (&[u8], &[u8]),
    (cur_u, cur_v): (&[u8], &[u8]),
    len: usize,
) {
    let last_pair = (len - 1) >> 1;
    let mut tl = load_uv(top_u[0], top_v[0]);
    let mut l = load_uv(cur_u[0], cur_v[0]);
    put(first.dst, 0, first.y[0], (3 * tl + l + 0x0002_0002) >> 2);
    if let Some(row) = second.as_mut() {
        put(row.dst, 0, row.y[0], (3 * l + tl + 0x0002_0002) >> 2);
    }
    for x in 1..=last_pair {
        let t = load_uv(top_u[x], top_v[x]);
        let uv = load_uv(cur_u[x], cur_v[x]);
        let avg = tl + t + l + uv + 0x0008_0008;
        let diag_12 = (avg + 2 * (t + l)) >> 3;
        let diag_03 = (avg + 2 * (tl + uv)) >> 3;
        put(first.dst, 2 * x - 1, first.y[2 * x - 1], (diag_12 + tl) >> 1);
        put(first.dst, 2 * x, first.y[2 * x], (diag_03 + t) >> 1);
        if let Some(row) = second.as_mut() {
            put(row.dst, 2 * x - 1, row.y[2 * x - 1], (diag_03 + l) >> 1);
            put(row.dst, 2 * x, row.y[2 * x], (diag_12 + uv) >> 1);
        }
        tl = t;
        l = uv;
    }
    if len & 1 == 0 {
        put(first.dst, len - 1, first.y[len - 1], (3 * tl + l + 0x0002_0002) >> 2);
        if let Some(row) = second.as_mut() {
            put(row.dst, len - 1, row.y[len - 1], (3 * l + tl + 0x0002_0002) >> 2);
        }
    }
}

/// RGBA bytes for the picture area of `frame`, with `alpha` (one byte per
/// pixel) or opaque.
pub fn to_rgba(frame: &YuvFrame, alpha: Option<&[u8]>) -> Vec<u8> {
    let (width, height) = (frame.width, frame.height);
    let row_bytes = 4 * width;
    let mut out = vec![0u8; row_bytes * height];
    let y_row = |y: usize| &frame.y[y * frame.y_stride..][..width];
    let uv_width = width.div_ceil(2);
    let chroma = |row: usize| {
        let start = row * frame.uv_stride;
        (&frame.u[start..start + uv_width], &frame.v[start..start + uv_width])
    };

    let (first_rows, rest) = out.split_at_mut(row_bytes);
    upsample_pair(Row { y: y_row(0), dst: first_rows }, None, chroma(0), chroma(0), width);
    // Rows 2k-1 and 2k sit between chroma rows k-1 and k.
    let mut pairs = rest.chunks_mut(2 * row_bytes);
    let mut k = 1;
    while 2 * k < height {
        let pair = pairs.next().expect("rows for each pair");
        let (top, bottom) = pair.split_at_mut(row_bytes);
        upsample_pair(
            Row { y: y_row(2 * k - 1), dst: top },
            Some(Row { y: y_row(2 * k), dst: bottom }),
            chroma(k - 1),
            chroma(k),
            width,
        );
        k += 1;
    }
    if height % 2 == 0 {
        let last = chroma(height / 2 - 1);
        let dst = &mut out[(height - 1) * row_bytes..];
        upsample_pair(Row { y: y_row(height - 1), dst }, None, last, last, width);
    }

    match alpha {
        Some(alpha) => {
            for (pixel, &a) in out.chunks_exact_mut(4).zip(alpha) {
                pixel[3] = a;
            }
        }
        None => out.chunks_exact_mut(4).for_each(|pixel| pixel[3] = 255),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_range_extremes_map_to_black_and_white() {
        assert_eq!(to_rgb(16, 128, 128), [0, 0, 0]);
        assert_eq!(to_rgb(235, 128, 128), [255, 255, 255]);
    }

    #[test]
    fn flat_frame_converts_uniformly() {
        let frame = YuvFrame {
            width: 3,
            height: 3,
            y: vec![126; 16 * 16],
            u: vec![128; 8 * 8],
            v: vec![128; 8 * 8],
            y_stride: 16,
            uv_stride: 8,
        };
        let rgba = to_rgba(&frame, None);
        assert!(rgba.chunks(4).all(|p| p == rgba[..4].as_ref() && p[3] == 255));
    }
}
