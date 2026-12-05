//! Module: mirante_format_cdr::bitmaps
//! Purpose: Bitmaps embedded in documents (`bmp `) and the two-colour
//! patterns of pattern fills (`bmpf`).
//! Created: 2026-12-05
//! Architecture: Ported from libcdr's readBmp, readRImage, readBmpPattern and
//! CDRStylesCollector::collectBmp (MPL-2.0). Rows are stored bottom-up, as in
//! BMP files; pixels become straight sRGB for drawing.

use crate::colour::{CdrColour, Colours};
use crate::cursor::Cursor;
use mirante_core::DecodeError;

#[derive(Clone, Debug, PartialEq)]
pub struct Raster {
    pub width: usize,
    pub height: usize,
    /// Straight RGBA, top row first.
    pub pixels: Vec<[f32; 4]>,
}

/// A 1-bit pattern, top row first; set bits take the background colour.
#[derive(Clone, Debug, PartialEq)]
pub struct Pattern {
    pub width: usize,
    pub height: usize,
    pub bits: Vec<u8>,
}

fn rgb(value: u32) -> [f32; 4] {
    let [b, g, r, _] = value.to_le_bytes();
    [f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0, 1.0]
}

/// libcdr's getBMPColor: the bitmap's colour model mapped onto CorelDRAW's.
fn bitmap_colour(model: u32, value: u32, colours: &Colours) -> [f32; 4] {
    let cdr_model = match model {
        0 => 0,
        1 | 10 => 5,
        2 => 4,
        3 => 3,
        4 => 6,
        5 => 9,
        6 => 8,
        7 => 7,
        11 => 18,
        _ => return rgb(value),
    };
    let colour = CdrColour { model: cdr_model, palette: 0, value }.to_rgb(colours);
    [colour.r, colour.g, colour.b, 1.0]
}

pub fn read_bitmap(cursor: &mut Cursor, colours: &Colours) -> Option<(u32, Raster)> {
    let version = cursor.version;
    let id = cursor.unsigned()?;
    if version < 500 {
        return None;
    }
    cursor.skip(match version {
        0..600 => 14,
        600..700 => 46,
        _ => 50,
    });
    let model = cursor.u32()?;
    cursor.skip(4);
    let width = cursor.u32()? as usize;
    let height = (cursor.u32()? as usize).max(1);
    cursor.skip(4);
    let bpp = cursor.u32()?;
    cursor.skip(4);
    let size = cursor.u32()? as usize;
    cursor.skip(32);
    DecodeError::check_size(width as u32, height as u32).ok()?;
    let mut entries = Vec::new();
    if bpp < 24 && model != 5 && model != 6 {
        cursor.skip(2);
        let count = usize::from(cursor.u16()?).min(cursor.remaining() / 3);
        for _ in 0..count {
            let [b, g, r] = [cursor.u8()?, cursor.u8()?, cursor.u8()?].map(u32::from);
            entries.push(b | g << 8 | r << 16);
        }
    }
    let data = cursor.bytes(size)?;
    let line = data.len() / height;
    let mut pixels = vec![[0.0, 0.0, 0.0, 1.0]; width * height];
    for row in 0..height {
        let source = &data[row * line..(row + 1) * line];
        let target = &mut pixels[(height - 1 - row) * width..(height - row) * width];
        match (model, bpp) {
            (6, _) => {
                for (x, pixel) in target.iter_mut().enumerate() {
                    let bit = source.get(x / 8).is_some_and(|byte| byte & (0x80 >> (x % 8)) != 0);
                    *pixel = if bit { [1.0; 4] } else { [0.0, 0.0, 0.0, 1.0] };
                }
            }
            (5, _) => {
                for (pixel, &v) in target.iter_mut().zip(source) {
                    *pixel = bitmap_colour(5, u32::from(v), colours);
                }
            }
            _ if !entries.is_empty() => {
                for (pixel, &index) in target.iter_mut().zip(source) {
                    let value = entries[usize::from(index).min(entries.len() - 1)];
                    *pixel = bitmap_colour(model, value, colours);
                }
            }
            (_, 24) => {
                for (pixel, bytes) in target.iter_mut().zip(source.chunks_exact(3)) {
                    let value =
                        u32::from(bytes[0]) | u32::from(bytes[1]) << 8 | u32::from(bytes[2]) << 16;
                    *pixel = bitmap_colour(model, value, colours);
                }
            }
            (_, 32) => {
                for (pixel, bytes) in target.iter_mut().zip(source.chunks_exact(4)) {
                    let value = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                    *pixel = bitmap_colour(model, value, colours);
                }
            }
            _ => return None,
        }
    }
    Some((id, Raster { width, height, pixels }))
}

pub fn read_pattern(cursor: &mut Cursor, length: usize) -> Option<(u32, Pattern)> {
    const HEADER_SIZE: u32 = 40;
    let id = cursor.u32()?;
    let start = cursor.position();
    if cursor.u32()? != HEADER_SIZE {
        return None;
    }
    let width = cursor.u32()? as usize;
    let height = cursor.u32()? as usize;
    cursor.skip(2);
    if cursor.u16()? != 1 {
        return None;
    }
    cursor.skip(4);
    let size = cursor.u32()? as usize;
    if size == 0 || width == 0 || height == 0 || width * height > 1 << 24 {
        return None;
    }
    cursor.seek(start + (length - 4).checked_sub(size)?);
    let bits = cursor.bytes(size)?.to_vec();
    Some((id, Pattern { width, height, bits }))
}
