//! Module: mirante_vector::paint
//! Purpose: What fills a shape: a colour, a linear or radial gradient, or a
//! tiled or single bitmap.
//! Created: 2026-12-05
//! Architecture: `Paint::shader` precomputes the inverse transform and a
//! gradient colour table once; the shader then colours whole spans of device
//! pixels, premultiplied, in sRGB-encoded values as SVG and Cairo blend them.

use crate::geom::{Point, Transform};
use std::sync::Arc;

/// Entries in a gradient's colour table.
const GRADIENT_STEPS: usize = 1024;

/// A straight (not premultiplied) sRGB colour with alpha, components in 0..=1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const BLACK: Self = Self::new(0.0, 0.0, 0.0, 1.0);
    pub const WHITE: Self = Self::new(1.0, 1.0, 1.0, 1.0);
    pub const TRANSPARENT: Self = Self::new(0.0, 0.0, 0.0, 0.0);

    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    pub fn rgb8(r: u8, g: u8, b: u8) -> Self {
        Self::new(f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0, 1.0)
    }

    pub fn with_alpha(self, alpha: f32) -> Self {
        Self { a: self.a * alpha, ..self }
    }

    pub fn premultiplied(&self) -> [f32; 4] {
        [self.r * self.a, self.g * self.a, self.b * self.a, self.a]
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Spread {
    #[default]
    Pad,
    Reflect,
    Repeat,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stop {
    pub offset: f32,
    pub color: Color,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GradientShape {
    Linear {
        start: Point,
        end: Point,
    },
    /// Two circles: colour 0 on the focus circle, colour 1 on the outer one.
    Radial {
        centre: Point,
        radius: f64,
        focus: Point,
        focus_radius: f64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Gradient {
    pub shape: GradientShape,
    pub stops: Vec<Stop>,
    pub spread: Spread,
    /// From gradient coordinates to device pixels.
    pub transform: Transform,
}

/// Premultiplied pixels, as a `Canvas` holds them.
#[derive(Clone, Debug, PartialEq)]
pub struct Bitmap {
    pub width: usize,
    pub height: usize,
    pub pixels: Arc<Vec<[f32; 4]>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pattern {
    pub bitmap: Bitmap,
    /// From bitmap pixel coordinates to device pixels.
    pub transform: Transform,
    pub repeat: bool,
    pub smooth: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Paint {
    Solid(Color),
    Gradient(Gradient),
    Pattern(Pattern),
}

pub(crate) enum Shader<'a> {
    Solid([f32; 4]),
    Gradient { table: Vec<[f32; 4]>, inverse: Transform, shape: GradientShape, spread: Spread },
    Pattern { pattern: &'a Pattern, inverse: Transform },
}

impl Paint {
    /// Prepares the paint for colouring pixels; None when it paints nothing.
    pub(crate) fn shader(&self) -> Option<Shader<'_>> {
        match self {
            Self::Solid(color) => Some(Shader::Solid(color.premultiplied())),
            Self::Gradient(gradient) => gradient_shader(gradient),
            Self::Pattern(pattern) => {
                let inverse = pattern.transform.invert()?;
                (pattern.bitmap.width > 0 && pattern.bitmap.height > 0)
                    .then_some(Shader::Pattern { pattern, inverse })
            }
        }
    }
}

fn gradient_shader(gradient: &Gradient) -> Option<Shader<'_>> {
    let last = gradient.stops.last()?;
    let degenerate = match gradient.shape {
        GradientShape::Linear { start, end } => start == end,
        GradientShape::Radial { radius, .. } => radius <= 0.0,
    };
    // SVG paints a single-stop or zero-size gradient with its last colour.
    if gradient.stops.len() == 1 || degenerate {
        return Some(Shader::Solid(last.color.premultiplied()));
    }
    let inverse = gradient.transform.invert()?;
    let mut shape = gradient.shape;
    if let GradientShape::Radial { centre, radius, focus, .. } = &mut shape {
        // SVG 1.1 moves a focus lying outside the circle onto its edge.
        let offset = *focus - *centre;
        let distance = offset.distance(Point::default());
        let limit = *radius * 0.999;
        if distance > limit {
            *focus = *centre + offset * (limit / distance);
        }
    }
    Some(Shader::Gradient {
        table: colour_table(&gradient.stops),
        inverse,
        shape,
        spread: gradient.spread,
    })
}

/// Samples the stops at even steps. Colours are interpolated before alpha is
/// applied, as SVG 1.1 and Cairo do, so fading to transparent black darkens.
fn colour_table(stops: &[Stop]) -> Vec<[f32; 4]> {
    let mut table = Vec::with_capacity(GRADIENT_STEPS);
    let mut index = 0;
    for step in 0..GRADIENT_STEPS {
        let t = step as f32 / (GRADIENT_STEPS - 1) as f32;
        while index + 1 < stops.len() && stops[index + 1].offset < t {
            index += 1;
        }
        let a = &stops[index];
        let b = &stops[(index + 1).min(stops.len() - 1)];
        let color = if t <= a.offset || b.offset <= a.offset {
            if t <= a.offset { a.color } else { b.color }
        } else if t >= b.offset {
            b.color
        } else {
            let f = (t - a.offset) / (b.offset - a.offset);
            let mix = |x: f32, y: f32| x + (y - x) * f;
            Color::new(
                mix(a.color.r, b.color.r),
                mix(a.color.g, b.color.g),
                mix(a.color.b, b.color.b),
                mix(a.color.a, b.color.a),
            )
        };
        table.push(color.premultiplied());
    }
    table
}

fn spread(t: f64, spread: Spread) -> f64 {
    match spread {
        Spread::Pad => t.clamp(0.0, 1.0),
        Spread::Repeat => t - t.floor(),
        Spread::Reflect => {
            let m = t.rem_euclid(2.0);
            if m > 1.0 { 2.0 - m } else { m }
        }
    }
}

/// The gradient parameter at a point, or None where a radial gradient is undefined.
fn gradient_t(shape: &GradientShape, p: Point) -> Option<f64> {
    match *shape {
        GradientShape::Linear { start, end } => {
            let d = end - start;
            Some(((p.x - start.x) * d.x + (p.y - start.y) * d.y) / (d.x * d.x + d.y * d.y))
        }
        GradientShape::Radial { centre, radius, focus, focus_radius } => {
            let (cd, pd, dr) = (centre - focus, p - focus, radius - focus_radius);
            let a = cd.x * cd.x + cd.y * cd.y - dr * dr;
            let b = pd.x * cd.x + pd.y * cd.y + focus_radius * dr;
            let c = pd.x * pd.x + pd.y * pd.y - focus_radius * focus_radius;
            let valid = |t: f64| focus_radius + t * dr >= 0.0;
            if a.abs() < 1e-12 {
                let t = c / (2.0 * b);
                return (b != 0.0 && valid(t)).then_some(t);
            }
            let discriminant = b * b - a * c;
            if discriminant < 0.0 {
                return None;
            }
            let root = discriminant.sqrt();
            let (t1, t2) = ((b + root) / a, (b - root) / a);
            let (high, low) = if t1 > t2 { (t1, t2) } else { (t2, t1) };
            if valid(high) { Some(high) } else { valid(low).then_some(low) }
        }
    }
}

impl Shader<'_> {
    /// Writes the premultiplied colours of pixels (x..x+out.len(), y).
    pub(crate) fn shade(&self, x: usize, y: usize, out: &mut [[f32; 4]]) {
        match self {
            Self::Solid(color) => out.fill(*color),
            Self::Gradient { table, inverse, shape, spread: mode } => {
                for (i, pixel) in out.iter_mut().enumerate() {
                    let p = inverse.apply(Point::new((x + i) as f64 + 0.5, y as f64 + 0.5));
                    *pixel = match gradient_t(shape, p) {
                        Some(t) => {
                            let t = spread(t, *mode);
                            table[(t * (GRADIENT_STEPS - 1) as f64).round() as usize]
                        }
                        None => [0.0; 4],
                    };
                }
            }
            Self::Pattern { pattern, inverse } => {
                for (i, pixel) in out.iter_mut().enumerate() {
                    let p = inverse.apply(Point::new((x + i) as f64 + 0.5, y as f64 + 0.5));
                    *pixel = sample(pattern, p);
                }
            }
        }
    }
}

fn sample(pattern: &Pattern, p: Point) -> [f32; 4] {
    let bitmap = &pattern.bitmap;
    let (w, h) = (bitmap.width as i64, bitmap.height as i64);
    let texel = |x: i64, y: i64| -> [f32; 4] {
        let (x, y) = if pattern.repeat {
            (x.rem_euclid(w), y.rem_euclid(h))
        } else if (0..w).contains(&x) && (0..h).contains(&y) {
            (x, y)
        } else {
            return [0.0; 4];
        };
        bitmap.pixels[(y * w + x) as usize]
    };
    if !pattern.smooth {
        return texel(p.x.floor() as i64, p.y.floor() as i64);
    }
    let (fx, fy) = (p.x - 0.5, p.y - 0.5);
    let (x0, y0) = (fx.floor(), fy.floor());
    let (tx, ty) = ((fx - x0) as f32, (fy - y0) as f32);
    let (x0, y0) = (x0 as i64, y0 as i64);
    if !pattern.repeat {
        // Inside the bitmap, edge texels extend to the border instead of fading.
        let clamp = |v: i64, n: i64| v.clamp(0, n - 1);
        if !(0.0..w as f64).contains(&p.x) || !(0.0..h as f64).contains(&p.y) {
            return [0.0; 4];
        }
        let get = |x: i64, y: i64| bitmap.pixels[(clamp(y, h) * w + clamp(x, w)) as usize];
        return bilinear(
            get(x0, y0),
            get(x0 + 1, y0),
            get(x0, y0 + 1),
            get(x0 + 1, y0 + 1),
            tx,
            ty,
        );
    }
    bilinear(texel(x0, y0), texel(x0 + 1, y0), texel(x0, y0 + 1), texel(x0 + 1, y0 + 1), tx, ty)
}

fn bilinear(a: [f32; 4], b: [f32; 4], c: [f32; 4], d: [f32; 4], tx: f32, ty: f32) -> [f32; 4] {
    std::array::from_fn(|i| {
        let top = a[i] + (b[i] - a[i]) * tx;
        let bottom = c[i] + (d[i] - c[i]) * tx;
        top + (bottom - top) * ty
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stops() -> Vec<Stop> {
        vec![Stop { offset: 0.0, color: Color::BLACK }, Stop { offset: 1.0, color: Color::WHITE }]
    }

    #[test]
    fn linear_gradient_is_halfway_grey_in_the_middle() {
        let gradient = Gradient {
            shape: GradientShape::Linear {
                start: Point::new(0.0, 0.0),
                end: Point::new(10.0, 0.0),
            },
            stops: stops(),
            spread: Spread::Pad,
            transform: Transform::IDENTITY,
        };
        let mut out = [[0.0; 4]; 10];
        Paint::Gradient(gradient).shader().unwrap().shade(0, 0, &mut out);
        assert!((out[4][0] - 0.45).abs() < 0.01);
        assert!((out[9][0] - 0.95).abs() < 0.01);
    }

    #[test]
    fn radial_gradient_grows_from_the_centre() {
        let centre = Point::new(5.0, 5.0);
        let shape = GradientShape::Radial { centre, radius: 5.0, focus: centre, focus_radius: 0.0 };
        assert!((gradient_t(&shape, Point::new(7.5, 5.0)).unwrap() - 0.5).abs() < 1e-9);
        assert!((gradient_t(&shape, Point::new(5.0, 0.0)).unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn reflect_mirrors_every_other_period() {
        assert!((spread(1.25, Spread::Reflect) - 0.75).abs() < 1e-12);
        assert!((spread(-0.25, Spread::Repeat) - 0.75).abs() < 1e-12);
    }
}
