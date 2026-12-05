//! Module: mirante_vector::canvas
//! Purpose: A premultiplied RGBA surface that paths, strokes, bitmaps and
//! layers are painted on, plus coverage masks for clipping.
//! Created: 2026-12-05
//! Architecture: Pixels are sRGB-encoded floats blended with "source over",
//! as browsers and Cairo do. Group opacity and masks paint into a separate
//! Canvas that is then composited; clipping multiplies by a Mask.

use crate::geom::{Rect, Transform};
use crate::paint::{Bitmap, Paint, Pattern};
use crate::path::{Path, Polyline};
use crate::raster::{FillRule, rasterize};
use crate::stroke::{Stroke, outline};
use mirante_core::{ColorSpace, Image, ImageError};
use std::sync::Arc;

/// How far, in device pixels, flattened curves may stray from the true curve.
pub const TOLERANCE: f64 = 0.1;
/// Rec. 709 luma weights, used to turn a painted mask into coverage.
const LUMA: [f32; 3] = [0.2125, 0.7154, 0.0721];

#[derive(Clone, Debug)]
pub struct Canvas {
    width: usize,
    height: usize,
    pixels: Vec<[f32; 4]>,
}

/// Coverage in 0..=1 per pixel; the same size as the canvas it clips.
#[derive(Clone, Debug)]
pub struct Mask {
    width: usize,
    height: usize,
    data: Vec<f32>,
}

fn device_lines(path: &Path, transform: &Transform) -> Vec<Polyline> {
    path.transformed(transform).flatten(TOLERANCE)
}

impl Canvas {
    pub fn new(width: usize, height: usize) -> Self {
        Self { width, height, pixels: vec![[0.0; 4]; width * height] }
    }

    /// Wraps premultiplied pixels; `pixels.len()` must be `width * height`.
    pub fn from_pixels(width: usize, height: usize, pixels: Vec<[f32; 4]>) -> Self {
        assert_eq!(pixels.len(), width * height, "canvas pixel count");
        Self { width, height, pixels }
    }

    pub fn pixels_mut(&mut self) -> &mut [[f32; 4]] {
        &mut self.pixels
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    pub fn pixels(&self) -> &[[f32; 4]] {
        &self.pixels
    }

    pub fn fill(
        &mut self,
        path: &Path,
        transform: &Transform,
        rule: FillRule,
        paint: &Paint,
        opacity: f32,
        clip: Option<&Mask>,
    ) {
        self.fill_polylines(&device_lines(path, transform), rule, paint, opacity, clip);
    }

    /// Strokes in the path's own coordinates, so skewed transforms skew the line too.
    pub fn stroke(
        &mut self,
        path: &Path,
        transform: &Transform,
        stroke: &Stroke,
        paint: &Paint,
        opacity: f32,
        clip: Option<&Mask>,
    ) {
        let tolerance = TOLERANCE / transform.mean_scale().max(1e-9);
        let pieces = outline(&path.flatten(tolerance), stroke, tolerance);
        let device: Vec<Polyline> = pieces
            .into_iter()
            .map(|piece| Polyline {
                points: piece.points.into_iter().map(|p| transform.apply(p)).collect(),
                closed: true,
            })
            .collect();
        self.fill_polylines(&device, FillRule::NonZero, paint, opacity, clip);
    }

    /// Paints a bitmap whose pixel grid `transform` maps onto the canvas.
    pub fn draw_bitmap(
        &mut self,
        bitmap: &Bitmap,
        transform: &Transform,
        opacity: f32,
        smooth: bool,
        clip: Option<&Mask>,
    ) {
        let area = Path::rect(Rect::new(0.0, 0.0, bitmap.width as f64, bitmap.height as f64));
        let paint = Paint::Pattern(Pattern {
            bitmap: bitmap.clone(),
            transform: *transform,
            repeat: false,
            smooth,
        });
        self.fill(&area, transform, FillRule::NonZero, &paint, opacity, clip);
    }

    pub fn fill_polylines(
        &mut self,
        lines: &[Polyline],
        rule: FillRule,
        paint: &Paint,
        opacity: f32,
        clip: Option<&Mask>,
    ) {
        let Some(shader) = paint.shader() else { return };
        let mut colours = Vec::new();
        let width = self.width;
        rasterize(lines, rule, self.width, self.height, |y, x, coverage| {
            colours.resize(coverage.len(), [0.0; 4]);
            shader.shade(x, y, &mut colours);
            let row = &mut self.pixels[y * width + x..y * width + x + coverage.len()];
            for (i, (pixel, colour)) in row.iter_mut().zip(&colours).enumerate() {
                let clip = clip.map_or(1.0, |m| m.data[y * width + x + i]);
                let amount = coverage[i] * opacity * clip;
                if amount > 0.0 {
                    blend(pixel, colour, amount);
                }
            }
        });
    }

    /// Paints another canvas of the same size over this one.
    pub fn composite(&mut self, layer: &Self, opacity: f32, mask: Option<&Mask>) {
        for (i, (pixel, source)) in self.pixels.iter_mut().zip(&layer.pixels).enumerate() {
            let amount = opacity * mask.map_or(1.0, |m| m.data[i]);
            if amount > 0.0 && source[3] > 0.0 {
                blend(pixel, source, amount);
            }
        }
    }

    /// Fills the whole canvas, under anything already painted.
    pub fn fill_background(&mut self, colour: [f32; 4]) {
        let mut base = vec![colour; self.pixels.len()];
        std::mem::swap(&mut base, &mut self.pixels);
        for (pixel, source) in self.pixels.iter_mut().zip(&base) {
            blend(pixel, source, 1.0);
        }
    }

    pub fn to_bitmap(&self) -> Bitmap {
        Bitmap { width: self.width, height: self.height, pixels: Arc::new(self.pixels.clone()) }
    }

    /// Straight-alpha sRGB pixels, as decoders hand images to the viewer.
    pub fn into_image(self) -> Result<Image, ImageError> {
        let pixels = self
            .pixels
            .into_iter()
            .map(|[r, g, b, a]| {
                if a <= 0.0 {
                    [0.0; 4]
                } else {
                    [(r / a).min(1.0), (g / a).min(1.0), (b / a).min(1.0), a.min(1.0)]
                }
            })
            .collect();
        Image::new(self.width as u32, self.height as u32, pixels, ColorSpace::Srgb)
    }
}

fn blend(pixel: &mut [f32; 4], source: &[f32; 4], amount: f32) {
    let keep = 1.0 - source[3] * amount;
    for i in 0..4 {
        pixel[i] = source[i] * amount + pixel[i] * keep;
    }
}

impl Mask {
    pub fn new(width: usize, height: usize, value: f32) -> Self {
        Self { width, height, data: vec![value; width * height] }
    }

    /// Adds a shape to the mask: the union of everything added so far.
    pub fn add(&mut self, path: &Path, transform: &Transform, rule: FillRule) {
        let width = self.width;
        rasterize(&device_lines(path, transform), rule, self.width, self.height, |y, x, cover| {
            for (value, c) in self.data[y * width + x..].iter_mut().zip(cover) {
                *value = *value + c - *value * c;
            }
        });
    }

    /// Unites another mask with this one.
    pub fn unite(&mut self, other: &Self) {
        for (value, c) in self.data.iter_mut().zip(&other.data) {
            *value = *value + c - *value * c;
        }
    }

    pub fn intersect(&mut self, other: &Self) {
        self.data.iter_mut().zip(&other.data).for_each(|(value, c)| *value *= c);
    }

    /// SVG's luminance mask: brightness times alpha of what was painted.
    pub fn from_luminance(canvas: &Canvas) -> Self {
        let data = canvas
            .pixels
            .iter()
            .map(|p| (LUMA[0] * p[0] + LUMA[1] * p[1] + LUMA[2] * p[2]).clamp(0.0, 1.0))
            .collect();
        Self { width: canvas.width, height: canvas.height, data }
    }

    pub fn from_alpha(canvas: &Canvas) -> Self {
        let data = canvas.pixels.iter().map(|p| p[3].clamp(0.0, 1.0)).collect();
        Self { width: canvas.width, height: canvas.height, data }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::Point;
    use crate::paint::Color;

    #[test]
    fn half_transparent_red_over_white() {
        let mut canvas = Canvas::new(4, 4);
        canvas.fill_background(Color::WHITE.premultiplied());
        let square = Path::rect(Rect::new(0.0, 0.0, 4.0, 4.0));
        let red = Paint::Solid(Color::new(1.0, 0.0, 0.0, 1.0));
        canvas.fill(&square, &Transform::IDENTITY, FillRule::NonZero, &red, 0.5, None);
        assert_eq!(canvas.pixels()[5], [1.0, 0.5, 0.5, 1.0]);
    }

    #[test]
    fn clip_masks_paint() {
        let mut clip = Mask::new(4, 4, 0.0);
        clip.add(
            &Path::rect(Rect::new(0.0, 0.0, 2.0, 4.0)),
            &Transform::IDENTITY,
            FillRule::NonZero,
        );
        let mut canvas = Canvas::new(4, 4);
        let all = Path::rect(Rect::new(0.0, 0.0, 4.0, 4.0));
        let black = Paint::Solid(Color::BLACK);
        canvas.fill(&all, &Transform::IDENTITY, FillRule::NonZero, &black, 1.0, Some(&clip));
        assert_eq!(canvas.pixels()[0][3], 1.0);
        assert_eq!(canvas.pixels()[3][3], 0.0);
    }

    #[test]
    fn stroke_of_width_two_covers_two_pixels() {
        let mut path = Path::new();
        path.move_to(Point::new(0.0, 2.0));
        path.line_to(Point::new(4.0, 2.0));
        let mut canvas = Canvas::new(4, 4);
        let stroke = Stroke { width: 2.0, ..Stroke::default() };
        let black = Paint::Solid(Color::BLACK);
        canvas.stroke(&path, &Transform::IDENTITY, &stroke, &black, 1.0, None);
        let alpha: Vec<f32> = (0..4).map(|y| canvas.pixels()[y * 4 + 1][3]).collect();
        assert_eq!(alpha, vec![0.0, 1.0, 1.0, 0.0]);
    }
}
