//! Module: mirante_vector::font::sfnt
//! Purpose: Reads TrueType and OpenType fonts: character map, advances,
//! kerning, and glyph outlines from `glyf` or `CFF `.
//! Created: 2026-12-05
//! Architecture: Tables are located once in `Font::parse`; glyphs are decoded
//! on demand into Paths in font units with y pointing up. Malformed fonts give
//! empty glyphs rather than errors, since one bad glyph should not lose a page.

use super::cff::Cff;
use crate::geom::Point;
use crate::path::Path;
use std::sync::Arc;

const TAG_TRUETYPE: u32 = 0x0001_0000;
const TAG_OPENTYPE_CFF: &[u8; 4] = b"OTTO";
const TAG_APPLE_TRUETYPE: &[u8; 4] = b"true";
const TAG_COLLECTION: &[u8; 4] = b"ttcf";
/// Composite glyphs nested deeper than this are treated as broken.
const MAX_COMPONENT_DEPTH: u32 = 8;

pub(crate) fn u8_at(data: &[u8], offset: usize) -> Option<u8> {
    data.get(offset).copied()
}

pub(crate) fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(offset..offset + 2)?.try_into().ok()?))
}

pub(crate) fn i16_at(data: &[u8], offset: usize) -> Option<i16> {
    u16_at(data, offset).map(|v| v as i16)
}

pub(crate) fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(offset..offset + 4)?.try_into().ok()?))
}

/// Byte ranges of a face's tables inside the file.
pub(crate) fn table_directory(data: &[u8], face: u32) -> Option<Vec<([u8; 4], usize, usize)>> {
    let start = face_offset(data, face)?;
    let version = u32_at(data, start)?;
    let tag = data.get(start..start + 4)?;
    if version != TAG_TRUETYPE && tag != TAG_OPENTYPE_CFF && tag != TAG_APPLE_TRUETYPE {
        return None;
    }
    let count = usize::from(u16_at(data, start + 4)?);
    (0..count)
        .map(|i| {
            let record = start + 12 + i * 16;
            let tag: [u8; 4] = data.get(record..record + 4)?.try_into().ok()?;
            Some((tag, u32_at(data, record + 8)? as usize, u32_at(data, record + 12)? as usize))
        })
        .collect()
}

/// Where face `index` starts: 0 for single fonts, from the header for collections.
pub(crate) fn face_offset(data: &[u8], index: u32) -> Option<usize> {
    if data.get(0..4)? != TAG_COLLECTION {
        return (index == 0).then_some(0);
    }
    let count = u32_at(data, 8)?;
    (index < count).then(|| u32_at(data, 12 + index as usize * 4)).flatten().map(|v| v as usize)
}

/// Number of faces in a font file (collections hold several).
pub fn face_count(data: &[u8]) -> u32 {
    if data.get(0..4) == Some(TAG_COLLECTION) { u32_at(data, 8).unwrap_or(0) } else { 1 }
}

enum Outlines {
    TrueType { loca: Vec<usize>, glyf: (usize, usize) },
    Cff(Cff),
}

enum CharMap {
    /// Format 4: segments of (end, start, delta, range offset position).
    Segments { segments: Vec<(u16, u16, i16, usize)> },
    /// Format 12: (first code point, last, first glyph).
    Groups(Vec<(u32, u32, u32)>),
}

pub struct Font {
    data: Arc<Vec<u8>>,
    units_per_em: f64,
    ascender: f64,
    descender: f64,
    glyph_count: u16,
    advances: Vec<u16>,
    char_map: Option<CharMap>,
    /// Symbol fonts map their characters into U+F000..U+F0FF.
    symbol: bool,
    kerning: Vec<(u32, i16)>,
    outlines: Outlines,
}

impl Font {
    pub fn parse(data: Arc<Vec<u8>>, face: u32) -> Option<Self> {
        let tables = table_directory(&data, face)?;
        let find = |tag: &[u8; 4]| {
            tables.iter().find(|(t, ..)| t == tag).and_then(|&(_, offset, length)| {
                (offset.checked_add(length)? <= data.len()).then_some((offset, length))
            })
        };
        let (head, _) = find(b"head")?;
        let units_per_em = f64::from(u16_at(&data, head + 18)?).max(1.0);
        let long_offsets = i16_at(&data, head + 50)? != 0;
        let (maxp, _) = find(b"maxp")?;
        let glyph_count = u16_at(&data, maxp + 4)?;
        let (hhea, _) = find(b"hhea")?;
        let ascender = f64::from(i16_at(&data, hhea + 4)?);
        let descender = f64::from(i16_at(&data, hhea + 6)?);
        let metric_count = usize::from(u16_at(&data, hhea + 34)?);
        let (hmtx, hmtx_length) = find(b"hmtx")?;
        let metric_count = metric_count.min(hmtx_length / 4);
        let advances = (0..metric_count).filter_map(|i| u16_at(&data, hmtx + i * 4)).collect();

        let outlines = if let Some((cff, length)) = find(b"CFF ") {
            Outlines::Cff(Cff::parse(&data[cff..cff + length])?)
        } else {
            let (loca, loca_length) = find(b"loca")?;
            let glyf = find(b"glyf")?;
            let entries = usize::from(glyph_count) + 1;
            let loca = (0..entries)
                .map_while(|i| {
                    if long_offsets {
                        (i * 4 + 4 <= loca_length)
                            .then(|| u32_at(&data, loca + i * 4))
                            .flatten()
                            .map(|v| v as usize)
                    } else {
                        (i * 2 + 2 <= loca_length)
                            .then(|| u16_at(&data, loca + i * 2))
                            .flatten()
                            .map(|v| usize::from(v) * 2)
                    }
                })
                .collect();
            Outlines::TrueType { loca, glyf }
        };
        let (char_map, symbol) = match find(b"cmap") {
            Some((cmap, length)) => read_cmap(&data[cmap..cmap + length], cmap),
            None => (None, false),
        };
        let kerning = find(b"kern").map(|(k, l)| read_kern(&data[k..k + l])).unwrap_or_default();
        Some(Self {
            data,
            units_per_em,
            ascender,
            descender,
            glyph_count,
            advances,
            char_map,
            symbol,
            kerning,
            outlines,
        })
    }

    pub fn units_per_em(&self) -> f64 {
        self.units_per_em
    }

    pub fn ascender(&self) -> f64 {
        self.ascender
    }

    pub fn descender(&self) -> f64 {
        self.descender
    }

    /// The glyph for a character, or None when the font lacks it.
    pub fn glyph(&self, ch: char) -> Option<u16> {
        let code = u32::from(ch);
        let glyph = self.map(code).filter(|&g| g != 0);
        match glyph {
            None if self.symbol && code < 0x100 => self.map(0xF000 | code).filter(|&g| g != 0),
            found => found,
        }
    }

    fn map(&self, code: u32) -> Option<u16> {
        let glyph = match self.char_map.as_ref()? {
            CharMap::Groups(groups) => {
                let index = groups.partition_point(|&(_, last, _)| last < code);
                let &(first, last, start) = groups.get(index)?;
                if code < first || code > last {
                    return None;
                }
                start.checked_add(code - first)?
            }
            CharMap::Segments { segments } => {
                let code = u16::try_from(code).ok()?;
                let index = segments.partition_point(|&(end, ..)| end < code);
                let &(_, start, delta, range_position) = segments.get(index)?;
                if code < start {
                    return None;
                }
                let range_offset = usize::from(u16_at(&self.data, range_position)?);
                if range_offset == 0 {
                    u32::from(code.wrapping_add(delta as u16))
                } else {
                    let position = range_position + range_offset + usize::from(code - start) * 2;
                    let glyph = u16_at(&self.data, position)?;
                    if glyph == 0 {
                        return None;
                    }
                    u32::from(glyph.wrapping_add(delta as u16))
                }
            }
        };
        u16::try_from(glyph).ok().filter(|&g| g < self.glyph_count)
    }

    /// Horizontal advance in font units.
    pub fn advance(&self, glyph: u16) -> f64 {
        let index = usize::from(glyph).min(self.advances.len().saturating_sub(1));
        self.advances.get(index).map_or(self.units_per_em / 2.0, |&a| f64::from(a))
    }

    /// Pair kerning from the `kern` table, in font units.
    pub fn kerning(&self, left: u16, right: u16) -> f64 {
        let key = u32::from(left) << 16 | u32::from(right);
        self.kerning
            .binary_search_by_key(&key, |&(k, _)| k)
            .map_or(0.0, |i| f64::from(self.kerning[i].1))
    }

    /// The glyph's outline in font units, y up.
    pub fn outline(&self, glyph: u16) -> Path {
        let mut path = Path::new();
        match &self.outlines {
            Outlines::TrueType { loca, glyf } => {
                self.truetype_glyph(loca, *glyf, glyph, &crate::Transform::IDENTITY, &mut path, 0);
            }
            Outlines::Cff(cff) => cff.glyph(glyph, &mut path),
        }
        path
    }

    fn truetype_glyph(
        &self,
        loca: &[usize],
        (glyf, glyf_length): (usize, usize),
        glyph: u16,
        transform: &crate::Transform,
        path: &mut Path,
        depth: u32,
    ) -> Option<()> {
        let index = usize::from(glyph);
        let (start, end) = (*loca.get(index)?, *loca.get(index + 1)?);
        if end <= start || end > glyf_length || depth > MAX_COMPONENT_DEPTH {
            return Some(());
        }
        let data = &self.data[glyf + start..glyf + end];
        let contours = i16_at(data, 0)?;
        if contours >= 0 {
            simple_glyph(data, contours as usize, transform, path)
        } else {
            self.composite_glyph(loca, (glyf, glyf_length), data, transform, path, depth)
        }
    }

    fn composite_glyph(
        &self,
        loca: &[usize],
        glyf: (usize, usize),
        data: &[u8],
        transform: &crate::Transform,
        path: &mut Path,
        depth: u32,
    ) -> Option<()> {
        const ARGS_ARE_WORDS: u16 = 0x0001;
        const ARGS_ARE_XY: u16 = 0x0002;
        const HAS_SCALE: u16 = 0x0008;
        const MORE: u16 = 0x0020;
        const HAS_XY_SCALE: u16 = 0x0040;
        const HAS_2X2: u16 = 0x0080;
        let mut at = 10;
        loop {
            let flags = u16_at(data, at)?;
            let component = u16_at(data, at + 2)?;
            at += 4;
            let (dx, dy) = if flags & ARGS_ARE_WORDS != 0 {
                at += 4;
                (f64::from(i16_at(data, at - 4)?), f64::from(i16_at(data, at - 2)?))
            } else {
                at += 2;
                (f64::from(data[at - 2] as i8), f64::from(data[at - 1] as i8))
            };
            let f2dot14 = |offset: usize| i16_at(data, offset).map(|v| f64::from(v) / 16384.0);
            let (a, b, c, d) = if flags & HAS_SCALE != 0 {
                at += 2;
                let s = f2dot14(at - 2)?;
                (s, 0.0, 0.0, s)
            } else if flags & HAS_XY_SCALE != 0 {
                at += 4;
                (f2dot14(at - 4)?, 0.0, 0.0, f2dot14(at - 2)?)
            } else if flags & HAS_2X2 != 0 {
                at += 8;
                (f2dot14(at - 8)?, f2dot14(at - 6)?, f2dot14(at - 4)?, f2dot14(at - 2)?)
            } else {
                (1.0, 0.0, 0.0, 1.0)
            };
            // Point-matching placement (args not x/y) is rare; such parts are placed at 0,0.
            let (dx, dy) = if flags & ARGS_ARE_XY != 0 { (dx, dy) } else { (0.0, 0.0) };
            let local = crate::Transform::new(a, b, c, d, dx, dy).then(transform);
            self.truetype_glyph(loca, glyf, component, &local, path, depth + 1);
            if flags & MORE == 0 {
                return Some(());
            }
        }
    }
}

fn simple_glyph(
    data: &[u8],
    contours: usize,
    transform: &crate::Transform,
    path: &mut Path,
) -> Option<()> {
    const ON_CURVE: u8 = 0x01;
    const X_SHORT: u8 = 0x02;
    const Y_SHORT: u8 = 0x04;
    const REPEAT: u8 = 0x08;
    const X_SAME_OR_POSITIVE: u8 = 0x10;
    const Y_SAME_OR_POSITIVE: u8 = 0x20;
    let mut ends = Vec::with_capacity(contours);
    for i in 0..contours {
        ends.push(usize::from(u16_at(data, 10 + i * 2)?));
    }
    let point_count = ends.last().map_or(0, |&e| e + 1);
    let instructions = usize::from(u16_at(data, 10 + contours * 2)?);
    let mut at = 12 + contours * 2 + instructions;
    let mut flags = Vec::with_capacity(point_count);
    while flags.len() < point_count {
        let flag = u8_at(data, at)?;
        at += 1;
        flags.push(flag);
        if flag & REPEAT != 0 {
            let count = u8_at(data, at)?;
            at += 1;
            flags.extend(std::iter::repeat_n(flag, usize::from(count)));
        }
    }
    flags.truncate(point_count);
    let mut read_axis = |short: u8, same: u8| -> Option<Vec<f64>> {
        let mut value = 0_i32;
        let mut values = Vec::with_capacity(point_count);
        for &flag in &flags {
            if flag & short != 0 {
                let delta = i32::from(u8_at(data, at)?);
                at += 1;
                value += if flag & same != 0 { delta } else { -delta };
            } else if flag & same == 0 {
                value += i32::from(i16_at(data, at)?);
                at += 2;
            }
            values.push(f64::from(value));
        }
        Some(values)
    };
    let xs = read_axis(X_SHORT, X_SAME_OR_POSITIVE)?;
    let ys = read_axis(Y_SHORT, Y_SAME_OR_POSITIVE)?;
    let mut first = 0;
    for &end in &ends {
        if end < first || end >= point_count {
            return None;
        }
        let points: Vec<(Point, bool)> = (first..=end)
            .map(|i| (transform.apply(Point::new(xs[i], ys[i])), flags[i] & ON_CURVE != 0))
            .collect();
        quadratic_contour(&points, path);
        first = end + 1;
    }
    Some(())
}

/// TrueType contours: two off-curve points in a row imply an on-curve midpoint.
fn quadratic_contour(points: &[(Point, bool)], path: &mut Path) {
    let count = points.len();
    if count == 0 {
        return;
    }
    let start_index = points.iter().position(|&(_, on)| on);
    let start = match start_index {
        Some(i) => points[i].0,
        None => points[0].0.lerp(points[1 % count].0, 0.5),
    };
    let offset = start_index.unwrap_or(0);
    path.move_to(start);
    let mut control: Option<Point> = None;
    let steps = if start_index.is_some() { count } else { count + 1 };
    for step in 1..=steps {
        let (point, on) = points[(offset + step) % count];
        match (on, control) {
            (true, None) => path.line_to(point),
            (true, Some(c)) => {
                path.quad_to(c, point);
                control = None;
            }
            (false, None) => control = Some(point),
            (false, Some(c)) => {
                let middle = c.lerp(point, 0.5);
                path.quad_to(c, middle);
                control = Some(point);
            }
        }
    }
    if let Some(c) = control {
        path.quad_to(c, start);
    }
    path.close();
}

/// `base` is the cmap's offset in the file, so glyph-array positions are absolute.
fn read_cmap(cmap: &[u8], base: usize) -> (Option<CharMap>, bool) {
    let count = usize::from(u16_at(cmap, 2).unwrap_or(0));
    let mut best: Option<(u8, usize, bool)> = None;
    for i in 0..count {
        let record = 4 + i * 8;
        let (Some(platform), Some(encoding), Some(offset)) =
            (u16_at(cmap, record), u16_at(cmap, record + 2), u32_at(cmap, record + 4))
        else {
            break;
        };
        let rank = match (platform, encoding) {
            (3, 10) | (0, 4) | (0, 6) => 4,
            (3, 1) | (0, 3) | (0, 1) | (0, 0) => 3,
            (3, 0) => 2,
            _ => continue,
        };
        if best.is_none_or(|(r, ..)| rank > r) {
            best = Some((rank, offset as usize, (platform, encoding) == (3, 0)));
        }
    }
    let Some((_, offset, symbol)) = best else { return (None, false) };
    (read_subtable(cmap, offset, base), symbol)
}

fn read_subtable(cmap: &[u8], offset: usize, base: usize) -> Option<CharMap> {
    match u16_at(cmap, offset)? {
        4 => {
            let segment_count = usize::from(u16_at(cmap, offset + 6)? / 2);
            let ends = offset + 14;
            let starts = ends + segment_count * 2 + 2;
            let deltas = starts + segment_count * 2;
            let ranges = deltas + segment_count * 2;
            let segments = (0..segment_count)
                .map(|i| {
                    Some((
                        u16_at(cmap, ends + i * 2)?,
                        u16_at(cmap, starts + i * 2)?,
                        i16_at(cmap, deltas + i * 2)?,
                        base + ranges + i * 2,
                    ))
                })
                .collect::<Option<Vec<_>>>()?;
            Some(CharMap::Segments { segments })
        }
        12 => {
            let groups = u32_at(cmap, offset + 12)? as usize;
            let mut list = Vec::with_capacity(groups.min(cmap.len() / 12));
            for i in 0..groups {
                let at = offset + 16 + i * 12;
                list.push((u32_at(cmap, at)?, u32_at(cmap, at + 4)?, u32_at(cmap, at + 8)?));
            }
            Some(CharMap::Groups(list))
        }
        _ => None,
    }
}

fn read_kern(kern: &[u8]) -> Vec<(u32, i16)> {
    let mut pairs = Vec::new();
    if u16_at(kern, 0) != Some(0) {
        return pairs;
    }
    let tables = u16_at(kern, 2).unwrap_or(0);
    let mut at = 4;
    for _ in 0..tables {
        let (Some(length), Some(coverage)) = (u16_at(kern, at + 2), u16_at(kern, at + 4)) else {
            break;
        };
        // Only horizontal, non-cross-stream format 0 tables carry plain pair kerning.
        if coverage >> 8 == 0 && coverage & 0x0005 == 0x0001 {
            let count = usize::from(u16_at(kern, at + 6).unwrap_or(0));
            for i in 0..count {
                let pair = at + 14 + i * 6;
                if let (Some(key), Some(value)) = (u32_at(kern, pair), i16_at(kern, pair + 4)) {
                    pairs.push((key, value));
                }
            }
        }
        at += usize::from(length).max(6);
    }
    pairs.sort_by_key(|&(key, _)| key);
    pairs
}
