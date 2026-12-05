//! Module: mirante_vector::effects
//! Purpose: Whole-image operations used by SVG filters and drop shadows:
//! Gaussian blur, offset, Porter-Duff and arithmetic compositing, blend
//! modes, colour matrices, component transfer and morphology.
//! Created: 2026-12-05
//! Architecture: Every operation works on premultiplied Canvas pixels of the
//! same size. Colour operations unpremultiply first, as SVG specifies. The
//! blur is three box blurs per axis, the approximation SVG itself suggests.

use crate::canvas::Canvas;
use crate::paint::Color;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Composite {
    Over,
    In,
    Out,
    Atop,
    Xor,
    /// k1·a·b + k2·a + k3·b + k4, per premultiplied channel.
    Arithmetic([f32; 4]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blend {
    Normal,
    Multiply,
    Screen,
    Darken,
    Lighten,
    Overlay,
}

/// One channel's transfer function (feFuncR/G/B/A).
#[derive(Clone, Debug, PartialEq)]
pub enum Transfer {
    Identity,
    Table(Vec<f32>),
    Discrete(Vec<f32>),
    Linear { slope: f32, intercept: f32 },
    Gamma { amplitude: f32, exponent: f32, offset: f32 },
}

pub fn flood(width: usize, height: usize, colour: Color) -> Canvas {
    Canvas::from_pixels(width, height, vec![colour.premultiplied(); width * height])
}

/// The alpha channel alone, as black (SVG's SourceAlpha).
pub fn alpha_only(source: &Canvas) -> Canvas {
    let pixels = source.pixels().iter().map(|p| [0.0, 0.0, 0.0, p[3]]).collect();
    Canvas::from_pixels(source.width(), source.height(), pixels)
}

pub fn offset(source: &Canvas, dx: f64, dy: f64) -> Canvas {
    let (w, h) = (source.width(), source.height());
    let (dx, dy) = (dx.round() as i64, dy.round() as i64);
    let mut out = vec![[0.0; 4]; w * h];
    for y in 0..h as i64 {
        let sy = y - dy;
        if !(0..h as i64).contains(&sy) {
            continue;
        }
        for x in 0..w as i64 {
            let sx = x - dx;
            if (0..w as i64).contains(&sx) {
                out[(y * w as i64 + x) as usize] = source.pixels()[(sy * w as i64 + sx) as usize];
            }
        }
    }
    Canvas::from_pixels(w, h, out)
}

/// Blurs with standard deviations given in pixels along each axis.
pub fn gaussian_blur(canvas: &mut Canvas, sigma_x: f64, sigma_y: f64) {
    let (w, h) = (canvas.width(), canvas.height());
    let pixels = canvas.pixels_mut();
    if sigma_x > 0.0 {
        let boxes = box_sizes(sigma_x);
        let mut line = vec![[0.0_f32; 4]; w];
        for y in 0..h {
            line.copy_from_slice(&pixels[y * w..(y + 1) * w]);
            for &(before, after) in &boxes {
                box_blur(&mut line, before, after);
            }
            pixels[y * w..(y + 1) * w].copy_from_slice(&line);
        }
    }
    if sigma_y > 0.0 {
        let boxes = box_sizes(sigma_y);
        let mut line = vec![[0.0_f32; 4]; h];
        for x in 0..w {
            for y in 0..h {
                line[y] = pixels[y * w + x];
            }
            for &(before, after) in &boxes {
                box_blur(&mut line, before, after);
            }
            for y in 0..h {
                pixels[y * w + x] = line[y];
            }
        }
    }
}

/// SVG's three boxes as (pixels before, pixels after): odd widths are centred;
/// even width d gives one box leaning left, one right, and one of d + 1.
fn box_sizes(sigma: f64) -> [(usize, usize); 3] {
    let d =
        (sigma * 3.0 * (2.0 * std::f64::consts::PI).sqrt() / 4.0 + 0.5).floor().max(1.0) as usize;
    if d % 2 == 1 {
        [(d / 2, d / 2); 3]
    } else {
        [(d / 2, d / 2 - 1), (d / 2 - 1, d / 2), (d / 2, d / 2)]
    }
}

/// A running-sum box blur over [i - before, i + after] along one line, zero outside.
fn box_blur(line: &mut [[f32; 4]], before: usize, after: usize) {
    let size = before + after + 1;
    if size <= 1 {
        return;
    }
    let n = line.len();
    let source = line.to_vec();
    let mut sum = [0.0_f64; 4];
    let get = |i: i64| if (0..n as i64).contains(&i) { source[i as usize] } else { [0.0; 4] };
    for i in -(before as i64)..=(after as i64) {
        let p = get(i);
        (0..4).for_each(|c| sum[c] += f64::from(p[c]));
    }
    let scale = 1.0 / size as f64;
    for (i, out) in line.iter_mut().enumerate() {
        *out = std::array::from_fn(|c| (sum[c] * scale) as f32);
        let leaving = get(i as i64 - before as i64);
        let entering = get(i as i64 + after as i64 + 1);
        (0..4).for_each(|c| sum[c] += f64::from(entering[c]) - f64::from(leaving[c]));
    }
}

/// `a` composited with `b` (a is the source, b the destination, as feComposite's in and in2).
pub fn composite(a: &Canvas, b: &Canvas, operator: Composite) -> Canvas {
    let pixels = a
        .pixels()
        .iter()
        .zip(b.pixels())
        .map(|(s, d)| {
            let (sa, da) = (s[3], d[3]);
            match operator {
                Composite::Over => std::array::from_fn(|i| s[i] + d[i] * (1.0 - sa)),
                Composite::In => s.map(|v| v * da),
                Composite::Out => s.map(|v| v * (1.0 - da)),
                Composite::Atop => std::array::from_fn(|i| s[i] * da + d[i] * (1.0 - sa)),
                Composite::Xor => std::array::from_fn(|i| s[i] * (1.0 - da) + d[i] * (1.0 - sa)),
                Composite::Arithmetic([k1, k2, k3, k4]) => {
                    let alpha = (k1 * sa * da + k2 * sa + k3 * da + k4).clamp(0.0, 1.0);
                    let mut out: [f32; 4] = std::array::from_fn(|i| {
                        (k1 * s[i] * d[i] + k2 * s[i] + k3 * d[i] + k4).clamp(0.0, 1.0)
                    });
                    out[3] = alpha;
                    for v in &mut out[..3] {
                        *v = v.min(alpha);
                    }
                    out
                }
            }
        })
        .collect();
    Canvas::from_pixels(a.width(), a.height(), pixels)
}

/// `top` blended onto `bottom` (feBlend's in and in2).
pub fn blend(top: &Canvas, bottom: &Canvas, mode: Blend) -> Canvas {
    let pixels = top
        .pixels()
        .iter()
        .zip(bottom.pixels())
        .map(|(a, b)| {
            let (qa, qb) = (a[3], b[3]);
            let mut out = [0.0; 4];
            for i in 0..3 {
                let (ca, cb) = (a[i], b[i]);
                let mixed = match mode {
                    Blend::Normal => ca + cb * (1.0 - qa),
                    Blend::Multiply => ca * cb + ca * (1.0 - qb) + cb * (1.0 - qa),
                    Blend::Screen => ca + cb - ca * cb,
                    Blend::Darken => (ca * qb + cb * (1.0 - qa)).min(cb * qa + ca * (1.0 - qb)),
                    Blend::Lighten => (ca * qb + cb * (1.0 - qa)).max(cb * qa + ca * (1.0 - qb)),
                    Blend::Overlay => {
                        let multiply = 2.0 * ca * cb;
                        let screen = qa * qb - 2.0 * (qb - cb) * (qa - ca);
                        (if 2.0 * cb <= qb { multiply } else { screen })
                            + ca * (1.0 - qb)
                            + cb * (1.0 - qa)
                    }
                };
                out[i] = mixed;
            }
            out[3] = qa + qb - qa * qb;
            out
        })
        .collect();
    Canvas::from_pixels(top.width(), top.height(), pixels)
}

/// Applies a row-major 4×5 matrix to unpremultiplied RGBA (feColorMatrix).
pub fn color_matrix(canvas: &mut Canvas, m: &[f32; 20]) {
    for pixel in canvas.pixels_mut() {
        let [r, g, b, a] = unpremultiply(*pixel);
        let row = |k: usize| {
            (m[k] * r + m[k + 1] * g + m[k + 2] * b + m[k + 3] * a + m[k + 4]).clamp(0.0, 1.0)
        };
        *pixel = premultiply([row(0), row(5), row(10), row(15)]);
    }
}

pub fn component_transfer(canvas: &mut Canvas, functions: &[Transfer; 4]) {
    for pixel in canvas.pixels_mut() {
        let straight = unpremultiply(*pixel);
        let mapped: [f32; 4] =
            std::array::from_fn(|i| transfer(&functions[i], straight[i]).clamp(0.0, 1.0));
        *pixel = premultiply(mapped);
    }
}

fn transfer(function: &Transfer, c: f32) -> f32 {
    match function {
        Transfer::Identity => c,
        Transfer::Table(values) if values.len() > 1 => {
            let n = (values.len() - 1) as f32;
            let k = ((c * n).floor() as usize).min(values.len() - 2);
            values[k] + (c * n - k as f32) * (values[k + 1] - values[k])
        }
        Transfer::Discrete(values) if !values.is_empty() => {
            values[((c * values.len() as f32).floor() as usize).min(values.len() - 1)]
        }
        Transfer::Table(values) | Transfer::Discrete(values) => {
            values.first().copied().unwrap_or(c)
        }
        Transfer::Linear { slope, intercept } => slope * c + intercept,
        Transfer::Gamma { amplitude, exponent, offset } => amplitude * c.powf(*exponent) + offset,
    }
}

/// Erodes (minimum) or dilates (maximum) over a (2rx+1)×(2ry+1) window.
pub fn morphology(source: &Canvas, rx: usize, ry: usize, dilate: bool) -> Canvas {
    let (w, h) = (source.width(), source.height());
    let pick = |a: f32, b: f32| if dilate { a.max(b) } else { a.min(b) };
    let start = if dilate { 0.0 } else { 1.0 };
    let mut horizontal = vec![[start; 4]; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut value = [start; 4];
            for sx in x.saturating_sub(rx)..=(x + rx).min(w - 1) {
                let p = source.pixels()[y * w + sx];
                value = std::array::from_fn(|i| pick(value[i], p[i]));
            }
            horizontal[y * w + x] = value;
        }
    }
    let mut out = vec![[start; 4]; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut value = [start; 4];
            for sy in y.saturating_sub(ry)..=(y + ry).min(h - 1) {
                let p = horizontal[sy * w + x];
                value = std::array::from_fn(|i| pick(value[i], p[i]));
            }
            out[y * w + x] = value;
        }
    }
    Canvas::from_pixels(w, h, out)
}

fn unpremultiply([r, g, b, a]: [f32; 4]) -> [f32; 4] {
    if a <= 0.0 { [0.0; 4] } else { [r / a, g / a, b / a, a] }
}

fn premultiply([r, g, b, a]: [f32; 4]) -> [f32; 4] {
    [r * a, g * a, b * a, a]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blur_keeps_total_coverage() {
        let mut pixels = vec![[0.0; 4]; 41 * 41];
        pixels[20 * 41 + 20] = [1.0; 4];
        let mut canvas = Canvas::from_pixels(41, 41, pixels);
        gaussian_blur(&mut canvas, 3.0, 3.0);
        let total: f32 = canvas.pixels().iter().map(|p| p[3]).sum();
        assert!((total - 1.0).abs() < 1e-3);
        assert!(canvas.pixels()[20 * 41 + 20][3] > canvas.pixels()[20 * 41 + 25][3]);
    }

    #[test]
    fn composite_in_keeps_source_where_destination_is() {
        let a = flood(1, 1, Color::new(1.0, 0.0, 0.0, 1.0));
        let b = flood(1, 1, Color::new(0.0, 0.0, 0.0, 0.5));
        assert_eq!(composite(&a, &b, Composite::In).pixels()[0], [0.5, 0.0, 0.0, 0.5]);
    }
}
