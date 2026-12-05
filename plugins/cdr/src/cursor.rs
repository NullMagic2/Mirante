//! Module: mirante_format_cdr::cursor
//! Purpose: Reads CorelDRAW record fields whose size and units depend on the
//! file version: coordinates, angles and "unsigned" counts.
//! Created: 2026-12-05
//! Architecture: Mirrors libcdr's CommonParser. Reads past the end return
//! None, so record parsers can give up on a damaged record with `?`.

use std::f64::consts::PI;

/// Versions below this store 16-bit coordinates in thousandths of an inch.
const PRECISION_32_VERSION: u32 = 600;
/// 32-bit coordinates are in units of 1/254000 inch (tenths of a micrometre).
const UNITS_PER_INCH: f64 = 254_000.0;

#[derive(Clone)]
pub struct Cursor<'a> {
    data: &'a [u8],
    at: usize,
    pub version: u32,
}

impl<'a> Cursor<'a> {
    pub fn new(data: &'a [u8], version: u32) -> Self {
        Self { data, at: 0, version }
    }

    pub fn position(&self) -> usize {
        self.at
    }

    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.at)
    }

    pub fn seek(&mut self, at: usize) {
        self.at = at;
    }

    pub fn skip(&mut self, count: usize) {
        self.at = self.at.saturating_add(count);
    }

    pub fn back(&mut self, count: usize) {
        self.at = self.at.saturating_sub(count);
    }

    pub fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let slice = self.data.get(self.at..self.at.checked_add(count)?)?;
        self.at += count;
        Some(slice)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.bytes(N)?.try_into().ok()
    }

    pub fn u8(&mut self) -> Option<u8> {
        self.array::<1>().map(|[b]| b)
    }

    pub fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }

    pub fn i16(&mut self) -> Option<i16> {
        self.array().map(i16::from_le_bytes)
    }

    pub fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    pub fn i32(&mut self) -> Option<i32> {
        self.array().map(i32::from_le_bytes)
    }

    pub fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }

    pub fn f64(&mut self) -> Option<f64> {
        self.array().map(f64::from_le_bytes).filter(|v| v.is_finite())
    }

    fn short_precision(&self) -> bool {
        self.version < PRECISION_32_VERSION
    }

    /// A coordinate in inches.
    pub fn coordinate(&mut self) -> Option<f64> {
        if self.short_precision() {
            self.i16().map(|v| f64::from(v) / 1000.0)
        } else {
            self.i32().map(|v| f64::from(v) / UNITS_PER_INCH)
        }
    }

    /// Rectangle sizes and radii: doubles from version 15 on.
    pub fn rect_coordinate(&mut self) -> Option<f64> {
        if self.version < 1500 { self.coordinate() } else { self.f64().map(|v| v / UNITS_PER_INCH) }
    }

    pub fn unsigned(&mut self) -> Option<u32> {
        if self.short_precision() { self.u16().map(u32::from) } else { self.u32() }
    }

    pub fn integer(&mut self) -> Option<i32> {
        if self.short_precision() { self.i16().map(i32::from) } else { self.i32() }
    }

    /// An angle in radians.
    pub fn angle(&mut self) -> Option<f64> {
        if self.short_precision() {
            self.i16().map(|v| PI * f64::from(v) / 1800.0)
        } else {
            self.i32().map(|v| PI * f64::from(v) / 180_000_000.0)
        }
    }

    /// Divides raw translation values the way transforms store them.
    pub fn translation_units(&self) -> f64 {
        if self.version < PRECISION_32_VERSION { 1000.0 } else { UNITS_PER_INCH }
    }
}
