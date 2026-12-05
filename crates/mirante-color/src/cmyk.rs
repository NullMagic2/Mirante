//! Module: mirante_color::cmyk
//! Purpose: CMYK to sRGB through an ICC output profile's A2B0 table, and
//! CIE L*a*b* to sRGB.
//! Created: 2026-12-05
//! Architecture: Supports lut8 (mft1), lut16 (mft2) and lutAToB (mAB) tags:
//! input curves, a multilinear CLUT, then output curves (and, for mAB, the M
//! curves and matrix). The PCS result goes D50 → D65 → sRGB.

use crate::SRGB_PRIMARIES;
use crate::curve::Curve;
use crate::icc::{curve, tag_data, tag_table};
use crate::matrix::{D50, D65, Mat3, apply, inverse, rgb_to_pcs, xy_to_xyz};
use mirante_codec::ByteReader;
use mirante_core::DecodeError;

const INPUTS: usize = 4;
const OUTPUTS: usize = 3;
/// Largest grid accepted per input, bounding the table to a few megabytes.
const MAX_GRID: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    /// lut16 Lab: L in 0..0xFF00, a and b centred on 0x8000.
    Legacy16,
    /// lut8 and v4 Lab: L in 0..1, a and b centred on 128/255.
    Modern,
}

#[derive(Clone, Debug)]
pub struct CmykProfile {
    input: Vec<Curve>,
    grid: [usize; INPUTS],
    /// Output triples, first input varying slowest.
    clut: Vec<[f32; OUTPUTS]>,
    middle: Option<(Vec<Curve>, [f64; 12])>,
    output: Vec<Curve>,
    lab: bool,
    encoding: Encoding,
    to_srgb: Mat3,
}

fn bad(reason: &str) -> DecodeError {
    DecodeError::unsupported(format!("CMYK profile: {reason}"))
}

impl CmykProfile {
    pub fn parse(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut header = ByteReader::new(bytes, mirante_codec::Endian::Big);
        header.skip(16)?;
        if header.bytes(4)? != b"CMYK" {
            return Err(bad("not a CMYK profile"));
        }
        let lab = match header.bytes(4)? {
            b"Lab " => true,
            b"XYZ " => false,
            _ => return Err(bad("unknown connection space")),
        };
        let tags = tag_table(bytes)?;
        let tag =
            tags.iter().find(|t| &t.signature == b"A2B0").ok_or_else(|| bad("no A2B0 table"))?;
        let to_srgb =
            inverse(&rgb_to_pcs(SRGB_PRIMARIES, D65)).expect("sRGB primaries are independent");
        let mut reader = tag_data(bytes, tag)?;
        let data = reader.data();
        let mut profile = match reader.bytes(4)? {
            b"mft1" => lut(&mut reader, false)?,
            b"mft2" => lut(&mut reader, true)?,
            b"mAB " => lut_a_to_b(data)?,
            _ => return Err(bad("unsupported A2B0 type")),
        };
        profile.lab = lab;
        profile.to_srgb = to_srgb;
        Ok(profile)
    }

    /// Ink amounts in 0..1 to sRGB-encoded 0..1.
    pub fn to_srgb(&self, cmyk: [f32; 4]) -> [f32; 3] {
        let input: [f32; INPUTS] = std::array::from_fn(|i| {
            self.input[i].evaluate(cmyk[i].clamp(0.0, 1.0)).clamp(0.0, 1.0)
        });
        let mut values = self.interpolate(input);
        if let Some((curves, matrix)) = &self.middle {
            let curved: [f64; 3] =
                std::array::from_fn(|i| f64::from(curves[i].evaluate(values[i])));
            values = std::array::from_fn(|row| {
                let m = &matrix[row * 3..row * 3 + 3];
                (m[0] * curved[0] + m[1] * curved[1] + m[2] * curved[2] + matrix[9 + row]) as f32
            });
        }
        let out: [f32; OUTPUTS] =
            std::array::from_fn(|i| self.output[i].evaluate(values[i].clamp(0.0, 1.0)));
        let pcs = if self.lab {
            let (l, a, b) = match self.encoding {
                Encoding::Legacy16 => (
                    out[0] * 65535.0 / 65280.0 * 100.0,
                    out[1] * 65535.0 / 256.0 - 128.0,
                    out[2] * 65535.0 / 256.0 - 128.0,
                ),
                Encoding::Modern => {
                    (out[0] * 100.0, out[1] * 255.0 - 128.0, out[2] * 255.0 - 128.0)
                }
            };
            lab_to_xyz(f64::from(l), f64::from(a), f64::from(b))
        } else {
            out.map(|v| f64::from(v) * 65535.0 / 32768.0)
        };
        encode(apply(&self.to_srgb, pcs))
    }

    fn interpolate(&self, input: [f32; INPUTS]) -> [f32; OUTPUTS] {
        let mut base = [0_usize; INPUTS];
        let mut fraction = [0.0_f32; INPUTS];
        for i in 0..INPUTS {
            let position = input[i] * (self.grid[i] - 1) as f32;
            base[i] = (position.floor() as usize).min(self.grid[i].saturating_sub(2));
            fraction[i] = position - base[i] as f32;
        }
        let mut result = [0.0; OUTPUTS];
        for corner in 0..1 << INPUTS {
            let mut weight = 1.0;
            let mut index = 0;
            for i in 0..INPUTS {
                let high = corner >> (INPUTS - 1 - i) & 1;
                weight *= if high == 1 { fraction[i] } else { 1.0 - fraction[i] };
                index = index * self.grid[i] + (base[i] + high).min(self.grid[i] - 1);
            }
            if weight > 0.0 {
                let entry = self.clut[index];
                (0..OUTPUTS).for_each(|o| result[o] += entry[o] * weight);
            }
        }
        result
    }
}

/// lut8Type and lut16Type: matrix, input tables, CLUT and output tables.
fn lut(reader: &mut ByteReader, wide: bool) -> Result<CmykProfile, DecodeError> {
    reader.skip(4)?;
    let (inputs, outputs, points) =
        (usize::from(reader.u8()?), usize::from(reader.u8()?), usize::from(reader.u8()?));
    reader.skip(1 + 36)?;
    if inputs != INPUTS || outputs != OUTPUTS || !(2..=MAX_GRID).contains(&points) {
        return Err(bad("unexpected table shape"));
    }
    let (input_entries, output_entries) =
        if wide { (usize::from(reader.u16()?), usize::from(reader.u16()?)) } else { (256, 256) };
    let sample = |reader: &mut ByteReader| -> Result<f32, DecodeError> {
        Ok(if wide { f32::from(reader.u16()?) / 65535.0 } else { f32::from(reader.u8()?) / 255.0 })
    };
    let table = |reader: &mut ByteReader, entries: usize| -> Result<Curve, DecodeError> {
        Ok(Curve::Table((0..entries).map(|_| sample(reader)).collect::<Result<_, _>>()?))
    };
    let input = (0..INPUTS).map(|_| table(reader, input_entries)).collect::<Result<Vec<_>, _>>()?;
    let count = points.pow(INPUTS as u32);
    let clut = (0..count)
        .map(|_| Ok([sample(reader)?, sample(reader)?, sample(reader)?]))
        .collect::<Result<Vec<_>, DecodeError>>()?;
    let output =
        (0..OUTPUTS).map(|_| table(reader, output_entries)).collect::<Result<Vec<_>, _>>()?;
    Ok(CmykProfile {
        input,
        grid: [points; INPUTS],
        clut,
        middle: None,
        output,
        lab: true,
        encoding: if wide { Encoding::Legacy16 } else { Encoding::Modern },
        to_srgb: [[0.0; 3]; 3],
    })
}

/// lutAToBType: A curves, CLUT, M curves, matrix and B curves, found by offset.
fn lut_a_to_b(data: &[u8]) -> Result<CmykProfile, DecodeError> {
    let mut reader = ByteReader::new(data, mirante_codec::Endian::Big);
    reader.skip(8)?;
    let (inputs, outputs) = (usize::from(reader.u8()?), usize::from(reader.u8()?));
    reader.skip(2)?;
    if inputs != INPUTS || outputs != OUTPUTS {
        return Err(bad("unexpected table shape"));
    }
    let [b_curves, matrix, m_curves, clut_at, a_curves] =
        [reader.u32()?, reader.u32()?, reader.u32()?, reader.u32()?, reader.u32()?]
            .map(|v| v as usize);
    let curves = |at: usize, count: usize| -> Result<Vec<Curve>, DecodeError> {
        if at == 0 {
            return Ok(vec![Curve::Linear; count]);
        }
        let mut position = at;
        (0..count)
            .map(|_| {
                let length = curve_length(data, position)?;
                let tag = ByteReader::new(
                    data.get(position..position + length).ok_or_else(|| bad("truncated curve"))?,
                    mirante_codec::Endian::Big,
                );
                position += length.next_multiple_of(4);
                curve(tag)
            })
            .collect()
    };
    let input = curves(a_curves, INPUTS)?;
    let output = curves(b_curves, OUTPUTS)?;
    if clut_at == 0 {
        return Err(bad("no colour table"));
    }
    let mut clut_reader = ByteReader::new(data, mirante_codec::Endian::Big).at(clut_at)?;
    let grid_bytes = clut_reader.bytes(16)?;
    let grid: [usize; INPUTS] = std::array::from_fn(|i| usize::from(grid_bytes[i]));
    if grid.iter().any(|g| !(2..=MAX_GRID).contains(g)) {
        return Err(bad("unexpected grid size"));
    }
    let precision = clut_reader.u8()?;
    clut_reader.skip(3)?;
    let count: usize = grid.iter().product();
    let sample = |r: &mut ByteReader| -> Result<f32, DecodeError> {
        Ok(if precision == 2 { f32::from(r.u16()?) / 65535.0 } else { f32::from(r.u8()?) / 255.0 })
    };
    let clut = (0..count)
        .map(|_| {
            Ok([sample(&mut clut_reader)?, sample(&mut clut_reader)?, sample(&mut clut_reader)?])
        })
        .collect::<Result<Vec<_>, DecodeError>>()?;
    let middle = if m_curves != 0 && matrix != 0 {
        let mut m = ByteReader::new(data, mirante_codec::Endian::Big).at(matrix)?;
        let mut values = [0.0; 12];
        for v in &mut values {
            *v = f64::from(m.i32()?) / 65536.0;
        }
        Some((curves(m_curves, OUTPUTS)?, values))
    } else {
        None
    };
    Ok(CmykProfile {
        input,
        grid,
        clut,
        middle,
        output,
        lab: true,
        encoding: Encoding::Modern,
        to_srgb: [[0.0; 3]; 3],
    })
}

/// Bytes taken by a curv or para element starting at `at`.
fn curve_length(data: &[u8], at: usize) -> Result<usize, DecodeError> {
    let mut reader = ByteReader::new(data, mirante_codec::Endian::Big).at(at)?;
    let kind = reader.bytes(4)?;
    reader.skip(4)?;
    match kind {
        b"curv" => Ok(12 + reader.u32()? as usize * 2),
        b"para" => {
            let parameters = match reader.u16()? {
                0 => 1,
                1 => 3,
                2 => 4,
                3 => 5,
                _ => 7,
            };
            Ok(12 + parameters * 4)
        }
        _ => Err(bad("unknown curve element")),
    }
}

fn lab_to_xyz(l: f64, a: f64, b: f64) -> [f64; 3] {
    let white = xy_to_xyz(D50);
    let fy = (l + 16.0) / 116.0;
    let inverse = |t: f64| {
        if t > 6.0 / 29.0 { t.powi(3) } else { 3.0 * (6.0f64 / 29.0).powi(2) * (t - 4.0 / 29.0) }
    };
    [white[0] * inverse(fy + a / 500.0), white[1] * inverse(fy), white[2] * inverse(fy - b / 200.0)]
}

fn encode(linear: [f64; 3]) -> [f32; 3] {
    linear.map(|v| {
        let v = v.clamp(0.0, 1.0);
        (if v <= 0.003_130_8 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }) as f32
    })
}

/// CIE L*a*b* (D50) to sRGB-encoded 0..1, clipped to the gamut.
pub fn lab_to_srgb(l: f64, a: f64, b: f64) -> [f32; 3] {
    let to_srgb =
        inverse(&rgb_to_pcs(SRGB_PRIMARIES, D65)).expect("sRGB primaries are independent");
    encode(apply(&to_srgb, lab_to_xyz(l, a, b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lab_white_is_white() {
        let white = lab_to_srgb(100.0, 0.0, 0.0);
        assert!(white.iter().all(|v| (v - 1.0).abs() < 0.01));
        let black = lab_to_srgb(0.0, 0.0, 0.0);
        assert!(black.iter().all(|v| v.abs() < 0.01));
    }
}
