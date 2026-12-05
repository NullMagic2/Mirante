//! Module: mirante_vector::stroke
//! Purpose: Outlines of stroked lines: width, caps, joins, miter limit, dashes.
//! Created: 2026-12-05
//! Architecture: Each segment, join and cap becomes its own small polygon,
//! all wound the same way, so filling them together with the non-zero rule
//! paints their union without any polygon clipping.

use crate::geom::Point;
use crate::path::{Polyline, circle_points};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cap {
    #[default]
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Join {
    #[default]
    Miter,
    Round,
    Bevel,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Stroke {
    pub width: f64,
    pub cap: Cap,
    pub join: Join,
    pub miter_limit: f64,
    pub dashes: Vec<f64>,
    pub dash_offset: f64,
}

impl Default for Stroke {
    fn default() -> Self {
        Self {
            width: 1.0,
            cap: Cap::Butt,
            join: Join::Miter,
            miter_limit: 4.0,
            dashes: Vec::new(),
            dash_offset: 0.0,
        }
    }
}

/// The filled outline of `lines` stroked with `stroke`, in the same coordinates.
pub fn outline(lines: &[Polyline], stroke: &Stroke, tolerance: f64) -> Vec<Polyline> {
    let half = stroke.width / 2.0;
    if half <= 0.0 || !half.is_finite() {
        return Vec::new();
    }
    let dashed;
    let lines = if dash_pattern_is_valid(&stroke.dashes) {
        dashed = dash(lines, &stroke.dashes, stroke.dash_offset);
        &dashed
    } else {
        lines
    };
    let mut pieces = Vec::new();
    for line in lines {
        let mut points = line.points.clone();
        points.dedup_by(|a, b| a.distance(*b) < 1e-9);
        if line.closed && points.len() > 1 && points[0].distance(points[points.len() - 1]) < 1e-9 {
            points.pop();
        }
        if points.len() == 1 {
            dot(&mut pieces, points[0], half, stroke.cap, tolerance);
            continue;
        }
        let closed = line.closed && points.len() > 2;
        let count = points.len();
        let segments = if closed { count } else { count - 1 };
        for i in 0..segments {
            let (a, b) = (points[i], points[(i + 1) % count]);
            let n = normal(a, b) * half;
            push(&mut pieces, vec![a + n, b + n, b - n, a - n]);
        }
        let joins = if closed { 0..count } else { 1..count - 1 };
        for i in joins {
            let previous = points[(i + count - 1) % count];
            join(
                &mut pieces,
                previous,
                points[i],
                points[(i + 1) % count],
                half,
                stroke,
                tolerance,
            );
        }
        if !closed {
            cap(&mut pieces, points[1], points[0], half, stroke.cap, tolerance);
            cap(&mut pieces, points[count - 2], points[count - 1], half, stroke.cap, tolerance);
        }
    }
    pieces
}

fn normal(a: Point, b: Point) -> Point {
    let d = b - a;
    let length = d.x.hypot(d.y);
    Point::new(-d.y / length, d.x / length)
}

/// Adds a polygon, reversed if needed so every piece winds the same way.
fn push(pieces: &mut Vec<Polyline>, mut points: Vec<Point>) {
    let area: f64 = (0..points.len())
        .map(|i| {
            let (p, q) = (points[i], points[(i + 1) % points.len()]);
            p.x * q.y - q.x * p.y
        })
        .sum();
    if area < 0.0 {
        points.reverse();
    }
    if area != 0.0 {
        pieces.push(Polyline { points, closed: true });
    }
}

fn join(
    pieces: &mut Vec<Polyline>,
    previous: Point,
    corner: Point,
    next: Point,
    half: f64,
    stroke: &Stroke,
    tolerance: f64,
) {
    let (n1, n2) = (normal(previous, corner), normal(corner, next));
    let turn = (corner.x - previous.x) * (next.y - corner.y)
        - (corner.y - previous.y) * (next.x - corner.x);
    if turn.abs() < 1e-12 && n1.x * n2.x + n1.y * n2.y > 0.0 {
        return;
    }
    // The outer side of the bend is opposite the turn direction.
    let side = if turn > 0.0 { -1.0 } else { 1.0 };
    let (a, b) = (corner + n1 * (half * side), corner + n2 * (half * side));
    match stroke.join {
        Join::Round => push(pieces, circle_points(corner, half, tolerance)),
        Join::Bevel => push(pieces, vec![corner, a, b]),
        Join::Miter => {
            let cos = (n1.x * n2.x + n1.y * n2.y).clamp(-1.0, 1.0);
            // Miter length over stroke width is 1 / cos(φ/2) = sqrt(2 / (1 + cos φ)),
            // φ being the turn between the two segments' normals.
            let ratio = (2.0 / (1.0 + cos).max(1e-12)).sqrt();
            if ratio <= stroke.miter_limit {
                let bisector =
                    (n1 + n2) * (half * side * ratio / (n1 + n2).distance(Point::default()));
                push(pieces, vec![corner, a, corner + bisector, b]);
            } else {
                push(pieces, vec![corner, a, b]);
            }
        }
    }
}

fn cap(pieces: &mut Vec<Polyline>, from: Point, end: Point, half: f64, kind: Cap, tolerance: f64) {
    let n = normal(from, end) * half;
    let forward = Point::new(n.y, -n.x);
    match kind {
        Cap::Butt => {}
        Cap::Round => push(pieces, circle_points(end, half, tolerance)),
        Cap::Square => push(pieces, vec![end + n, end + n + forward, end - n + forward, end - n]),
    }
}

/// A zero-length subpath: drawn as a dot for round and square caps only.
fn dot(pieces: &mut Vec<Polyline>, at: Point, half: f64, kind: Cap, tolerance: f64) {
    match kind {
        Cap::Butt => {}
        Cap::Round => push(pieces, circle_points(at, half, tolerance)),
        Cap::Square => {
            let corners = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)];
            push(pieces, corners.iter().map(|&(x, y)| at + Point::new(x, y) * half).collect());
        }
    }
}

fn dash_pattern_is_valid(dashes: &[f64]) -> bool {
    !dashes.is_empty()
        && dashes.iter().all(|d| *d >= 0.0 && d.is_finite())
        && dashes.iter().sum::<f64>() > 0.0
}

/// Splits lines into dashes; odd-length patterns repeat twice, as in SVG.
pub fn dash(lines: &[Polyline], dashes: &[f64], offset: f64) -> Vec<Polyline> {
    let pattern: Vec<f64> = if dashes.len() % 2 == 1 { dashes.repeat(2) } else { dashes.to_vec() };
    let period: f64 = pattern.iter().sum();
    let mut out = Vec::new();
    for line in lines {
        let mut points = line.points.clone();
        if line.closed && points.len() > 1 {
            points.push(points[0]);
        }
        let mut index = 0;
        let mut left = pattern[0];
        let mut skip = offset.rem_euclid(period);
        while skip > 0.0 {
            if skip >= left {
                skip -= left;
                index = (index + 1) % pattern.len();
                left = pattern[index];
            } else {
                left -= skip;
                skip = 0.0;
            }
        }
        let mut current: Vec<Point> = Vec::new();
        if index % 2 == 0 {
            current.push(points[0]);
        }
        for pair in points.windows(2) {
            let (mut a, b) = (pair[0], pair[1]);
            let mut remaining = a.distance(b);
            while remaining > 0.0 {
                if left > remaining {
                    left -= remaining;
                    if index % 2 == 0 {
                        current.push(b);
                    }
                    break;
                }
                let split = a.lerp(b, left / remaining);
                remaining -= left;
                if index % 2 == 0 {
                    current.push(split);
                    out.push(Polyline { points: std::mem::take(&mut current), closed: false });
                } else {
                    current = vec![split];
                }
                a = split;
                index = (index + 1) % pattern.len();
                left = pattern[index];
            }
        }
        if index % 2 == 0 && current.len() > 1 {
            out.push(Polyline { points: current, closed: false });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(points: &[(f64, f64)], closed: bool) -> Polyline {
        Polyline { points: points.iter().map(|&(x, y)| Point::new(x, y)).collect(), closed }
    }

    #[test]
    fn dashes_split_a_line() {
        let dashes = dash(&[line(&[(0.0, 0.0), (10.0, 0.0)], false)], &[2.0, 3.0], 0.0);
        assert_eq!(dashes.len(), 2);
        assert_eq!(dashes[1].points, vec![Point::new(5.0, 0.0), Point::new(7.0, 0.0)]);
    }

    #[test]
    fn every_piece_winds_the_same_way() {
        let stroke = Stroke { join: Join::Miter, cap: Cap::Square, ..Stroke::default() };
        let pieces =
            outline(&[line(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)], false)], &stroke, 0.1);
        for piece in pieces {
            let p = &piece.points;
            let area: f64 = (0..p.len())
                .map(|i| p[i].x * p[(i + 1) % p.len()].y - p[(i + 1) % p.len()].x * p[i].y)
                .sum();
            assert!(area > 0.0);
        }
    }

    #[test]
    fn sharp_corners_fall_back_to_bevel() {
        let stroke = Stroke { width: 2.0, miter_limit: 1.5, ..Stroke::default() };
        let pieces = outline(&[line(&[(0.0, 0.0), (10.0, 0.0), (0.0, 1.0)], false)], &stroke, 0.1);
        assert!(pieces.iter().all(|p| p.points.iter().all(|q| q.x < 11.5)));
    }
}
