//! Module: mirante_format_webp::yuv
//! Purpose: Converts between RGBA bytes and VP8's Y, U and V planes.
//! Created: 2026-12-07
//! Architecture: Ported from libwebp's "fancy" upsampler and its 14-bit
//! fixed-point BT.601 conversion (dsp/upsampling.c, dsp/yuv.h; BSD-3-Clause),
//! libwebp's default output path, so colours match its decoder exactly.
//! Chroma is interpolated 9-3-3-1 between the four nearest chroma samples.
//! Encoding averages each 2x2 block's colour, weighted by alpha, and flattens
//! fully transparent areas so they cost almost nothing.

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

const YUV_FIX: u32 = 16;
const YUV_HALF: i32 = 1 << (YUV_FIX - 1);

fn rgb_to_y(r: i32, g: i32, b: i32) -> u8 {
    ((16839 * r + 33059 * g + 6420 * b + YUV_HALF + (16 << YUV_FIX)) >> YUV_FIX) as u8
}

/// U or V from colour summed over four samples.
fn clip_uv(value: i32) -> u8 {
    let rounded = (value + (YUV_HALF << 2) + (128 << (YUV_FIX + 2))) >> (YUV_FIX + 2);
    rounded.clamp(0, 255) as u8
}

/// Y, U and V planes covering whole macroblocks for `width` x `height` RGBA
/// pixels; edges are repeated to fill the last macroblocks.
pub fn from_rgba(rgba: &[u8], width: usize, height: usize) -> YuvFrame {
    let (mb_w, mb_h) = (width.div_ceil(16), height.div_ceil(16));
    let (y_stride, uv_stride) = (mb_w * 16, mb_w * 8);
    let pixel = |x: usize, y: usize| {
        let at = 4 * (y.min(height - 1) * width + x.min(width - 1));
        let p = &rgba[at..at + 4];
        [i32::from(p[0]), i32::from(p[1]), i32::from(p[2]), i32::from(p[3])]
    };
    let mut frame = YuvFrame {
        width,
        height,
        y: vec![0; y_stride * mb_h * 16],
        u: vec![0; uv_stride * mb_h * 8],
        v: vec![0; uv_stride * mb_h * 8],
        y_stride,
        uv_stride,
    };
    for (y, row) in frame.y.chunks_exact_mut(y_stride).enumerate() {
        for (x, out) in row.iter_mut().enumerate() {
            let [r, g, b, _] = pixel(x, y);
            *out = rgb_to_y(r, g, b);
        }
    }
    for y in 0..mb_h * 8 {
        for x in 0..uv_stride {
            let samples =
                [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(dx, dy)| pixel(2 * x + dx, 2 * y + dy));
            let alpha: i32 = samples.iter().map(|s| s[3]).sum();
            // Transparent samples should not tint visible ones.
            let sum = |c: usize| -> i32 {
                if alpha == 4 * 255 || alpha == 0 {
                    samples.iter().map(|s| s[c]).sum()
                } else {
                    4 * samples.iter().map(|s| s[c] * s[3]).sum::<i32>() / alpha
                }
            };
            let (r, g, b) = (sum(0), sum(1), sum(2));
            frame.u[y * uv_stride + x] = clip_uv(-9719 * r - 19081 * g + 28800 * b);
            frame.v[y * uv_stride + x] = clip_uv(28800 * r - 24116 * g - 4684 * b);
        }
    }
    frame
}

/// Side of the blocks transparent-area cleanup works on, in luma samples.
const CLEANUP_BLOCK: usize = 8;

/// Gives the invisible luma of a partly transparent area the average of its
/// visible samples; returns true when the area is wholly transparent.
fn smoothen(
    frame: &mut YuvFrame,
    alpha: &[u8],
    (x0, y0): (usize, usize),
    (w, h): (usize, usize),
) -> bool {
    let width = frame.width;
    let (mut sum, mut count) = (0u32, 0u32);
    for y in y0..y0 + h {
        for x in x0..x0 + w {
            if alpha[y * width + x] != 0 {
                sum += u32::from(frame.y[y * frame.y_stride + x]);
                count += 1;
            }
        }
    }
    if count > 0 && (count as usize) < w * h {
        let average = (sum / count) as u8;
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                if alpha[y * width + x] == 0 {
                    frame.y[y * frame.y_stride + x] = average;
                }
            }
        }
    }
    count == 0
}

/// Makes fully transparent 8x8 areas flat, each run along a row taking the
/// colour of its first block, as libwebp does before lossy encoding.
pub fn clean_transparent_area(frame: &mut YuvFrame, alpha: &[u8]) {
    let (width, height) = (frame.width, frame.height);
    let size = CLEANUP_BLOCK;
    let flatten =
        |plane: &mut [u8], stride: usize, (x0, y0): (usize, usize), side: usize, value: u8| {
            for y in y0..y0 + side {
                plane[y * stride + x0..y * stride + x0 + side].fill(value);
            }
        };
    let mut y = 0;
    while y + size <= height {
        let mut run_colour: Option<[u8; 3]> = None;
        let mut x = 0;
        while x + size <= width {
            if smoothen(frame, alpha, (x, y), (size, size)) {
                let colour = *run_colour.get_or_insert_with(|| {
                    let chroma = (y / 2) * frame.uv_stride + x / 2;
                    [frame.y[y * frame.y_stride + x], frame.u[chroma], frame.v[chroma]]
                });
                flatten(&mut frame.y, frame.y_stride, (x, y), size, colour[0]);
                flatten(&mut frame.u, frame.uv_stride, (x / 2, y / 2), size / 2, colour[1]);
                flatten(&mut frame.v, frame.uv_stride, (x / 2, y / 2), size / 2, colour[2]);
            } else {
                run_colour = None;
            }
            x += size;
        }
        if x < width {
            smoothen(frame, alpha, (x, y), (width - x, size));
        }
        y += size;
    }
    if y < height {
        let mut x = 0;
        while x < width {
            let w = size.min(width - x);
            smoothen(frame, alpha, (x, y), (w, height - y));
            x += w;
        }
    }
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
    fn colours_survive_a_round_trip() {
        let colours =
            [[0u8, 0, 0, 255], [255, 255, 255, 255], [200, 30, 60, 255], [20, 140, 230, 255]];
        for colour in colours {
            let rgba: Vec<u8> = colour.repeat(4 * 4);
            let back = to_rgba(&from_rgba(&rgba, 4, 4), None);
            for (a, b) in back[..3].iter().zip(&colour) {
                assert!(a.abs_diff(*b) <= 2, "{colour:?} became {:?}", &back[..4]);
            }
        }
    }

    #[test]
    fn transparent_areas_become_flat() {
        let (width, height) = (16, 16);
        let mut rgba = Vec::new();
        for i in 0..width * height {
            let visible = i % width < 8 && i / width < 8;
            rgba.extend_from_slice(&[
                (i * 7) as u8,
                (i * 3) as u8,
                90,
                if visible { 255 } else { 0 },
            ]);
        }
        let alpha: Vec<u8> = rgba.chunks(4).map(|p| p[3]).collect();
        let mut frame = from_rgba(&rgba, width, height);
        let visible_before = frame.y[0..8].to_vec();
        clean_transparent_area(&mut frame, &alpha);
        assert_eq!(frame.y[0..8], visible_before[..]);
        let hidden = frame.y[8 * frame.y_stride + 8];
        assert!((8..16).all(|y| {
            frame.y[y * frame.y_stride + 8..y * frame.y_stride + 16].iter().all(|&v| v == hidden)
        }));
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
