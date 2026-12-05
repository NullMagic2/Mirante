//! Module: mirante_vector::font::cff
//! Purpose: Glyph outlines from Compact Font Format tables (OpenType `CFF `),
//! including CID-keyed fonts with per-glyph private dictionaries.
//! Created: 2026-12-05
//! Architecture: Parses the INDEX and DICT structures once, then runs the
//! Type 2 charstring interpreter per glyph. Hints are skipped, since we
//! rasterize at high resolution with anti-aliasing.

use super::sfnt::{u8_at, u16_at};
use crate::geom::Point;
use crate::path::Path;

const OP_CHARSTRINGS: u16 = 17;
const OP_PRIVATE: u16 = 18;
const OP_SUBRS: u16 = 19;
const OP_FD_ARRAY: u16 = 0x0C24;
const OP_FD_SELECT: u16 = 0x0C25;
/// Subroutine calls nested deeper than this are treated as a broken font.
const MAX_CALL_DEPTH: u32 = 10;
/// Type 2 charstrings allow 48 operands.
const MAX_STACK: usize = 48;

#[derive(Default)]
struct Index {
    ranges: Vec<(usize, usize)>,
}

impl Index {
    /// Reads an INDEX at `at`, returning it and the offset just past it.
    fn parse(data: &[u8], at: usize) -> Option<(Self, usize)> {
        let count = usize::from(u16_at(data, at)?);
        if count == 0 {
            return Some((Self::default(), at + 2));
        }
        let size = usize::from(u8_at(data, at + 2)?);
        if !(1..=4).contains(&size) {
            return None;
        }
        let offset = |i: usize| -> Option<usize> {
            let start = at + 3 + i * size;
            let bytes = data.get(start..start + size)?;
            Some(bytes.iter().fold(0, |v, &b| v << 8 | usize::from(b)))
        };
        let base = at + 3 + (count + 1) * size - 1;
        let mut ranges = Vec::with_capacity(count);
        for i in 0..count {
            let (start, end) = (base + offset(i)?, base + offset(i + 1)?);
            if start > end || end > data.len() {
                return None;
            }
            ranges.push((start, end));
        }
        let end = base + offset(count)?;
        Some((Self { ranges }, end))
    }

    fn get<'a>(&self, data: &'a [u8], index: usize) -> Option<&'a [u8]> {
        let &(start, end) = self.ranges.get(index)?;
        data.get(start..end)
    }

    fn bias(&self) -> i64 {
        match self.ranges.len() {
            0..1240 => 107,
            1240..33900 => 1131,
            _ => 32768,
        }
    }
}

enum FdSelect {
    Single,
    Formats(Vec<u8>),
}

pub(crate) struct Cff {
    data: Vec<u8>,
    char_strings: Index,
    global_subrs: Index,
    /// One local subroutine INDEX per font dictionary (one for non-CID fonts).
    local_subrs: Vec<Index>,
    fd_select: FdSelect,
}

fn dict(data: &[u8]) -> Vec<(u16, Vec<f64>)> {
    let mut entries = Vec::new();
    let mut operands = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let b0 = data[at];
        at += 1;
        match b0 {
            0..=21 => {
                let op = if b0 == 12 {
                    at += 1;
                    0x0C00 | u16::from(data.get(at - 1).copied().unwrap_or(0))
                } else {
                    u16::from(b0)
                };
                entries.push((op, std::mem::take(&mut operands)));
            }
            28 => {
                operands.push(f64::from(u16_at(data, at).unwrap_or(0) as i16));
                at += 2;
            }
            29 => {
                let v = data
                    .get(at..at + 4)
                    .map_or(0, |b| i32::from_be_bytes([b[0], b[1], b[2], b[3]]));
                operands.push(f64::from(v));
                at += 4;
            }
            30 => {
                let (value, used) = real(&data[at..]);
                operands.push(value);
                at += used;
            }
            32..=246 => operands.push(f64::from(b0) - 139.0),
            247..=250 => {
                let b1 = f64::from(data.get(at).copied().unwrap_or(0));
                operands.push((f64::from(b0) - 247.0) * 256.0 + b1 + 108.0);
                at += 1;
            }
            251..=254 => {
                let b1 = f64::from(data.get(at).copied().unwrap_or(0));
                operands.push(-(f64::from(b0) - 251.0) * 256.0 - b1 - 108.0);
                at += 1;
            }
            _ => {}
        }
    }
    entries
}

/// A DICT real number: packed decimal nibbles ending with 0xf.
fn real(data: &[u8]) -> (f64, usize) {
    let mut text = String::new();
    for (i, &byte) in data.iter().enumerate() {
        for nibble in [byte >> 4, byte & 0x0F] {
            match nibble {
                0..=9 => text.push(char::from(b'0' + nibble)),
                0xA => text.push('.'),
                0xB => text.push('E'),
                0xC => text.push_str("E-"),
                0xE => text.push('-'),
                0xF => return (text.parse().unwrap_or(0.0), i + 1),
                _ => {}
            }
        }
    }
    (0.0, data.len())
}

fn operand(entries: &[(u16, Vec<f64>)], op: u16) -> Option<&[f64]> {
    entries.iter().find(|(o, _)| *o == op).map(|(_, v)| v.as_slice())
}

/// The local subroutines named by a Private DICT at `[size, offset]`.
fn private_subrs(data: &[u8], private: &[f64]) -> Index {
    let [size, offset] = *private else { return Index::default() };
    let (size, offset) = (size as usize, offset as usize);
    let Some(bytes) = data.get(offset..offset.saturating_add(size)) else {
        return Index::default();
    };
    operand(&dict(bytes), OP_SUBRS)
        .and_then(|v| v.first())
        .and_then(|&subrs| Index::parse(data, offset + subrs as usize))
        .map(|(index, _)| index)
        .unwrap_or_default()
}

impl Cff {
    pub(crate) fn parse(table: &[u8]) -> Option<Self> {
        let data = table.to_vec();
        let header_size = usize::from(u8_at(&data, 2)?);
        let (_names, after_names) = Index::parse(&data, header_size)?;
        let (top_dicts, after_top) = Index::parse(&data, after_names)?;
        let (_strings, after_strings) = Index::parse(&data, after_top)?;
        let (global_subrs, _) = Index::parse(&data, after_strings)?;
        let top = dict(top_dicts.get(&data, 0)?);
        let char_strings_at = *operand(&top, OP_CHARSTRINGS)?.first()? as usize;
        let (char_strings, _) = Index::parse(&data, char_strings_at)?;

        let (local_subrs, fd_select) = match operand(&top, OP_FD_ARRAY) {
            Some(&[fd_array_at]) => {
                let (fd_array, _) = Index::parse(&data, fd_array_at as usize)?;
                let subrs = (0..fd_array.ranges.len())
                    .map(|i| {
                        let font_dict = dict(fd_array.get(&data, i).unwrap_or_default());
                        operand(&font_dict, OP_PRIVATE)
                            .map_or_else(Index::default, |p| private_subrs(&data, p))
                    })
                    .collect();
                let select_at = *operand(&top, OP_FD_SELECT)?.first()? as usize;
                let glyphs = char_strings.ranges.len();
                (subrs, FdSelect::Formats(read_fd_select(&data, select_at, glyphs)?))
            }
            _ => {
                let subrs = operand(&top, OP_PRIVATE)
                    .map_or_else(Index::default, |p| private_subrs(&data, p));
                (vec![subrs], FdSelect::Single)
            }
        };
        Some(Self { data, char_strings, global_subrs, local_subrs, fd_select })
    }

    pub(crate) fn glyph(&self, glyph: u16, path: &mut Path) {
        let Some(program) = self.char_strings.get(&self.data, usize::from(glyph)) else { return };
        let font_dict = match &self.fd_select {
            FdSelect::Single => 0,
            FdSelect::Formats(select) => {
                usize::from(select.get(usize::from(glyph)).copied().unwrap_or(0))
            }
        };
        let local = self.local_subrs.get(font_dict);
        let mut machine = Machine {
            path,
            stack: Vec::new(),
            x: 0.0,
            y: 0.0,
            stems: 0,
            width_seen: false,
            open: false,
        };
        let _ = machine.run(self, local, program, 0);
        if machine.open {
            machine.path.close();
        }
    }
}

fn read_fd_select(data: &[u8], at: usize, glyphs: usize) -> Option<Vec<u8>> {
    match u8_at(data, at)? {
        0 => Some(data.get(at + 1..at + 1 + glyphs)?.to_vec()),
        3 => {
            let ranges = usize::from(u16_at(data, at + 1)?);
            let mut select = vec![0; glyphs];
            for i in 0..ranges {
                let record = at + 3 + i * 3;
                let first = usize::from(u16_at(data, record)?);
                let font = u8_at(data, record + 2)?;
                let next = usize::from(u16_at(data, record + 3)?);
                for entry in select.iter_mut().take(next.min(glyphs)).skip(first) {
                    *entry = font;
                }
            }
            Some(select)
        }
        _ => None,
    }
}

struct Machine<'p> {
    path: &'p mut Path,
    stack: Vec<f64>,
    x: f64,
    y: f64,
    stems: usize,
    width_seen: bool,
    open: bool,
}

impl Machine<'_> {
    /// Drops the optional advance width that may precede the first operator.
    fn take_width(&mut self, expects_even: bool) {
        if !self.width_seen {
            self.width_seen = true;
            if (self.stack.len() % 2 == 1) == expects_even && !self.stack.is_empty() {
                self.stack.remove(0);
            }
        }
    }

    fn move_to(&mut self, dx: f64, dy: f64) {
        if self.open {
            self.path.close();
        }
        self.x += dx;
        self.y += dy;
        self.path.move_to(Point::new(self.x, self.y));
        self.open = true;
    }

    fn line_to(&mut self, dx: f64, dy: f64) {
        self.x += dx;
        self.y += dy;
        self.path.line_to(Point::new(self.x, self.y));
    }

    fn curve_to(&mut self, d: [f64; 6]) {
        let c1 = Point::new(self.x + d[0], self.y + d[1]);
        let c2 = Point::new(c1.x + d[2], c1.y + d[3]);
        let end = Point::new(c2.x + d[4], c2.y + d[5]);
        self.path.cubic_to(c1, c2, end);
        (self.x, self.y) = (end.x, end.y);
    }

    /// Runs a charstring; returns true once `endchar` is reached.
    fn run(
        &mut self,
        cff: &Cff,
        local: Option<&Index>,
        program: &[u8],
        depth: u32,
    ) -> Result<bool, ()> {
        if depth > MAX_CALL_DEPTH {
            return Err(());
        }
        let mut at = 0;
        while at < program.len() {
            let b0 = program[at];
            at += 1;
            if self.stack.len() > MAX_STACK {
                return Err(());
            }
            match b0 {
                32..=246 => self.stack.push(f64::from(b0) - 139.0),
                247..=250 => {
                    let b1 = f64::from(*program.get(at).ok_or(())?);
                    self.stack.push((f64::from(b0) - 247.0) * 256.0 + b1 + 108.0);
                    at += 1;
                }
                251..=254 => {
                    let b1 = f64::from(*program.get(at).ok_or(())?);
                    self.stack.push(-(f64::from(b0) - 251.0) * 256.0 - b1 - 108.0);
                    at += 1;
                }
                28 => {
                    self.stack.push(f64::from(u16_at(program, at).ok_or(())? as i16));
                    at += 2;
                }
                255 => {
                    let bytes = program.get(at..at + 4).ok_or(())?;
                    let fixed = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                    self.stack.push(f64::from(fixed) / 65536.0);
                    at += 4;
                }
                1 | 3 | 18 | 23 => {
                    self.take_width(true);
                    self.stems += self.stack.len() / 2;
                    self.stack.clear();
                }
                19 | 20 => {
                    self.take_width(true);
                    self.stems += self.stack.len() / 2;
                    self.stack.clear();
                    at += self.stems.div_ceil(8);
                }
                21 => {
                    self.take_width(true);
                    let s = self.args::<2>()?;
                    self.move_to(s[0], s[1]);
                }
                22 => {
                    self.take_width(false);
                    let s = self.args::<1>()?;
                    self.move_to(s[0], 0.0);
                }
                4 => {
                    self.take_width(false);
                    let s = self.args::<1>()?;
                    self.move_to(0.0, s[0]);
                }
                5 => {
                    for pair in std::mem::take(&mut self.stack).chunks_exact(2) {
                        self.line_to(pair[0], pair[1]);
                    }
                }
                6 | 7 => {
                    let mut horizontal = b0 == 6;
                    for &d in &std::mem::take(&mut self.stack) {
                        if horizontal {
                            self.line_to(d, 0.0)
                        } else {
                            self.line_to(0.0, d)
                        }
                        horizontal = !horizontal;
                    }
                }
                8 => {
                    for c in std::mem::take(&mut self.stack).chunks_exact(6) {
                        self.curve_to([c[0], c[1], c[2], c[3], c[4], c[5]]);
                    }
                }
                24 => {
                    let s = std::mem::take(&mut self.stack);
                    let curves = s.len().saturating_sub(2) / 6;
                    for c in s.chunks_exact(6).take(curves) {
                        self.curve_to([c[0], c[1], c[2], c[3], c[4], c[5]]);
                    }
                    if let [.., dx, dy] = s[..] {
                        self.line_to(dx, dy);
                    }
                }
                25 => {
                    let s = std::mem::take(&mut self.stack);
                    let lines = s.len().saturating_sub(6) / 2;
                    for pair in s.chunks_exact(2).take(lines) {
                        self.line_to(pair[0], pair[1]);
                    }
                    if let Some(c) = s.get(lines * 2..lines * 2 + 6) {
                        self.curve_to([c[0], c[1], c[2], c[3], c[4], c[5]]);
                    }
                }
                26 => {
                    let mut s = std::mem::take(&mut self.stack);
                    let dx1 = if s.len() % 4 == 1 { s.remove(0) } else { 0.0 };
                    for (i, c) in s.chunks_exact(4).enumerate() {
                        self.curve_to([
                            if i == 0 { dx1 } else { 0.0 },
                            c[0],
                            c[1],
                            c[2],
                            0.0,
                            c[3],
                        ]);
                    }
                }
                27 => {
                    let mut s = std::mem::take(&mut self.stack);
                    let dy1 = if s.len() % 4 == 1 { s.remove(0) } else { 0.0 };
                    for (i, c) in s.chunks_exact(4).enumerate() {
                        self.curve_to([
                            c[0],
                            if i == 0 { dy1 } else { 0.0 },
                            c[1],
                            c[2],
                            c[3],
                            0.0,
                        ]);
                    }
                }
                30 | 31 => self.alternating_curves(b0 == 31),
                10 | 29 => {
                    let index = self.stack.pop().ok_or(())?;
                    let subrs = if b0 == 10 { local.ok_or(())? } else { &cff.global_subrs };
                    let number = index as i64 + subrs.bias();
                    let program =
                        subrs.get(&cff.data, usize::try_from(number).map_err(|_| ())?).ok_or(())?;
                    if self.run(cff, local, program, depth + 1)? {
                        return Ok(true);
                    }
                }
                11 => return Ok(false),
                14 => {
                    self.take_width(true);
                    self.stack.clear();
                    return Ok(true);
                }
                12 => {
                    let op = *program.get(at).ok_or(())?;
                    at += 1;
                    self.flex(op);
                }
                _ => self.stack.clear(),
            }
        }
        Ok(false)
    }

    fn args<const N: usize>(&mut self) -> Result<[f64; N], ()> {
        let start = self.stack.len().checked_sub(N).ok_or(())?;
        let values: [f64; N] = self.stack[start..].try_into().map_err(|_| ())?;
        self.stack.clear();
        Ok(values)
    }

    /// hvcurveto / vhcurveto: curves whose tangents alternate horizontal and vertical.
    fn alternating_curves(&mut self, mut horizontal: bool) {
        let s = std::mem::take(&mut self.stack);
        let count = s.len() / 4;
        for i in 0..count {
            let c = &s[i * 4..i * 4 + 4];
            let last = if i + 1 == count && s.len() % 4 == 1 { s[s.len() - 1] } else { 0.0 };
            if horizontal {
                self.curve_to([c[0], 0.0, c[1], c[2], last, c[3]]);
            } else {
                self.curve_to([0.0, c[0], c[1], c[2], c[3], last]);
            }
            horizontal = !horizontal;
        }
    }

    fn flex(&mut self, op: u8) {
        let s = std::mem::take(&mut self.stack);
        match (op, s.len()) {
            (35, 13..) => {
                self.curve_to([s[0], s[1], s[2], s[3], s[4], s[5]]);
                self.curve_to([s[6], s[7], s[8], s[9], s[10], s[11]]);
            }
            (34, 7..) => {
                let y = self.y;
                self.curve_to([s[0], 0.0, s[1], s[2], s[3], 0.0]);
                self.curve_to([s[4], 0.0, s[5], y - self.y, s[6], 0.0]);
            }
            (36, 9..) => {
                let y = self.y;
                self.curve_to([s[0], s[1], s[2], s[3], s[4], 0.0]);
                self.curve_to([s[5], 0.0, s[6], s[7], s[8], y - self.y - s[7]]);
            }
            (37, 11..) => {
                let (x, y) = (self.x, self.y);
                let dx: f64 = s[0] + s[2] + s[4] + s[6] + s[8];
                let dy: f64 = s[1] + s[3] + s[5] + s[7] + s[9];
                self.curve_to([s[0], s[1], s[2], s[3], s[4], s[5]]);
                let (last_x, last_y) = if dx.abs() > dy.abs() {
                    (s[10], y - (self.y + s[7] + s[9]))
                } else {
                    (x - (self.x + s[6] + s[8]), s[10])
                };
                self.curve_to([s[6], s[7], s[8], s[9], last_x, last_y]);
            }
            _ => {}
        }
    }
}
