//! Module: mirante_vector::path
//! Purpose: Outlines made of lines and Bézier curves, the basic shapes, and
//! flattening into polylines for the rasterizer.
//! Created: 2026-12-05
//! Architecture: Arcs are stored as cubics, so every consumer only knows four
//! segment kinds. Flattening uses Wang's bound for the subdivision count.

use crate::geom::{Point, Rect, Transform};
use std::f64::consts::{FRAC_PI_2, PI, TAU};

/// Upper bound on line segments per curve, against absurd coordinates.
const MAX_CURVE_STEPS: usize = 4096;
/// Cubic handle length that approximates a quarter circle.
const KAPPA: f64 = 0.552_284_749_830_793_4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Segment {
    MoveTo(Point),
    LineTo(Point),
    QuadTo(Point, Point),
    CubicTo(Point, Point, Point),
    Close,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Path {
    segments: Vec<Segment>,
    start: Point,
    current: Point,
}

/// A flattened subpath in the coordinates of the path it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct Polyline {
    pub points: Vec<Point>,
    pub closed: bool,
}

impl Path {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    pub fn is_empty(&self) -> bool {
        self.segments.iter().all(|s| matches!(s, Segment::MoveTo(_) | Segment::Close))
    }

    /// The point the next segment starts from.
    pub fn current(&self) -> Point {
        self.current
    }

    pub fn move_to(&mut self, point: Point) {
        self.segments.push(Segment::MoveTo(point));
        self.start = point;
        self.current = point;
    }

    fn ensure_started(&mut self) {
        if self.segments.is_empty() || matches!(self.segments.last(), Some(Segment::Close)) {
            self.segments.push(Segment::MoveTo(self.current));
            self.start = self.current;
        }
    }

    pub fn line_to(&mut self, point: Point) {
        self.ensure_started();
        self.segments.push(Segment::LineTo(point));
        self.current = point;
    }

    pub fn quad_to(&mut self, control: Point, point: Point) {
        self.ensure_started();
        self.segments.push(Segment::QuadTo(control, point));
        self.current = point;
    }

    pub fn cubic_to(&mut self, control1: Point, control2: Point, point: Point) {
        self.ensure_started();
        self.segments.push(Segment::CubicTo(control1, control2, point));
        self.current = point;
    }

    pub fn close(&mut self) {
        if !self.segments.is_empty() && !matches!(self.segments.last(), Some(Segment::Close)) {
            self.segments.push(Segment::Close);
        }
        self.current = self.start;
    }

    pub fn extend(&mut self, other: &Self) {
        for &segment in &other.segments {
            match segment {
                Segment::MoveTo(p) => self.move_to(p),
                Segment::LineTo(p) => self.line_to(p),
                Segment::QuadTo(c, p) => self.quad_to(c, p),
                Segment::CubicTo(c1, c2, p) => self.cubic_to(c1, c2, p),
                Segment::Close => self.close(),
            }
        }
    }

    /// SVG's elliptical arc from the current point (the `A` path command).
    pub fn arc_to(
        &mut self,
        radii: (f64, f64),
        rotation_degrees: f64,
        large_arc: bool,
        sweep: bool,
        end: Point,
    ) {
        let start = self.current;
        let (mut rx, mut ry) = (radii.0.abs(), radii.1.abs());
        if start == end {
            return;
        }
        if rx == 0.0 || ry == 0.0 {
            return self.line_to(end);
        }
        let (sin, cos) = rotation_degrees.to_radians().sin_cos();
        // Endpoint to centre parameterisation, SVG 1.1 appendix F.6.5.
        let (dx, dy) = ((start.x - end.x) / 2.0, (start.y - end.y) / 2.0);
        let (x1, y1) = (cos * dx + sin * dy, -sin * dx + cos * dy);
        let lambda = (x1 * x1) / (rx * rx) + (y1 * y1) / (ry * ry);
        if lambda > 1.0 {
            rx *= lambda.sqrt();
            ry *= lambda.sqrt();
        }
        let numerator = rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1;
        let denominator = rx * rx * y1 * y1 + ry * ry * x1 * x1;
        let mut root = (numerator / denominator).max(0.0).sqrt();
        if large_arc == sweep {
            root = -root;
        }
        let (cx1, cy1) = (root * rx * y1 / ry, -root * ry * x1 / rx);
        let centre = Point::new(
            cos * cx1 - sin * cy1 + (start.x + end.x) / 2.0,
            sin * cx1 + cos * cy1 + (start.y + end.y) / 2.0,
        );
        let angle = |ux: f64, uy: f64| uy.atan2(ux);
        let theta1 = angle((x1 - cx1) / rx, (y1 - cy1) / ry);
        let mut delta = angle((-x1 - cx1) / rx, (-y1 - cy1) / ry) - theta1;
        if sweep && delta < 0.0 {
            delta += TAU;
        } else if !sweep && delta > 0.0 {
            delta -= TAU;
        }
        let ellipse = Transform::new(rx * cos, rx * sin, -ry * sin, ry * cos, centre.x, centre.y);
        self.unit_arc(&ellipse, theta1, delta);
        self.current = end;
    }

    /// Appends cubics for an arc of the unit circle mapped through `ellipse`.
    fn unit_arc(&mut self, ellipse: &Transform, start_angle: f64, sweep: f64) {
        let pieces = (sweep.abs() / FRAC_PI_2).ceil().max(1.0) as usize;
        let step = sweep / pieces as f64;
        let handle = 4.0 / 3.0 * (step / 4.0).tan();
        let mut angle = start_angle;
        for _ in 0..pieces {
            let (s0, c0) = angle.sin_cos();
            let (s1, c1) = (angle + step).sin_cos();
            let p1 = Point::new(c0 - handle * s0, s0 + handle * c0);
            let p2 = Point::new(c1 + handle * s1, s1 - handle * c1);
            let p3 = Point::new(c1, s1);
            self.cubic_to(ellipse.apply(p1), ellipse.apply(p2), ellipse.apply(p3));
            angle += step;
        }
    }

    pub fn rect(rect: Rect) -> Self {
        let mut path = Self::new();
        path.move_to(Point::new(rect.x0, rect.y0));
        path.line_to(Point::new(rect.x1, rect.y0));
        path.line_to(Point::new(rect.x1, rect.y1));
        path.line_to(Point::new(rect.x0, rect.y1));
        path.close();
        path
    }

    /// A rectangle with elliptical corners, clamped as SVG requires.
    pub fn rounded_rect(rect: Rect, rx: f64, ry: f64) -> Self {
        let rx = rx.min(rect.width() / 2.0).max(0.0);
        let ry = ry.min(rect.height() / 2.0).max(0.0);
        if rx == 0.0 || ry == 0.0 {
            return Self::rect(rect);
        }
        let (kx, ky) = (rx * (1.0 - KAPPA), ry * (1.0 - KAPPA));
        let Rect { x0, y0, x1, y1 } = rect;
        let mut path = Self::new();
        path.move_to(Point::new(x0 + rx, y0));
        path.line_to(Point::new(x1 - rx, y0));
        path.cubic_to(Point::new(x1 - kx, y0), Point::new(x1, y0 + ky), Point::new(x1, y0 + ry));
        path.line_to(Point::new(x1, y1 - ry));
        path.cubic_to(Point::new(x1, y1 - ky), Point::new(x1 - kx, y1), Point::new(x1 - rx, y1));
        path.line_to(Point::new(x0 + rx, y1));
        path.cubic_to(Point::new(x0 + kx, y1), Point::new(x0, y1 - ky), Point::new(x0, y1 - ry));
        path.line_to(Point::new(x0, y0 + ry));
        path.cubic_to(Point::new(x0, y0 + ky), Point::new(x0 + kx, y0), Point::new(x0 + rx, y0));
        path.close();
        path
    }

    pub fn ellipse(centre: Point, rx: f64, ry: f64) -> Self {
        let mut path = Self::new();
        if rx <= 0.0 || ry <= 0.0 {
            return path;
        }
        let ellipse = Transform::new(rx, 0.0, 0.0, ry, centre.x, centre.y);
        path.move_to(Point::new(centre.x + rx, centre.y));
        path.unit_arc(&ellipse, 0.0, TAU);
        path.close();
        path
    }

    /// An elliptical arc from `start` to `end` radians, optionally closed as a pie.
    pub fn elliptical_arc(
        centre: Point,
        rx: f64,
        ry: f64,
        start: f64,
        end: f64,
        pie: bool,
    ) -> Self {
        let mut path = Self::new();
        let ellipse = Transform::new(rx, 0.0, 0.0, ry, centre.x, centre.y);
        let mut sweep = end - start;
        if sweep <= 0.0 {
            sweep += TAU;
        }
        if pie {
            path.move_to(centre);
            path.line_to(ellipse.apply(Point::new(start.cos(), start.sin())));
        } else {
            path.move_to(ellipse.apply(Point::new(start.cos(), start.sin())));
        }
        path.unit_arc(&ellipse, start, sweep.min(TAU));
        if pie {
            path.close();
        }
        path
    }

    pub fn transformed(&self, transform: &Transform) -> Self {
        let t = |p: Point| transform.apply(p);
        let segments = self
            .segments
            .iter()
            .map(|segment| match *segment {
                Segment::MoveTo(p) => Segment::MoveTo(t(p)),
                Segment::LineTo(p) => Segment::LineTo(t(p)),
                Segment::QuadTo(c, p) => Segment::QuadTo(t(c), t(p)),
                Segment::CubicTo(c1, c2, p) => Segment::CubicTo(t(c1), t(c2), t(p)),
                Segment::Close => Segment::Close,
            })
            .collect();
        Self { segments, start: t(self.start), current: t(self.current) }
    }

    /// The box around every point, including control points.
    pub fn control_bounds(&self) -> Rect {
        let mut bounds = Rect::EMPTY;
        for segment in &self.segments {
            match *segment {
                Segment::MoveTo(p) | Segment::LineTo(p) => bounds.include(p),
                Segment::QuadTo(c, p) => [c, p].into_iter().for_each(|p| bounds.include(p)),
                Segment::CubicTo(c1, c2, p) => {
                    [c1, c2, p].into_iter().for_each(|p| bounds.include(p))
                }
                Segment::Close => {}
            }
        }
        bounds
    }

    /// The exact box around the drawn outline, as SVG's objectBoundingBox needs.
    pub fn bounds(&self) -> Rect {
        let mut bounds = Rect::EMPTY;
        let size = self.control_bounds();
        let tolerance = ((size.width() + size.height()) * 1e-4).max(1e-9);
        for polyline in self.flatten(tolerance) {
            polyline.points.iter().for_each(|&p| bounds.include(p));
        }
        bounds
    }

    /// Replaces curves by line segments no further than `tolerance` from them.
    pub fn flatten(&self, tolerance: f64) -> Vec<Polyline> {
        let tolerance = tolerance.max(1e-6);
        let mut lines = Vec::new();
        let mut points: Vec<Point> = Vec::new();
        let mut finish = |points: &mut Vec<Point>, closed: bool| {
            if !points.is_empty() {
                lines.push(Polyline { points: std::mem::take(points), closed });
            }
        };
        let mut current = Point::default();
        for segment in &self.segments {
            match *segment {
                Segment::MoveTo(p) => {
                    finish(&mut points, false);
                    points.push(p);
                    current = p;
                }
                Segment::LineTo(p) => {
                    points.push(p);
                    current = p;
                }
                Segment::QuadTo(c, p) => {
                    let spread = (current - c * 2.0 + p).distance(Point::default());
                    let steps = steps_for(spread / 4.0, tolerance);
                    for i in 1..=steps {
                        let t = i as f64 / steps as f64;
                        points.push(current.lerp(c, t).lerp(c.lerp(p, t), t));
                    }
                    current = p;
                }
                Segment::CubicTo(c1, c2, p) => {
                    let d1 = (current - c1 * 2.0 + c2).distance(Point::default());
                    let d2 = (c1 - c2 * 2.0 + p).distance(Point::default());
                    let steps = steps_for(0.75 * d1.max(d2), tolerance);
                    for i in 1..=steps {
                        points.push(cubic_point(current, c1, c2, p, i as f64 / steps as f64));
                    }
                    current = p;
                }
                Segment::Close => {
                    let start = points.first().copied();
                    finish(&mut points, true);
                    if let Some(start) = start {
                        current = start;
                    }
                }
            }
        }
        finish(&mut points, false);
        lines
    }
}

fn steps_for(spread: f64, tolerance: f64) -> usize {
    let steps = (spread / tolerance).sqrt().ceil();
    if steps.is_finite() { (steps as usize).clamp(1, MAX_CURVE_STEPS) } else { 1 }
}

fn cubic_point(p0: Point, p1: Point, p2: Point, p3: Point, t: f64) -> Point {
    let u = 1.0 - t;
    p0 * (u * u * u) + p1 * (3.0 * u * u * t) + p2 * (3.0 * u * t * t) + p3 * (t * t * t)
}

/// Polygon approximation of a circle, as stroke joins and caps need.
pub fn circle_points(centre: Point, radius: f64, tolerance: f64) -> Vec<Point> {
    let ratio = (1.0 - tolerance / radius.max(1e-9)).clamp(-1.0, 1.0);
    let steps = (PI / ratio.acos().max(1e-3)).ceil().clamp(8.0, 256.0) as usize;
    (0..steps)
        .map(|i| {
            let (sin, cos) = (i as f64 / steps as f64 * TAU).sin_cos();
            Point::new(centre.x + radius * cos, centre.y + radius * sin)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flattened_circle_stays_within_tolerance() {
        let circle = Path::ellipse(Point::new(0.0, 0.0), 100.0, 100.0);
        for line in circle.flatten(0.1) {
            assert!(line.closed);
            for p in line.points {
                assert!((p.distance(Point::default()) - 100.0).abs() < 0.2);
            }
        }
    }

    #[test]
    fn arc_reaches_its_endpoint() {
        let mut path = Path::new();
        path.move_to(Point::new(0.0, 0.0));
        path.arc_to((5.0, 5.0), 0.0, false, true, Point::new(10.0, 0.0));
        let last = *path.flatten(0.01)[0].points.last().unwrap();
        assert!(last.distance(Point::new(10.0, 0.0)) < 1e-9);
        // A clockwise half circle in y-down coordinates bulges upwards.
        assert!(path.bounds().y0 < -4.9);
    }

    #[test]
    fn bounds_ignore_control_points() {
        let mut path = Path::new();
        path.move_to(Point::new(0.0, 0.0));
        path.cubic_to(Point::new(0.0, 10.0), Point::new(10.0, 10.0), Point::new(10.0, 0.0));
        assert!((path.bounds().y1 - 7.5).abs() < 0.05);
    }
}
