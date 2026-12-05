//! Module: mirante_format_cdr::shapes
//! Purpose: Object geometry: rectangles, ellipses, curves, paths, polygons
//! and bitmap frames, in the object's own coordinates (inches, y up).
//! Created: 2026-12-05
//! Architecture: Ported from libcdr's CDRParser and CommonParser (MPL-2.0).
//! Point type bits: 0x40 and 0x80 tell move, line, curve end and control
//! point apart; 0x08 closes the subpath.

use crate::cursor::Cursor;
use mirante_vector::{Path, Point, Transform};
use std::f64::consts::{FRAC_PI_2, PI, TAU};

/// libcdr's CDRTransform (v0 v1 x0 v3 v4 y0) as a mirante Transform.
pub fn transform(v: [f64; 6]) -> Transform {
    Transform::new(v[0], v[3], v[1], v[4], v[2], v[5])
}

pub fn points_path(points: &[(f64, f64)], types: &[u8]) -> Path {
    let mut path = Path::new();
    let mut controls: Vec<Point> = Vec::new();
    for (&(x, y), &kind) in points.iter().zip(types) {
        let point = Point::new(x, y);
        let closes = kind & 0x08 != 0;
        match (kind & 0x40 != 0, kind & 0x80 != 0) {
            (false, false) => {
                if closes {
                    path.close();
                }
                controls.clear();
                path.move_to(point);
            }
            (true, false) => {
                controls.clear();
                path.line_to(point);
                if closes {
                    path.close();
                }
            }
            (false, true) => {
                if let [c1, c2, ..] = controls[..] {
                    path.cubic_to(c1, c2, point);
                } else {
                    path.line_to(point);
                }
                if closes {
                    path.close();
                }
                controls.clear();
            }
            (true, true) => controls.push(point),
        }
    }
    path
}

/// Reads `count` coordinate pairs followed by `count` point types.
fn read_points(cursor: &mut Cursor, count: usize) -> Option<Path> {
    let point_size = if cursor.version < 600 { 5 } else { 9 };
    let count = count.min(cursor.remaining() / point_size);
    let points = (0..count)
        .map(|_| Some((cursor.coordinate()?, cursor.coordinate()?)))
        .collect::<Option<Vec<_>>>()?;
    let types = cursor.bytes(count)?.to_vec();
    Some(points_path(&points, &types))
}

pub fn line_and_curve(cursor: &mut Cursor) -> Option<Path> {
    let count = usize::from(cursor.u16()?);
    cursor.skip(2);
    read_points(cursor, count)
}

pub fn path(cursor: &mut Cursor) -> Option<Path> {
    cursor.skip(4);
    let count = usize::from(cursor.u16()?) + usize::from(cursor.u16()?);
    cursor.skip(16);
    read_points(cursor, count)
}

pub fn polygon_points(cursor: &mut Cursor) -> Option<Path> {
    let count = usize::from(cursor.u16()?);
    cursor.skip(2);
    read_points(cursor, count)
}

/// The `0x2af8` argument: how a polygon's base segment is repeated.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PolygonRepeat {
    angles: u32,
    next_point: u32,
    rx: f64,
    ry: f64,
    cx: f64,
    cy: f64,
}

pub fn polygon_repeat(cursor: &mut Cursor) -> Option<PolygonRepeat> {
    if cursor.version < 1300 {
        cursor.skip(4);
    }
    let angles = cursor.u32()?;
    let mut next_point = cursor.u32()?;
    if next_point <= 1 {
        next_point = cursor.u32()?;
    } else {
        cursor.skip(4);
    }
    if cursor.version >= 1300 {
        cursor.skip(4);
    }
    let (rx, ry) = (cursor.f64()?, cursor.f64()?);
    let (cx, cy) = (cursor.coordinate()?, cursor.coordinate()?);
    Some(PolygonRepeat { angles, next_point, rx, ry, cx, cy })
}

impl PolygonRepeat {
    /// Rotates copies of the base segment around the centre (libcdr's CDRPolygon::create).
    pub fn apply(&self, base: &Path) -> Path {
        let mut path = base.clone();
        if self.angles == 0 || self.angles > 4096 {
            return path;
        }
        let step = TAU / f64::from(self.angles);
        let rotation =
            |angle: f64| transform([angle.cos(), angle.sin(), 0.0, -angle.sin(), angle.cos(), 0.0]);
        let jump = rotation(f64::from(self.next_point) * step);
        let mut piece = base.clone();
        if self.next_point != 0 && self.angles % self.next_point != 0 {
            for _ in 1..self.angles {
                piece = piece.transformed(&jump);
                path.extend(&piece);
            }
        } else {
            let shift = rotation(step);
            for i in 0..self.next_point {
                if i > 0 {
                    piece = piece.transformed(&shift);
                    path.extend(&piece);
                }
                for _ in 1..self.angles / self.next_point.max(1) {
                    piece = piece.transformed(&jump);
                    path.extend(&piece);
                }
                path.close();
            }
        }
        path.close();
        path.transformed(&transform([self.rx, 0.0, self.cx, 0.0, self.ry, self.cy]))
    }
}

pub fn rectangle(cursor: &mut Cursor) -> Option<Path> {
    let x0 = cursor.rect_coordinate()?;
    let y0 = cursor.rect_coordinate()?;
    let (mut scale_x, mut scale_y) = (1.0, 1.0);
    let mut corner = 0;
    let (r3, r2, r1, r0);
    if cursor.version < 1500 {
        r3 = cursor.rect_coordinate()?;
        let more = cursor.version >= 900;
        r2 = if more { cursor.rect_coordinate()? } else { r3 };
        r1 = if more { cursor.rect_coordinate()? } else { r3 };
        r0 = if more { cursor.rect_coordinate()? } else { r3 };
    } else {
        scale_x = Some(cursor.f64()?).filter(|&s| s != 0.0).unwrap_or(1.0);
        scale_y = Some(cursor.f64()?).filter(|&s| s != 0.0).unwrap_or(1.0);
        let relative = cursor.u8()? == 0;
        cursor.skip(7);
        let mut radius = |cursor: &mut Cursor, first: bool| -> Option<f64> {
            if !first {
                cursor.skip(16);
            }
            let r = if relative { cursor.f64()? } else { cursor.rect_coordinate()? };
            if first {
                corner = cursor.u8()?;
                cursor.skip(15);
            }
            Some(r)
        };
        let radii = [
            radius(cursor, true)?,
            radius(cursor, false)?,
            radius(cursor, false)?,
            radius(cursor, false)?,
        ];
        // Relative radii are fractions of half the shorter side.
        let factor =
            if relative { (x0 * scale_x / 2.0).abs().min((y0 * scale_y / 2.0).abs()) } else { 1.0 };
        [r3, r2, r1, r0] = radii.map(|r| r * factor);
    }
    let mut path = Path::new();
    let p = Point::new;
    let corner_to = |path: &mut Path, control: Point, alternative: Point, end: Point| match corner {
        0 => path.quad_to(control, end),
        1 => path.quad_to(alternative, end),
        _ => path.line_to(end),
    };
    let (sx, sy) = (scale_x, scale_y);
    path.move_to(if r0 > 0.0 { p(0.0, -r0 / sy) } else { p(0.0, 0.0) });
    if r1 > 0.0 {
        path.line_to(p(0.0, y0 + r1 / sy));
        corner_to(&mut path, p(0.0, y0), p(r1 / sx, y0 + r1 / sy), p(r1 / sx, y0));
    } else {
        path.line_to(p(0.0, y0));
    }
    if r2 > 0.0 {
        path.line_to(p(x0 - r2 / sx, y0));
        corner_to(&mut path, p(x0, y0), p(x0 - r2 / sx, y0 + r2 / sy), p(x0, y0 + r2 / sy));
    } else {
        path.line_to(p(x0, y0));
    }
    if r3 > 0.0 {
        path.line_to(p(x0, -r3 / sy));
        corner_to(&mut path, p(x0, 0.0), p(x0 - r3 / sx, -r3 / sy), p(x0 - r3 / sx, 0.0));
    } else {
        path.line_to(p(x0, 0.0));
    }
    if r0 > 0.0 {
        path.line_to(p(r0 / sx, 0.0));
        corner_to(&mut path, p(0.0, 0.0), p(r0 / sx, -r0 / sy), p(0.0, -r0 / sy));
    } else {
        path.line_to(p(0.0, 0.0));
    }
    path.close();
    Some(path)
}

pub fn ellipse(cursor: &mut Cursor) -> Option<Path> {
    let x = cursor.coordinate()?;
    let y = cursor.coordinate()?;
    let start = cursor.angle()?.rem_euclid(TAU);
    let mut end = cursor.angle()?.rem_euclid(TAU);
    let pie = cursor.unsigned()? != 0;
    let (cx, cy) = (x / 2.0, y / 2.0);
    let (rx, ry) = (cx.abs(), cy.abs());
    let at = |angle: f64| Point::new(cx + rx * angle.cos(), cy - ry * angle.sin());
    let mut path = Path::new();
    if start != end {
        if end < start {
            end += TAU;
        }
        path.move_to(at(start));
        path.arc_to((rx, ry), 0.0, end - start > PI, false, at(end));
        if pie {
            path.line_to(Point::new(cx, cy));
            path.line_to(at(start));
            path.close();
        }
    } else {
        end = start + FRAC_PI_2;
        path.move_to(at(start));
        path.arc_to((rx, ry), 0.0, false, false, at(end));
        path.arc_to((rx, ry), 0.0, true, false, at(start));
        path.close();
    }
    Some(path)
}

/// A placed bitmap: its image record and the corners it spans (x1, x2, y1, y2).
pub struct BitmapFrame {
    pub image: u32,
    pub corners: (f64, f64, f64, f64),
}

pub fn bitmap(cursor: &mut Cursor) -> Option<BitmapFrame> {
    let version = cursor.version;
    if version < 600 {
        let (x1, y1) = (cursor.coordinate()?, cursor.coordinate()?);
        if version < 400 {
            cursor.skip(2);
        }
        cursor.skip(8);
        let image = cursor.unsigned()?;
        return Some(BitmapFrame { image, corners: (x1, 0.0, y1, 0.0) });
    }
    let (x1, y1, x2, y2) =
        (cursor.coordinate()?, cursor.coordinate()?, cursor.coordinate()?, cursor.coordinate()?);
    cursor.skip(32);
    let image = cursor.unsigned()?;
    Some(BitmapFrame { image, corners: (x1, x2, y1, y2) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mirante_vector::Segment;

    #[test]
    fn point_types_build_lines_and_curves() {
        let points = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (2.0, 1.0), (2.0, 0.0)];
        let types = [0x00, 0x40, 0xC0, 0xC0, 0x88];
        let path = points_path(&points, &types);
        assert!(matches!(path.segments()[2], Segment::CubicTo(..)));
        assert_eq!(path.segments().last(), Some(&Segment::Close));
    }
}
