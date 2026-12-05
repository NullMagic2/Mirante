//! Module: mirante_format_cdr::colour
//! Purpose: CorelDRAW colour records and their conversion to sRGB.
//! Created: 2026-12-05
//! Architecture: Models and byte layouts follow libcdr's readColor and
//! _getRGBColor (MPL-2.0). CMYK goes through the document's CMYK profile
//! when it has one, else CorelDRAW's own preview formula 1 - min(1, C + K).
//! Spot colours come from the document palette.

use crate::cursor::Cursor;
use mirante_color::{CmykProfile, lab_to_srgb};
use mirante_vector::Color;
use std::collections::HashMap;

/// What converting a document's colours needs.
#[derive(Default)]
pub struct Colours {
    pub palette: HashMap<u32, CdrColour>,
    pub cmyk: Option<CmykProfile>,
}

/// Spot (palette) colour model, resolved through the document palette.
const MODEL_SPOT: u16 = 0x19;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CdrColour {
    pub model: u16,
    pub palette: u16,
    pub value: u32,
}

impl CdrColour {
    pub fn read(cursor: &mut Cursor) -> Option<Self> {
        let version = cursor.version;
        if version >= 500 {
            let mut model = cursor.u16()?;
            if model == 0x01 && version >= 1300 {
                model = MODEL_SPOT;
            }
            // CorelDRAW X7 can write a spot colour's palette in the model field.
            let palette = if model == 0x1E {
                model = MODEL_SPOT;
                0x1E
            } else {
                let palette = cursor.u16()?;
                cursor.skip(4);
                palette
            };
            Some(Self { model, palette, value: cursor.u32()? })
        } else if version >= 400 {
            let model = cursor.u16()?;
            let [c, m, y, k] = [cursor.u16()?, cursor.u16()?, cursor.u16()?, cursor.u16()?]
                .map(|v| u32::from(v & 0xFF));
            cursor.skip(2);
            Some(Self { model, palette: 0, value: k << 24 | y << 16 | m << 8 | c })
        } else {
            Some(Self { model: u16::from(cursor.u8()?), palette: 0, value: cursor.u32()? })
        }
    }

    pub fn to_rgb(self, colours: &Colours) -> Color {
        let resolved = if self.model == MODEL_SPOT {
            match colours.palette.get(&(self.value & 0xFFFF)) {
                Some(entry) if entry.model != MODEL_SPOT => *entry,
                _ => return Color::BLACK,
            }
        } else {
            self
        };
        let [c0, c1, c2, c3] = resolved.value.to_le_bytes();
        let [r, g, b] = match resolved.model {
            0x01 | 0x02 | 0x15 => cmyk([c0, c1, c2, c3].map(|v| f32::from(v) / 100.0), colours),
            0x03 | 0x11 => cmyk([c0, c1, c2, c3].map(|v| f32::from(v) / 255.0), colours),
            0x04 => [255 - c0, 255 - c1, 255 - c2].map(f64::from).map(|v| v / 255.0),
            0x05 => [c2, c1, c0].map(|v| f64::from(v) / 255.0),
            0x06 => hsb(u16::from_le_bytes([c0, c1]), c2, c3),
            0x07 => hls(u16::from_le_bytes([c0, c1]), c2, c3),
            0x08 => [if c0 != 0 { 0.0 } else { 1.0 }; 3],
            0x09 => [f64::from(c0) / 255.0; 3],
            0x0B => yiq(c0, c1, c2),
            0x0C => lab(f64::from(c0) * 100.0 / 255.0, f64::from(c1 as i8), f64::from(c2 as i8)),
            0x12 => lab(
                f64::from(c0) * 100.0 / 255.0,
                f64::from(c1.wrapping_sub(0x80) as i8),
                f64::from(c2.wrapping_sub(0x80) as i8),
            ),
            0x14 => [f64::from(c0) / 100.0; 3],
            _ => [0.0; 3],
        };
        let channel = |v: f64| v.clamp(0.0, 1.0) as f32;
        Color::new(channel(r), channel(g), channel(b), 1.0)
    }
}

fn cmyk(inks: [f32; 4], colours: &Colours) -> [f64; 3] {
    match &colours.cmyk {
        Some(profile) => profile.to_srgb(inks).map(f64::from),
        None => {
            let [c, m, y, k] = inks.map(f64::from);
            [1.0 - (c + k).min(1.0), 1.0 - (m + k).min(1.0), 1.0 - (y + k).min(1.0)]
        }
    }
}

/// Hue weights shared by CorelDRAW's HSB and HLS models.
fn hue_weights(hue: u16) -> [f64; 3] {
    let hue = f64::from(hue % 360);
    let [r, g, b] = if hue < 120.0 {
        [(120.0 - hue) / 60.0, hue / 60.0, 0.0]
    } else if hue < 240.0 {
        [0.0, (240.0 - hue) / 60.0, (hue - 120.0) / 60.0]
    } else {
        [(hue - 240.0) / 60.0, 0.0, (360.0 - hue) / 60.0]
    };
    [r.min(1.0), g.min(1.0), b.min(1.0)]
}

fn hsb(hue: u16, saturation: u8, brightness: u8) -> [f64; 3] {
    let (s, v) = (f64::from(saturation) / 255.0, f64::from(brightness) / 255.0);
    hue_weights(hue).map(|w| (1.0 - s + s * w) * v)
}

fn hls(hue: u16, lightness: u8, saturation: u8) -> [f64; 3] {
    let (l, s) = (f64::from(lightness) / 255.0, f64::from(saturation) / 255.0);
    hue_weights(hue).map(|w| {
        let t = 2.0 * s * w + 1.0 - s;
        if l < 0.5 { l * t } else { (1.0 - l) * t + 2.0 * l - 1.0 }
    })
}

fn yiq(y: u8, i: u8, q: u8) -> [f64; 3] {
    let spread = |v: u8, scale: f64| {
        let v = f64::from(v) - 100.0;
        (if v <= 0.0 { v / 100.0 } else { v / 155.0 }) * scale
    };
    let y = spread(y, 0.5) + 0.5;
    let (i, q) = (spread(i, 0.5957), spread(q, 0.5226));
    [y + 0.9563 * i + 0.6210 * q, y - 0.2127 * i - 0.6474 * q, y - 1.1070 * i + 1.7046 * q]
}

fn lab(l: f64, a: f64, b: f64) -> [f64; 3] {
    lab_to_srgb(l, a, b).map(f64::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_common_models() {
        let colours = Colours::default();
        let rgb = CdrColour { model: 5, palette: 0, value: 0x0000_80FF };
        assert_eq!(rgb.to_rgb(&colours), Color::rgb8(0, 0x80, 0xFF));
        // CMYK 40/0/20/40 without a profile, as CorelDRAW X4 previews it.
        let green = CdrColour { model: 2, palette: 0, value: 0x2814_0028 };
        let green = green.to_rgb(&colours);
        assert_eq!([green.r, green.g, green.b].map(|v| (v * 255.0).round() as u8), [51, 153, 102]);
    }
}
