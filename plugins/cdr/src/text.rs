//! Module: mirante_format_cdr::text
//! Purpose: Text streams (`txsm`): paragraphs of styled runs, keyed by the
//! text frame that objects refer to.
//! Created: 2026-12-05
//! Architecture: Ported from libcdr's readTxsm, readTxsm6, readTxsm16 and
//! CDRStylesCollector::collectText (MPL-2.0). From X6 on, run styles are
//! JSON strings, read by the small parser in json.rs.

use crate::codepage;
use crate::colour::CdrColour;
use crate::cursor::Cursor;
use crate::json::{self, Json};
use crate::styles::{FillStyle, LineStyle, Styles, TextStyle};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub text: String,
    pub style: TextStyle,
}

/// Paragraphs per text frame id.
pub type Texts = HashMap<u32, Vec<Vec<Run>>>;

/// Characters read per paragraph at most, bounding damaged counts.
const MAX_CHARACTERS: usize = 1 << 20;

pub fn read(cursor: &mut Cursor, styles: &Styles, texts: &mut Texts) -> Option<()> {
    match cursor.version {
        0..600 => Some(()),
        600..700 => read_version6(cursor, styles, texts),
        1600.. => read_version16(cursor, styles, texts),
        _ => read_version7(cursor, styles, texts),
    }
}

fn skip_text_on_path(cursor: &mut Cursor, fields: usize) {
    cursor.skip(4 * fields);
}

fn read_version7(cursor: &mut Cursor, styles: &Styles, texts: &mut Texts) -> Option<()> {
    let version = cursor.version;
    let frame_flag = cursor.u32()?;
    cursor.skip(0x20);
    if version >= 1500 {
        cursor.skip(1);
    }
    let mut on_path = false;
    if version <= 700 && cursor.u32()? == 1 {
        on_path = true;
        skip_text_on_path(cursor, 8);
    }
    let frames = cursor.u32()?;
    let mut text_id = 0;
    for _ in 0..frames.min(1024) {
        text_id = cursor.u32()?;
        cursor.skip(48);
        if version > 700 {
            if cursor.u32()? == 1 {
                on_path = true;
                let mut fields = 8;
                if version > 1200 {
                    fields += 2;
                }
                if version >= 1500 {
                    fields += 2;
                }
                skip_text_on_path(cursor, fields);
            } else if version >= 1500 {
                cursor.skip(8);
            }
        }
        if frame_flag == 0 {
            cursor.skip(match version {
                1500.. => 40,
                1400.. => 36,
                801.. => 34,
                800 => 32,
                _ => 36,
            });
        } else if version >= 1500 {
            cursor.skip(4);
        }
    }
    if on_path {
        return Some(());
    }
    let paragraphs = cursor.u32()?;
    for _ in 0..paragraphs.min(4096) {
        let style_id = cursor.u32()?;
        cursor.skip(1);
        if version > 1200 && frame_flag != 0 {
            cursor.skip(1);
        }
        let count = cursor.u32()?;
        let mut overrides = HashMap::new();
        for i in 0..count.min(4096) {
            cursor.skip(2);
            let flags = cursor.u8()?;
            let more = if version >= 800 { cursor.u8()? } else { 0 };
            let mut style = TextStyle::default();
            if flags & 0x01 != 0 {
                let font = cursor.u16()?;
                if let Some((name, encoding)) = styles.fonts.get(&u32::from(font)) {
                    style.font.clone_from(name);
                    style.charset = Some(*encoding);
                }
                let charset = cursor.u16()?;
                if charset != 0 {
                    style.charset = Some(charset);
                }
            }
            if flags & 0x02 != 0 {
                apply_style_word(&mut style, cursor.u32()?);
            }
            if flags & 0x04 != 0 {
                style.size = cursor.coordinate()?;
            }
            if flags & 0x08 != 0 {
                cursor.skip(4);
            }
            if flags & 0x10 != 0 {
                cursor.skip(4);
            }
            if flags & 0x20 != 0 {
                cursor.skip(4);
            }
            if flags & 0x40 != 0 {
                let fill = cursor.u32()?;
                style.fill = styles.fills.get(&fill).cloned();
                if version >= 1300 {
                    cursor.skip(48);
                }
            }
            if flags & 0x80 != 0 {
                let outline = cursor.u32()?;
                style.line = styles.lines.get(&outline).cloned();
            }
            if more & 0x08 != 0 {
                if version >= 1300 {
                    let length = cursor.u32()? as usize;
                    cursor.skip(length * 2);
                } else {
                    cursor.skip(4);
                }
            }
            if more & 0x20 != 0 {
                // A fill id follows, or a single zero byte when there is none.
                if cursor.u8()? != 0 {
                    cursor.back(1);
                    cursor.skip(4);
                    if version >= 1500 {
                        cursor.skip(48);
                    }
                }
            }
            overrides.insert(2 * i, style);
        }
        let wide = version >= 1200;
        let count = (cursor.u32()? as usize).min(cursor.remaining() / if wide { 8 } else { 4 });
        let descriptions = (0..count)
            .map(|_| {
                let value =
                    if wide { (cursor.u64()? & 0xFFFF_FFFF) as u32 } else { cursor.u32()? };
                Some(((value >> 16) | (value & 1)) as u8)
            })
            .collect::<Option<Vec<_>>>()?;
        let bytes = if wide { cursor.u32()? as usize } else { count };
        let data = cursor.bytes(bytes.min(MAX_CHARACTERS))?.to_vec();
        cursor.skip(1);
        collect(texts, styles, text_id, style_id, &data, &descriptions, &overrides);
    }
    Some(())
}

fn read_version16(cursor: &mut Cursor, styles: &Styles, texts: &mut Texts) -> Option<()> {
    let version = cursor.version;
    let frame_flag = cursor.u32()?;
    cursor.skip(37);
    let frames = cursor.u32()?;
    let mut text_id = 0;
    let mut on_path = false;
    for _ in 0..frames.min(1024) {
        text_id = cursor.u32()?;
        cursor.skip(48);
        if cursor.u32()? == 1 {
            // Text along a curve needs the curve; it is left out rather than misplaced.
            on_path = true;
            skip_text_on_path(cursor, 12);
        } else {
            cursor.skip(8);
        }
        if frame_flag == 0 {
            cursor.skip(16);
            let length = cursor.u32()? as usize;
            cursor.skip(if version > 1600 { length } else { length * 2 });
        }
    }
    if on_path {
        return Some(());
    }
    let paragraphs = cursor.u32()?;
    let utf8 = version >= 1700;
    for _ in 0..paragraphs.min(4096) {
        let style_id = cursor.u32()?;
        cursor.skip(1);
        if frame_flag != 0 {
            cursor.skip(1);
        }
        let length = cursor.u32()? as usize * if utf8 { 1 } else { 2 };
        let mut default = TextStyle::default();
        style_from_json(cursor, length, utf8, &mut default);
        let records = cursor.u32()?;
        let mut overrides = HashMap::new();
        for i in 0..records.min(4096) {
            if cursor.remaining() < 17 {
                break;
            }
            let mut style = default.clone();
            cursor.skip(2);
            let flag1 = cursor.u16()?;
            let flag2 = cursor.u16()?;
            if flag2 & 0x04 != 0 {
                let length = cursor.u32()? as usize;
                cursor.skip(length * 2);
            }
            if flag1 != 0 || flag2 & 0x04 != 0 {
                let length = cursor.u32()? as usize * if utf8 { 1 } else { 2 };
                style_from_json(cursor, length, utf8, &mut style);
            }
            overrides.insert(2 * i, style);
        }
        let count = (cursor.u32()? as usize).min(cursor.remaining() / 8);
        let descriptions = (0..count)
            .map(|_| {
                let value = (cursor.u64()? & 0xFFFF_FFFF) as u32;
                Some(((value >> 16) | (value & 1)) as u8)
            })
            .collect::<Option<Vec<_>>>()?;
        let bytes = cursor.u32()? as usize;
        let data = cursor.bytes(bytes.min(MAX_CHARACTERS))?.to_vec();
        cursor.skip(1);
        if !data.is_empty() {
            collect(texts, styles, text_id, style_id, &data, &descriptions, &overrides);
        }
    }
    Some(())
}

fn read_version6(cursor: &mut Cursor, styles: &Styles, texts: &mut Texts) -> Option<()> {
    let frame_flag = cursor.u32()?;
    cursor.skip(0x18);
    if cursor.u32()? == 1 {
        // Text along a curve needs the curve; it is left out rather than misplaced.
        return Some(());
    }
    let frames = cursor.u32()?;
    let mut text_id = 0;
    for _ in 0..frames.min(1024) {
        text_id = cursor.u32()?;
        cursor.skip(48);
        if frame_flag == 0 {
            cursor.skip(8);
        }
    }
    let paragraphs = cursor.u32()?;
    for _ in 0..paragraphs.min(4096) {
        let style_id = cursor.u32()?;
        let count = cursor.u32()?;
        let mut overrides = HashMap::new();
        for i in 0..count.min(4096) {
            let mut style = TextStyle::default();
            let flags = cursor.u8()?;
            cursor.skip(3);
            if flags & 0x01 != 0 {
                let font = cursor.u16()?;
                if let Some((name, encoding)) = styles.fonts.get(&u32::from(font)) {
                    style.font.clone_from(name);
                    style.charset = Some(*encoding);
                }
                let charset = cursor.u16()?;
                if charset != 0 {
                    style.charset = Some(charset);
                }
            } else {
                cursor.skip(4);
            }
            cursor.skip(4);
            if flags & 0x04 != 0 {
                style.size = cursor.coordinate()?;
            } else {
                cursor.skip(4);
            }
            cursor.skip(44);
            if flags & 0x10 != 0 {
                style.fill = styles.fills.get(&cursor.u32()?).cloned();
            }
            if flags & 0x20 != 0 {
                style.line = styles.lines.get(&cursor.u32()?).cloned();
            }
            overrides.insert(2 * i, style);
        }
        let count = (cursor.u32()? as usize).min(cursor.remaining() / 12);
        cursor.skip(4);
        let mut data = Vec::with_capacity(count);
        let mut descriptions = Vec::with_capacity(count);
        for _ in 0..count {
            data.push(cursor.u8()?);
            cursor.skip(5);
            descriptions.push(cursor.u8()? << 1);
            cursor.skip(5);
        }
        collect(texts, styles, text_id, style_id, &data, &descriptions, &overrides);
    }
    Some(())
}

/// Splits a paragraph into runs wherever the character description changes.
fn collect(
    texts: &mut Texts,
    styles: &Styles,
    text_id: u32,
    style_id: u32,
    data: &[u8],
    descriptions: &[u8],
    overrides: &HashMap<u32, TextStyle>,
) {
    if data.is_empty() && overrides.is_empty() {
        return;
    }
    let base = styles.resolved(style_id);
    let style_for = |description: u8| {
        let mut style = base.clone();
        if let Some(over) = overrides.get(&u32::from(description & 0xFE)) {
            style.apply(over);
        }
        style
    };
    let mut runs: Vec<Run> = Vec::new();
    let mut current = 0_u8;
    let mut bytes: Vec<u8> = Vec::new();
    let mut flush = |bytes: &mut Vec<u8>, description: u8| {
        let style = style_for(description);
        let text = if description & 0x01 != 0 {
            let units: Vec<u16> =
                bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            String::from_utf16_lossy(&units)
        } else {
            codepage::decode(bytes, style.charset.unwrap_or(0))
        };
        bytes.clear();
        runs.push(Run { text, style });
    };
    let mut j = 0;
    for &description in descriptions {
        if j >= data.len() {
            break;
        }
        if description != current {
            if !bytes.is_empty() {
                flush(&mut bytes, current);
            }
            current = description;
        }
        bytes.push(data[j]);
        j += 1;
        if current & 0x01 != 0 && j < data.len() {
            bytes.push(data[j]);
            j += 1;
        }
    }
    flush(&mut bytes, current);
    texts.entry(text_id).or_default().push(runs);
}

/// Reads an X6+ JSON style string into `style`.
fn style_from_json(cursor: &mut Cursor, length: usize, utf8: bool, style: &mut TextStyle) {
    let length = length.min(cursor.remaining());
    let Some(bytes) = cursor.bytes(length) else { return };
    let text = if utf8 {
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        let units: Vec<u16> =
            bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    };
    let Some(root) = json::parse(&text) else { return };
    if let Some(latin) = root.path(&["character", "latin"]) {
        if let Some(font) = latin.get("font").and_then(Json::as_str) {
            style.font = font.to_owned();
        }
        let charset = latin.get("charset").and_then(Json::as_number).unwrap_or(0.0) as u16;
        if charset != 0 || style.charset.is_none() {
            style.charset = Some(charset);
        }
        if let Some(size) = latin.get("size").and_then(Json::as_number) {
            style.size = size / 254_000.0;
        }
        if let Some(weight) = latin.get("weight").and_then(Json::as_number) {
            apply_style_word(style, weight as u32);
        }
        if let Some(italic) = latin.get("italic").and_then(Json::as_number) {
            style.italic = Some(italic != 0.0);
        }
    }
    if let Some(outline) = root.path(&["character", "outline"]) {
        let mut line = LineStyle { kind: 0, stretch: 1.0, ..LineStyle::default() };
        if let Some(width) = outline.get("width").and_then(Json::as_number) {
            line.width = width / 254_000.0;
        }
        if let Some(colour) = outline.get("color").and_then(Json::as_str).and_then(colour_string) {
            line.colour = colour;
        }
        style.line = Some(line);
    }
    if let Some(fill) = root.path(&["character", "fill"]) {
        let kind = fill.get("type").and_then(Json::as_number).map_or(1, |t| t as u16);
        let colour = fill
            .get("primaryColor")
            .and_then(Json::as_str)
            .and_then(colour_string)
            .unwrap_or_default();
        style.fill = Some(FillStyle {
            kind,
            colour1: colour,
            colour2: colour,
            gradient: Default::default(),
            image: Default::default(),
        });
    }
    if let Some(align) = root.path(&["paragraph", "justify"]).and_then(Json::as_number) {
        style.align = align as u32;
    }
}

/// CorelDRAW's font style word: 0x40 regular, 0x80 italic, 0x1000 bold,
/// 0x2000 bold italic.
fn apply_style_word(style: &mut TextStyle, word: u32) {
    const ITALIC: u32 = 0x80;
    const BOLD: u32 = 0x1000;
    const BOLD_ITALIC: u32 = 0x2000;
    if word == 0 {
        return;
    }
    style.weight = Some(if word & (BOLD | BOLD_ITALIC) != 0 { 700 } else { 400 });
    style.italic = Some(word & (ITALIC | BOLD_ITALIC) != 0);
}

/// Colour strings such as "CMYK,USER,0,100,100,0,100,<guid>".
pub fn colour_string(text: &str) -> Option<CdrColour> {
    // A fallback after "~," is more reliable than the spot colour before it.
    if let Some((_, fallback)) = text.split_once(",~,") {
        let start = fallback.split_once(',').map(|(_, rest)| rest).unwrap_or(fallback);
        let start = start.split_once(',').map(|(_, rest)| rest).unwrap_or(start);
        if let Some(colour) = colour_string(start.split(",~,").next().unwrap_or(start)) {
            return Some(colour);
        }
    }
    let mut parts = text.split(',').map(str::trim);
    let model = match parts.next()? {
        "CMYK" => 2,
        "CMYK255" => 3,
        "RGB255" => 5,
        "HSB" => 6,
        "HLS" => 7,
        "GRAY255" => 9,
        "YIQ255" => 11,
        "LAB" => 12,
        "PANTONEHX" => 14,
        "LAB255" => 18,
        "REGCOLOR" => 20,
        "SPOT" => 25,
        _ => 0,
    };
    let _palette = parts.next()?;
    let values: Vec<u32> = parts.map_while(|p| p.parse().ok()).collect();
    let value = match values[..] {
        [a, b, c, d, _, ..] => a | b << 8 | c << 16 | d << 24,
        [a, b, c, _] if model == 5 => c | b << 8 | a << 16,
        [a, b, c, _] if model == 6 || model == 7 => a | b << 16 | c << 24,
        [a, b, c, _] => a | b << 8 | c << 16,
        [a, b] if model == 25 || model == 14 => b << 16 | a,
        [a, ..] => a,
        [] => return None,
    };
    Some(CdrColour { model, palette: 0, value })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_colour_strings() {
        let red =
            colour_string("RGB255,USER,255,0,0,100,00000000-0000-0000-0000-000000000000").unwrap();
        assert_eq!(red, CdrColour { model: 5, palette: 0, value: 0x00FF_0000 });
        let black =
            colour_string("CMYK,USER,0,0,0,100,100,00000000-0000-0000-0000-000000000000").unwrap();
        assert_eq!(black.value, 100 << 24);
    }
}
