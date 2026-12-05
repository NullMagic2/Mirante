//! Module: mirante_format_cdr::styles
//! Purpose: Fill and outline records (`fild`, `outl`), arrowheads (`arrw`),
//! fonts (`font`) and the style table (`stlt`).
//! Created: 2026-12-05
//! Architecture: Byte layouts are ported from libcdr's CDRParser (MPL-2.0),
//! keeping its version thresholds. Parsers return None for damaged records.

use crate::colour::{CdrColour, Colours};
use crate::cursor::Cursor;
use crate::shapes::points_path;
use mirante_vector::Path;
use std::collections::HashMap;

pub const FILL_SOLID: u16 = 1;
pub const FILL_GRADIENT: u16 = 2;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GradientFill {
    pub kind: u8,
    pub angle: f64,
    pub edge_offset: i32,
    pub centre_x: i32,
    pub centre_y: i32,
    pub mid_point: f64,
    pub stops: Vec<(CdrColour, f64)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageFill {
    pub id: u32,
    pub width: f64,
    pub height: f64,
    pub relative: bool,
    pub flags: u8,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FillStyle {
    pub kind: u16,
    pub colour1: CdrColour,
    pub colour2: CdrColour,
    pub gradient: GradientFill,
    pub image: ImageFill,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LineStyle {
    pub kind: u16,
    pub caps: u16,
    pub join: u16,
    pub width: f64,
    pub stretch: f64,
    pub colour: CdrColour,
    pub dashes: Vec<u16>,
    pub start_arrow: Option<Path>,
    pub end_arrow: Option<Path>,
}

impl LineStyle {
    pub const NONE_BIT: u16 = 0x01;
    pub const DASHED_BIT: u16 = 0x04;
    pub const SCALES_BIT: u16 = 0x20;
}

/// A paragraph or character style: what text uses and objects may inherit.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextStyle {
    pub charset: Option<u16>,
    pub font: String,
    pub size: f64,
    /// CSS weight (400 regular, 700 bold) and slant, when the style sets them.
    pub weight: Option<u16>,
    pub italic: Option<bool>,
    pub align: u32,
    pub fill: Option<FillStyle>,
    pub line: Option<LineStyle>,
    pub parent: u32,
}

impl TextStyle {
    /// Applies the fields `other` sets, as libcdr's overrideStyle does.
    pub fn apply(&mut self, other: &Self) {
        if other.charset.is_some() || !other.font.is_empty() {
            self.charset = other.charset;
            self.font.clone_from(&other.font);
        }
        if other.size.abs() > 1e-9 {
            self.size = other.size;
        }
        if other.align != 0 {
            self.align = other.align;
        }
        if other.weight.is_some() {
            self.weight = other.weight;
        }
        if other.italic.is_some() {
            self.italic = other.italic;
        }
        if other.line.is_some() {
            self.line.clone_from(&other.line);
        }
        if other.fill.is_some() {
            self.fill.clone_from(&other.fill);
        }
    }
}

/// Everything collected from the document's style records.
#[derive(Default)]
pub struct Styles {
    pub fills: HashMap<u32, FillStyle>,
    pub lines: HashMap<u32, LineStyle>,
    pub arrows: HashMap<u32, Path>,
    pub fonts: HashMap<u32, (String, u16)>,
    pub text_styles: HashMap<u32, TextStyle>,
    pub colours: Colours,
}

impl Styles {
    /// A style with its parents applied underneath it.
    pub fn resolved(&self, id: u32) -> TextStyle {
        let mut chain = Vec::new();
        let mut next = Some(id);
        while let Some(current) = next.filter(|&i| i != 0 && chain.len() < 32) {
            let Some(style) = self.text_styles.get(&current) else { break };
            chain.push(style);
            next = Some(style.parent);
        }
        let mut style = TextStyle::default();
        for layer in chain.into_iter().rev() {
            style.apply(layer);
        }
        style
    }

    pub fn read_fill(&mut self, cursor: &mut Cursor) -> Option<()> {
        let version = cursor.version;
        let id = cursor.u32()?;
        if version >= 1300 {
            cursor.skip(8);
        }
        let kind = cursor.u16()?;
        let mut fill = FillStyle {
            kind,
            colour1: CdrColour::default(),
            colour2: CdrColour::default(),
            gradient: GradientFill::default(),
            image: ImageFill::default(),
        };
        match kind {
            1 => {
                cursor.skip(if version >= 1300 { 13 } else { 2 });
                fill.colour1 = CdrColour::read(cursor)?;
            }
            2 => fill.gradient = read_gradient(cursor)?,
            7 => {
                cursor.skip(if version >= 1300 { 8 } else { 2 });
                let id = cursor.u32()?;
                let (width, height) = (cursor.integer()?, cursor.integer()?);
                fill.image = image_fill_tail(cursor, id, width, height, version < 900)?;
                cursor.skip(if version >= 1300 { 6 } else { 1 });
                fill.colour1 = CdrColour::read(cursor)?;
                cursor.skip(if version >= 1600 {
                    31
                } else if version >= 1300 {
                    10
                } else {
                    0
                });
                fill.colour2 = CdrColour::read(cursor)?;
            }
            9..=11 => {
                if version < 600 && kind != 10 {
                    fill.kind = 10;
                }
                if version >= 1300 {
                    skip_x3_optional(cursor);
                    cursor.back(4);
                } else {
                    cursor.skip(2);
                }
                let id = if kind == 11 { cursor.u32()? } else { cursor.unsigned()? };
                if kind == 11 && version < 600 {
                    fill.image =
                        ImageFill { id, width: 1.0, height: 1.0, relative: true, flags: 0 };
                } else {
                    let (width, height) = (cursor.unsigned()? as i32, cursor.unsigned()? as i32);
                    fill.image = image_fill_tail(cursor, id, width, height, version < 900)?;
                    cursor.skip(if version >= 1300 { 17 } else { 21 });
                    if version >= 600 {
                        fill.image.id = cursor.unsigned()?;
                    }
                }
            }
            _ => {}
        }
        self.fills.insert(id, fill);
        Some(())
    }

    pub fn read_outline(&mut self, cursor: &mut Cursor) -> Option<()> {
        let version = cursor.version;
        let id = cursor.u32()?;
        if version >= 1300 {
            // Tagged blocks precede the outline proper, which is block 1.
            let mut length = 0;
            loop {
                cursor.skip(length);
                let tag = cursor.u32()?;
                length = cursor.u32()? as usize;
                if tag == 1 {
                    break;
                }
            }
        }
        let kind = cursor.u16()?;
        let caps = cursor.u16()?;
        let join = cursor.u16()?;
        if (600..1300).contains(&version) {
            cursor.skip(2);
        }
        let width = cursor.coordinate()?;
        let stretch = f64::from(cursor.u16()?) / 100.0;
        if version >= 600 {
            cursor.skip(2);
        }
        let _angle = cursor.angle()?;
        cursor.skip(if version >= 1300 {
            46
        } else if version >= 600 {
            52
        } else {
            0
        });
        let colour = CdrColour::read(cursor)?;
        cursor.skip(if version < 600 { 10 } else { 16 });
        let count = usize::from(cursor.u16()?).min(cursor.remaining() / 2);
        let dash_start = cursor.position();
        let dashes = (0..count).map(|_| cursor.u16()).collect::<Option<Vec<_>>>()?;
        cursor.seek(dash_start + if version < 600 { 20 } else { 22 });
        let start = cursor.u32().unwrap_or(0);
        let end = cursor.u32().unwrap_or(0);
        let line = LineStyle {
            kind,
            caps,
            join,
            width,
            stretch,
            colour,
            dashes,
            start_arrow: self.arrows.get(&start).cloned(),
            end_arrow: self.arrows.get(&end).cloned(),
        };
        self.lines.insert(id, line);
        Some(())
    }

    pub fn read_arrow(&mut self, cursor: &mut Cursor) -> Option<()> {
        if cursor.version < 600 {
            return Some(());
        }
        let id = cursor.u32()?;
        cursor.skip(4);
        let count = usize::from(cursor.u16()?);
        cursor.skip(4);
        let count = count.min(cursor.remaining() / 9);
        let types = cursor.bytes(count)?.to_vec();
        cursor.skip(1);
        // Arrowheads store y before x.
        let points = (0..count)
            .map(|_| {
                let y = cursor.coordinate()?;
                Some((cursor.coordinate()?, y))
            })
            .collect::<Option<Vec<_>>>()?;
        self.arrows.insert(id, points_path(&points, &types));
        Some(())
    }

    pub fn read_font(&mut self, cursor: &mut Cursor) -> Option<()> {
        let id = cursor.u16()?;
        let encoding = cursor.u16()?;
        cursor.skip(14);
        let name = if cursor.version >= 1200 {
            let mut units = Vec::new();
            while let Some(unit) = cursor.u16().filter(|&u| u != 0) {
                units.push(unit);
            }
            String::from_utf16_lossy(&units)
        } else {
            let mut bytes = Vec::new();
            while let Some(byte) = cursor.u8().filter(|&b| b != 0) {
                bytes.push(byte);
            }
            crate::codepage::decode(&bytes, encoding)
        };
        // The first font with an id is the real one; later ones are substitutes.
        self.fonts.entry(u32::from(id)).or_insert((strip_codepage_suffix(&name), encoding));
        Some(())
    }

    pub fn read_palette_entry(&mut self, cursor: &mut Cursor) -> Option<()> {
        let id = cursor.u32()?;
        cursor.skip(40);
        let colour = CdrColour::read(cursor)?;
        self.colours.palette.insert(id, colour);
        Some(())
    }

    /// The `stlt` table: fills, outlines, fonts and alignments that text and
    /// objects refer to by style id.
    pub fn read_style_table(&mut self, cursor: &mut Cursor) -> Option<()> {
        let version = cursor.version;
        if version < 700 {
            return Some(());
        }
        let records = cursor.u32()?;
        if records == 0 {
            return Some(());
        }
        let fill_size = 12 + if version >= 1300 { 48 } else { 0 };
        let fills = (cursor.u32()? as usize).min(cursor.remaining() / fill_size);
        let mut fill_ids = HashMap::new();
        for _ in 0..fills {
            let id = cursor.u32()?;
            cursor.skip(4);
            fill_ids.insert(id, cursor.u32()?);
            if version >= 1300 {
                cursor.skip(48);
            }
        }
        let outlines = (cursor.u32()? as usize).min(cursor.remaining() / 12);
        let mut outline_ids = HashMap::new();
        for _ in 0..outlines {
            let id = cursor.u32()?;
            cursor.skip(4);
            outline_ids.insert(id, cursor.u32()?);
        }
        let font_skip = if version < 1000 { 12 } else { 20 };
        let fonts = cursor.u32()? as usize;
        let font_size = 20 + 2 * font_skip;
        let mut font_records = HashMap::new();
        for _ in 0..fonts.min(cursor.remaining() / font_size) {
            let id = cursor.u32()?;
            cursor.skip(font_skip);
            let font = cursor.u16()?;
            let encoding = cursor.u16()?;
            cursor.skip(8);
            let size = cursor.coordinate()?;
            cursor.skip(font_skip);
            font_records.insert(id, (font, encoding, size));
        }
        let aligns = (cursor.u32()? as usize).min(cursor.remaining() / 12);
        let mut align_ids = HashMap::new();
        for _ in 0..aligns {
            let id = cursor.u32()?;
            cursor.skip(4);
            align_ids.insert(id, cursor.u32()?);
        }
        let intervals = cursor.u32()? as usize;
        cursor.skip(52 * intervals);
        let set5s = cursor.u32()? as usize;
        cursor.skip(152 * set5s);
        let tabs = cursor.u32()? as usize;
        cursor.skip(784 * tabs);
        let bullets = cursor.u32()?;
        for _ in 0..bullets {
            if cursor.remaining() < 16 {
                break;
            }
            cursor.skip(40);
            if version > 1300 {
                cursor.skip(4);
            }
            if version >= 1300 {
                let present = cursor.u32()?;
                cursor.skip(if present != 0 { 68 } else { 12 });
            } else {
                cursor.skip(20);
                if version >= 1000 {
                    cursor.skip(8);
                }
                if cursor.u32()? != 0 {
                    cursor.skip(8);
                }
                cursor.skip(8);
            }
        }
        let indents = cursor.u32()? as usize;
        let coordinate = if version < 600 { 2 } else { 4 };
        cursor.skip(indents * (16 + 3 * coordinate));
        let hyphens = cursor.u32()? as usize;
        cursor.skip(hyphens * if version >= 1300 { 36 } else { 32 });
        let drop_caps = cursor.u32()? as usize;
        cursor.skip(28 * drop_caps);
        let set11 = version > 800;
        if set11 {
            let count = cursor.u32()? as usize;
            cursor.skip(12 * count);
        }
        for _ in 0..records {
            if cursor.remaining() < 32 {
                break;
            }
            let fields = cursor.u32()?;
            let id = cursor.u32()?;
            let parent = cursor.u32()?;
            cursor.skip(8);
            let name_length = cursor.u32()? as usize * if version >= 1200 { 2 } else { 1 };
            cursor.skip(name_length);
            let fill = cursor.u32()?;
            let outline = cursor.u32()?;
            let (mut font, mut align) = (0, 0);
            if fields > 1 {
                font = cursor.u32()?;
                align = cursor.u32()?;
                cursor.skip(8);
                if set11 {
                    cursor.skip(4);
                }
            }
            if fields > 2 {
                cursor.skip(20);
            }
            let mut style = TextStyle { parent, ..TextStyle::default() };
            if let Some(&(font_id, encoding, size)) = font_records.get(&font) {
                if let Some((name, font_encoding)) = self.fonts.get(&u32::from(font_id)) {
                    style.font.clone_from(name);
                    style.charset = Some(*font_encoding);
                }
                if encoding != 0 {
                    style.charset = Some(encoding);
                }
                style.size = size;
            }
            style.align = align_ids.get(&align).copied().unwrap_or(0);
            style.fill = fill_ids.get(&fill).and_then(|f| self.fills.get(f)).cloned();
            style.line = outline_ids.get(&outline).and_then(|o| self.lines.get(o)).cloned();
            self.text_styles.insert(id, style);
        }
        Some(())
    }
}

fn read_gradient(cursor: &mut Cursor) -> Option<GradientFill> {
    let version = cursor.version;
    cursor.skip(if version >= 1300 { 8 } else { 2 });
    let kind = cursor.u8()?;
    let edge_offset = if version >= 1300 {
        cursor.skip(17);
        i32::from(cursor.i16()?)
    } else if version >= 600 {
        cursor.skip(19);
        cursor.i32()?
    } else {
        cursor.skip(11);
        i32::from(cursor.i16()?)
    };
    let angle = cursor.angle()?;
    let centre_x = cursor.integer()?;
    let centre_y = cursor.integer()?;
    if version >= 600 {
        cursor.skip(2);
    }
    let _mode = cursor.unsigned()?;
    let mid_point = f64::from(cursor.u8()?) / 100.0;
    cursor.skip(1);
    let count = cursor.unsigned()? & 0xFFFF;
    if version >= 1300 {
        cursor.skip(3);
    }
    let mut stops = Vec::new();
    for _ in 0..count.min(256) {
        let colour = CdrColour::read(cursor)?;
        cursor.skip(if version >= 1400 {
            26
        } else if version >= 1300 {
            5
        } else {
            0
        });
        let offset = f64::from(cursor.unsigned()? & 0xFFFF) / 100.0;
        if version >= 1300 {
            cursor.skip(3);
        }
        stops.push((colour, offset));
    }
    Some(GradientFill { kind, angle, edge_offset, centre_x, centre_y, mid_point, stops })
}

/// The part shared by pattern and bitmap fills after the tile size.
fn image_fill_tail(
    cursor: &mut Cursor,
    id: u32,
    width: i32,
    height: i32,
    old: bool,
) -> Option<ImageFill> {
    cursor.skip(4);
    let _reference_offset = cursor.u16()?;
    let flags = cursor.u8()?;
    let units = cursor.translation_units();
    let relative = flags & 0x04 != 0 && old;
    let (width, height) = if relative {
        (f64::from(width) / 100.0, f64::from(height) / 100.0)
    } else {
        (f64::from(width) / units, f64::from(height) / units)
    };
    Some(ImageFill { id, width, height, relative, flags })
}

/// Skips the optional tagged blocks CorelDRAW X3 and later put in fills.
pub fn skip_x3_optional(cursor: &mut Cursor) {
    if cursor.version < 1300 {
        return;
    }
    loop {
        match cursor.u32() {
            Some(0x640) => match cursor.u32() {
                Some(length) => cursor.skip(length as usize),
                None => return,
            },
            Some(0x514) => cursor.skip(4),
            Some(_) => {
                cursor.back(4);
                return;
            }
            None => return,
        }
    }
}

/// Font names may end in a reversed code page tag such as " CE" or " Cyr".
fn strip_codepage_suffix(name: &str) -> String {
    for suffix in [
        " CE",
        " Cyrillic",
        " Cyr",
        " CYR",
        " Baltic",
        " Greek",
        " Tur",
        " TUR",
        " Hebrew",
        " Arabic",
        " Thai",
    ] {
        if let Some(stripped) = name.strip_suffix(suffix) {
            return stripped.to_owned();
        }
    }
    name.to_owned()
}
