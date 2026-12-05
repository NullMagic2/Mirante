//! Module: mirante_format_svg::image
//! Purpose: `<image>` elements with embedded (data: URI) PNG, JPEG or SVG.
//! Created: 2026-12-05
//! Architecture: Raster data is decoded by the PNG and JPEG plugins' public
//! functions. Linked files cannot be read, since a plugin only receives the
//! SVG's own bytes, so they are left out.

use crate::render::{Document, State};
use crate::style::Style;
use crate::values::{self, Axis};
use crate::xml::Element;
use mirante_core::{ColorSpace, Image};
use mirante_vector::{Bitmap, Canvas, FillRule, Mask, Path, Rect};
use std::sync::Arc;

const PNG_SIGNATURE: &[u8] = b"\x89PNG";
const JPEG_SIGNATURE: &[u8] = &[0xFF, 0xD8];

pub fn draw<'a>(
    document: &Document<'a>,
    canvas: &mut Canvas,
    element: &'a Element,
    style: &Style,
    state: &State<'a>,
) {
    if !style.visible {
        return;
    }
    let href = element.attribute("href").or_else(|| element.attribute("xlink:href")).unwrap_or("");
    let Some(bytes) = data_uri(href) else { return };
    let image = if bytes.starts_with(PNG_SIGNATURE) {
        mirante_format_png::decode(&bytes).ok()
    } else if bytes.starts_with(JPEG_SIGNATURE) {
        mirante_format_jpeg::decode(&bytes).ok()
    } else if state.depth < 2 {
        crate::decode(&bytes).ok()
    } else {
        None
    };
    let Some(bitmap) = image.map(bitmap) else { return };
    let natural = (bitmap.width as f64, bitmap.height as f64);
    let length = |name: &str, axis: Axis, default: f64| {
        document.length_or(element, name, state, style, axis, default)
    };
    let area = Rect::new(
        length("x", Axis::X, 0.0),
        length("y", Axis::Y, 0.0),
        length("width", Axis::X, natural.0),
        length("height", Axis::Y, natural.1),
    );
    if area.width() <= 0.0 || area.height() <= 0.0 {
        return;
    }
    let aspect = element.attribute("preserveAspectRatio").unwrap_or("");
    let fit = values::fit_view_box(Rect::new(0.0, 0.0, natural.0, natural.1), area, aspect);
    let mut clip = state.clip.as_deref().cloned();
    if aspect.contains("slice") {
        let mut area_mask = Mask::new(canvas.width(), canvas.height(), 0.0);
        area_mask.add(&Path::rect(area), &state.transform, FillRule::NonZero);
        if let Some(current) = &clip {
            area_mask.intersect(current);
        }
        clip = Some(area_mask);
    }
    let smooth = !style_pixelated(element);
    canvas.draw_bitmap(&bitmap, &fit.then(&state.transform), 1.0, smooth, clip.as_ref());
}

fn style_pixelated(element: &Element) -> bool {
    let attribute = element.attribute("image-rendering").unwrap_or("");
    let inline = element.attribute("style").unwrap_or("");
    ["optimizeSpeed", "pixelated", "crisp-edges"]
        .iter()
        .any(|v| attribute == *v || inline.contains(v))
}

/// Premultiplied sRGB pixels from a decoded image.
fn bitmap(image: Image) -> Bitmap {
    let linear = matches!(image.color_space(), ColorSpace::LinearSrgb);
    let encode = |v: f32| {
        if !linear {
            v
        } else if v <= 0.003_130_8 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        }
    };
    let pixels = image
        .pixels()
        .iter()
        .map(|&[r, g, b, a]| {
            let a = a.clamp(0.0, 1.0);
            [
                encode(r).clamp(0.0, 1.0) * a,
                encode(g).clamp(0.0, 1.0) * a,
                encode(b).clamp(0.0, 1.0) * a,
                a,
            ]
        })
        .collect();
    Bitmap {
        width: image.width() as usize,
        height: image.height() as usize,
        pixels: Arc::new(pixels),
    }
}

/// The payload of a `data:` URI, base64 or percent-encoded.
fn data_uri(href: &str) -> Option<Vec<u8>> {
    let rest = href.trim().strip_prefix("data:")?;
    let (header, payload) = rest.split_once(',')?;
    if header.ends_with(";base64") { base64(payload) } else { Some(percent_decode(payload)) }
}

fn base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer = 0_u32;
    let mut bits = 0;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        buffer = buffer << 6 | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok());
        match (bytes[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(value)) => {
                out.push(value);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_base64_data_uris() {
        assert_eq!(data_uri("data:text/plain;base64,TWFu"), Some(b"Man".to_vec()));
        assert_eq!(data_uri("data:image/svg+xml,%3Csvg%3E"), Some(b"<svg>".to_vec()));
    }
}
