//! Module: mirante_vector
//! Purpose: A small 2-D renderer for vector formats: SVG and CorelDRAW.
//! Created: 2026-12-05
//! Architecture: Paths are flattened to polylines, strokes become polygons,
//! and one scanline rasterizer turns both into coverage that a Paint colours
//! on a Canvas. Fonts are read from the system and become paths too.

pub mod canvas;
pub mod effects;
pub mod font;
pub mod geom;
pub mod paint;
pub mod path;
pub mod raster;
pub mod stroke;
pub mod text;

pub use canvas::{Canvas, Mask};
pub use font::FontDatabase;
pub use geom::{Point, Rect, Transform};
pub use paint::{Bitmap, Color, Gradient, GradientShape, Paint, Pattern, Spread, Stop};
pub use path::{Path, Polyline, Segment};
pub use raster::FillRule;
pub use stroke::{Cap, Join, Stroke};
pub use text::{TextLine, TextStyle, layout};

/// Vector art smaller than this, in pixels along its longer side, is enlarged
/// so it stays sharp when the viewer zooms in.
pub const MIN_RENDER_SIDE: f64 = 2048.0;
/// Larger art is reduced, to bound memory.
pub const MAX_RENDER_SIDE: f64 = 8192.0;

/// The pixel size to draw art of a given natural size at, and the scale used.
pub fn render_size(width: f64, height: f64) -> Option<(u32, u32, f64)> {
    let longest = width.max(height);
    if !(longest > 0.0 && longest.is_finite() && width > 0.0 && height > 0.0) {
        return None;
    }
    let scale = (longest.clamp(MIN_RENDER_SIDE, MAX_RENDER_SIDE)) / longest;
    let size = |v: f64| ((v * scale).round() as u32).max(1);
    Some((size(width), size(height), scale))
}
