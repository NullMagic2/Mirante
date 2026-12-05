//! Module: mirante_format_cdr::draw
//! Purpose: Paints a page's objects: fills (solid, fountain, pattern and
//! bitmap), outlines, placed bitmaps, text and PowerClip contents.
//! Created: 2026-12-05
//! Architecture: Page coordinates are inches with the origin at the page
//! centre and y up; one transform maps them to pixels. Fountain fills span
//! the object's bounding box, as in CorelDRAW; fills use the even-odd rule.

use crate::bitmaps::{Pattern, Raster};
use crate::colour::CdrColour;
use crate::document::{Content, Document, Object, Page};
use crate::styles::{FILL_GRADIENT, FILL_SOLID, FillStyle, GradientFill, LineStyle};
use crate::text::Run;
use mirante_vector::{
    Bitmap, Canvas, Cap, Color, FillRule, FontDatabase, Gradient, GradientShape, Join, Mask, Paint,
    Path, Pattern as Tile, Point, Rect, Spread, Stop, Stroke, TextStyle, Transform, layout,
};
use std::cell::OnceCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

/// CSS pixels per inch: the page's natural size in pixels.
pub const PIXELS_PER_INCH: f64 = 96.0;
/// Line height as a multiple of the font size, CorelDRAW's 100% spacing.
const LINE_SPACING: f64 = 1.2;
/// PowerClips nested deeper than this are not drawn.
const MAX_CLIP_DEPTH: u32 = 16;

pub struct Painter<'a> {
    document: &'a Document,
    page: &'a Page,
    /// From page coordinates to canvas pixels.
    device: Transform,
    fonts: OnceCell<FontDatabase>,
    bitmaps: HashMap<u32, Bitmap>,
    /// The PowerClip outlines being drawn into, intersected.
    clip: Option<Rc<Mask>>,
    depth: u32,
}

impl<'a> Painter<'a> {
    pub fn new(document: &'a Document, page: &'a Page, pixels_per_inch: f64) -> Self {
        let device = Transform::new(
            pixels_per_inch,
            0.0,
            0.0,
            -pixels_per_inch,
            page.width / 2.0 * pixels_per_inch,
            page.height / 2.0 * pixels_per_inch,
        );
        Self {
            document,
            page,
            device,
            fonts: OnceCell::new(),
            bitmaps: HashMap::new(),
            clip: None,
            depth: 0,
        }
    }

    pub fn paint(&mut self, canvas: &mut Canvas) {
        canvas.fill_background(Color::WHITE.premultiplied());
        for object in &self.page.objects {
            self.object(canvas, object);
        }
    }

    fn colour(&self, colour: CdrColour) -> Color {
        colour.to_rgb(&self.document.styles.colours)
    }

    fn object(&mut self, canvas: &mut Canvas, object: &Object) {
        let opacity = object.opacity.clamp(0.0, 1.0) as f32;
        match &object.content {
            Content::Shape(path) => {
                let page_path = path.transformed(&object.transform);
                if let Some(paint) =
                    object.fill.as_ref().and_then(|f| self.fill_paint(f, &page_path))
                {
                    canvas.fill(
                        &page_path,
                        &self.device,
                        FillRule::EvenOdd,
                        &paint,
                        opacity,
                        self.clip.as_deref(),
                    );
                }
                if let Some(contents) = object.contents.and_then(|id| self.document.clips.get(&id))
                {
                    self.powerclip(canvas, &page_path, contents);
                }
                self.outline(canvas, &page_path, object.line.as_ref(), object, opacity);
            }
            Content::Image { image, corners } => {
                self.image(canvas, *image, *corners, &object.transform, opacity)
            }
            Content::ArtisticText { paragraphs } => {
                for (outline, run) in self.artistic_text(paragraphs) {
                    let page_path = outline.transformed(&object.transform);
                    let fill = run.style.fill.as_ref().or(object.fill.as_ref());
                    let line = run.style.line.as_ref().or(object.line.as_ref());
                    self.text_run(canvas, &page_path, fill, line, object, opacity);
                }
            }
            Content::ParagraphText { width, paragraphs } => {
                for (outline, run) in self.paragraph_text(*width, paragraphs) {
                    let page_path = outline.transformed(&object.transform);
                    let fill = run.style.fill.as_ref().or(object.fill.as_ref());
                    let line = run.style.line.as_ref().or(object.line.as_ref());
                    self.text_run(canvas, &page_path, fill, line, object, opacity);
                }
            }
        }
    }

    /// Text without a fill of its own is black, as CorelDRAW draws it.
    fn text_run(
        &mut self,
        canvas: &mut Canvas,
        path: &Path,
        fill: Option<&FillStyle>,
        line: Option<&LineStyle>,
        object: &Object,
        opacity: f32,
    ) {
        let black = FillStyle {
            kind: FILL_SOLID,
            colour1: CdrColour { model: 9, palette: 0, value: 0 },
            colour2: CdrColour::default(),
            gradient: GradientFill::default(),
            image: Default::default(),
        };
        let fill = match fill {
            Some(f) if f.kind != u16::MAX => Some(f),
            _ => Some(&black),
        };
        self.fill_and_stroke(canvas, path, fill, line, object, opacity);
    }

    fn fill_and_stroke(
        &mut self,
        canvas: &mut Canvas,
        path: &Path,
        fill: Option<&FillStyle>,
        line: Option<&LineStyle>,
        object: &Object,
        opacity: f32,
    ) {
        if let Some(paint) = fill.and_then(|f| self.fill_paint(f, path)) {
            canvas.fill(
                path,
                &self.device,
                FillRule::EvenOdd,
                &paint,
                opacity,
                self.clip.as_deref(),
            );
        }
        self.outline(canvas, path, line, object, opacity);
    }

    fn outline(
        &mut self,
        canvas: &mut Canvas,
        path: &Path,
        line: Option<&LineStyle>,
        object: &Object,
        opacity: f32,
    ) {
        if let Some((stroke, colour)) = line.and_then(|l| self.stroke(l, &object.transform)) {
            canvas.stroke(
                path,
                &self.device,
                &stroke,
                &Paint::Solid(colour),
                opacity,
                self.clip.as_deref(),
            );
        }
    }

    /// Draws a PowerClip's contents, clipped to the container's outline.
    fn powerclip(&mut self, canvas: &mut Canvas, container: &Path, contents: &[Object]) {
        if self.depth >= MAX_CLIP_DEPTH {
            return;
        }
        let mut mask = Mask::new(canvas.width(), canvas.height(), 0.0);
        mask.add(container, &self.device, FillRule::EvenOdd);
        if let Some(outer) = &self.clip {
            mask.intersect(outer);
        }
        let outer = self.clip.replace(Rc::new(mask));
        self.depth += 1;
        for object in contents {
            self.object(canvas, object);
        }
        self.depth -= 1;
        self.clip = outer;
    }

    fn fill_paint(&mut self, fill: &FillStyle, path: &Path) -> Option<Paint> {
        match fill.kind {
            FILL_SOLID => Some(Paint::Solid(self.colour(fill.colour1))),
            FILL_GRADIENT => self.fountain(&fill.gradient, path.bounds()),
            7 | 8 => {
                let pattern = self.document.patterns.get(&fill.image.id)?;
                let bitmap =
                    two_colour(pattern, self.colour(fill.colour1), self.colour(fill.colour2));
                self.tile(bitmap, fill, path.bounds())
            }
            9 | 11 => {
                let raster = self.document.bitmaps.get(&fill.image.id)?;
                self.tile(to_bitmap(raster), fill, path.bounds())
            }
            _ => None,
        }
    }

    /// Repeats a bitmap from the bottom-left corner of the object's box.
    fn tile(&self, bitmap: Bitmap, fill: &FillStyle, bounds: Rect) -> Option<Paint> {
        let (mut width, mut height) = (fill.image.width, fill.image.height);
        if fill.image.relative {
            width *= bounds.width();
            height *= bounds.height();
        }
        if !(width > 0.0 && height > 0.0) || bounds.is_empty() {
            return None;
        }
        let to_page = Transform::new(
            width / bitmap.width as f64,
            0.0,
            0.0,
            -height / bitmap.height as f64,
            bounds.x0,
            bounds.y0 + height,
        );
        Some(Paint::Pattern(Tile {
            bitmap,
            transform: to_page.then(&self.device),
            repeat: true,
            smooth: true,
        }))
    }

    /// CorelDRAW fountain fills, which span the object's bounding box.
    fn fountain(&self, gradient: &GradientFill, bounds: Rect) -> Option<Paint> {
        if gradient.stops.is_empty() || bounds.is_empty() {
            return None;
        }
        let colours: Vec<(Color, f64)> =
            gradient.stops.iter().map(|&(colour, offset)| (self.colour(colour), offset)).collect();
        if colours.len() == 1 {
            return Some(Paint::Solid(colours[0].0));
        }
        let pad = (f64::from(gradient.edge_offset) / 100.0).clamp(0.0, 0.49);
        let (w, h) = (bounds.width(), bounds.height());
        let centre = Point::new(bounds.x0 + w / 2.0, bounds.y0 + h / 2.0);
        let (shape, stops) = match gradient.kind {
            2 | 4 => {
                let focus = Point::new(
                    centre.x + f64::from(gradient.centre_x) / 100.0 * w / 2.0,
                    centre.y + f64::from(gradient.centre_y) / 100.0 * h / 2.0,
                );
                let reach = [bounds.x0, bounds.x1]
                    .iter()
                    .flat_map(|&x| [bounds.y0, bounds.y1].map(|y| focus.distance(Point::new(x, y))))
                    .fold(0.0, f64::max);
                let radius = reach * (1.0 - pad);
                // The first colour is on the outside, the last at the centre.
                let stops = colours
                    .iter()
                    .rev()
                    .map(|&(c, offset)| Stop { offset: (1.0 - offset) as f32, color: c })
                    .collect();
                (GradientShape::Radial { centre: focus, radius, focus, focus_radius: 0.0 }, stops)
            }
            _ => {
                let direction = Point::new(gradient.angle.cos(), gradient.angle.sin());
                let half =
                    (w * direction.x.abs() + h * direction.y.abs()) / 2.0 * (1.0 - 2.0 * pad);
                let stops = colours
                    .iter()
                    .map(|&(c, offset)| Stop { offset: offset as f32, color: c })
                    .collect();
                let shape = GradientShape::Linear {
                    start: centre - direction * half,
                    end: centre + direction * half,
                };
                (shape, stops)
            }
        };
        Some(Paint::Gradient(Gradient {
            shape,
            stops,
            spread: Spread::Pad,
            transform: self.device,
        }))
    }

    /// The pen for an outline, or None for "no outline".
    fn stroke(&self, line: &LineStyle, transform: &Transform) -> Option<(Stroke, Color)> {
        if line.kind & LineStyle::NONE_BIT != 0 || line.kind & 0x06 == 0 {
            return None;
        }
        let mut width = line.width * if line.stretch > 0.0 { line.stretch } else { 1.0 };
        if line.kind & LineStyle::SCALES_BIT != 0 {
            let scale_x = transform.a.hypot(transform.b);
            let scale_y = transform.c.hypot(transform.d);
            width *= scale_x.max(scale_y);
        }
        if width <= 0.0 {
            // A zero width is CorelDRAW's hairline: one device pixel.
            width = 1.0 / self.device.a.abs();
        }
        let dashes = if line.kind & LineStyle::DASHED_BIT != 0 {
            line.dashes.iter().map(|&d| f64::from(d) * width).collect()
        } else {
            Vec::new()
        };
        let stroke = Stroke {
            width,
            cap: match line.caps {
                1 => Cap::Round,
                2 => Cap::Square,
                _ => Cap::Butt,
            },
            join: match line.join {
                1 => Join::Round,
                2 => Join::Bevel,
                _ => Join::Miter,
            },
            miter_limit: 10.0,
            dashes,
            dash_offset: 0.0,
        };
        Some((stroke, self.colour(line.colour)))
    }

    fn image(
        &mut self,
        canvas: &mut Canvas,
        id: u32,
        corners: (f64, f64, f64, f64),
        transform: &Transform,
        opacity: f32,
    ) {
        let Some(raster) = self.document.bitmaps.get(&id) else { return };
        let bitmap = self.bitmaps.entry(id).or_insert_with(|| to_bitmap(raster)).clone();
        let (x1, x2, y1, y2) = corners;
        let (top, bottom) = (y1.max(y2), y1.min(y2));
        let to_object = Transform::new(
            (x2 - x1) / bitmap.width as f64,
            0.0,
            0.0,
            -(top - bottom) / bitmap.height as f64,
            x1,
            top,
        );
        let placement = to_object.then(transform).then(&self.device);
        canvas.draw_bitmap(&bitmap, &placement, opacity, true, self.clip.as_deref());
    }

    fn fonts(&self) -> &FontDatabase {
        self.fonts.get_or_init(FontDatabase::system)
    }

    /// Lines of runs, split at line breaks inside the paragraphs.
    fn lines(paragraphs: &[Vec<Run>]) -> Vec<Vec<Run>> {
        let mut lines = Vec::new();
        for paragraph in paragraphs {
            let mut line: Vec<Run> = Vec::new();
            for run in paragraph {
                let mut parts = run.text.split(['\r', '\n', '\u{2029}', '\u{2028}']).peekable();
                while let Some(part) = parts.next() {
                    // Empty runs are kept so blank lines still have their font's height.
                    line.push(Run { text: part.to_owned(), style: run.style.clone() });
                    if parts.peek().is_some() {
                        lines.push(std::mem::take(&mut line));
                    }
                }
            }
            lines.push(line);
        }
        lines
    }

    /// Lays out one line; returns run outlines (y down, baseline 0) and their x offsets.
    fn line_runs(&self, line: &[Run]) -> (Vec<(Path, f64, Run)>, f64, f64) {
        let mut x = 0.0;
        let mut height: f64 = 0.0;
        let mut out = Vec::new();
        for run in line {
            let size = if run.style.size > 0.0 { run.style.size } else { 24.0 / 72.0 };
            height = height.max(size);
            let style = TextStyle {
                families: vec![run.style.font.clone()],
                size,
                weight: run.style.weight.unwrap_or(400),
                italic: run.style.italic.unwrap_or(false),
                ..TextStyle::default()
            };
            let laid = layout(self.fonts(), &run.text, &style);
            out.push((laid.outline, x, run.clone()));
            x += laid.advance;
        }
        (out, x, height)
    }

    fn place(line: Vec<(Path, f64, Run)>, x: f64, baseline: f64) -> Vec<(Path, Run)> {
        line.into_iter()
            .map(|(outline, offset, run)| {
                // Layout is y down; CorelDRAW coordinates are y up.
                let place = Transform::new(1.0, 0.0, 0.0, -1.0, x + offset, baseline);
                (outline.transformed(&place), run)
            })
            .collect()
    }

    fn alignment(line: &[Run]) -> u32 {
        line.first().map_or(0, |run| run.style.align)
    }

    fn artistic_text(&self, paragraphs: &[Vec<Run>]) -> Vec<(Path, Run)> {
        let mut placed = Vec::new();
        let mut baseline = 0.0;
        for (index, line) in Self::lines(paragraphs).iter().enumerate() {
            let (runs, width, height) = self.line_runs(line);
            if index > 0 {
                baseline -= height.max(1.0 / 72.0) * LINE_SPACING;
            }
            let start = match Self::alignment(line) {
                2 => -width / 2.0,
                3 => -width,
                _ => 0.0,
            };
            placed.extend(Self::place(runs, start, baseline));
        }
        placed
    }

    /// Paragraph text wrapped at word boundaries within the frame width.
    fn paragraph_text(&self, frame_width: f64, paragraphs: &[Vec<Run>]) -> Vec<(Path, Run)> {
        let mut placed = Vec::new();
        let mut top = 0.0;
        for line in Self::lines(paragraphs) {
            for wrapped in self.wrap(&line, frame_width) {
                let (runs, width, height) = self.line_runs(&wrapped);
                let height = height.max(1.0 / 72.0);
                let baseline = top - height;
                top -= height * LINE_SPACING;
                let start = match Self::alignment(&wrapped) {
                    2 => (frame_width - width) / 2.0,
                    3 => frame_width - width,
                    _ => 0.0,
                };
                placed.extend(Self::place(runs, start, baseline));
            }
        }
        placed
    }

    /// Breaks a line of runs into lines no wider than `width`.
    fn wrap(&self, line: &[Run], width: f64) -> Vec<Vec<Run>> {
        let mut words: Vec<Run> = Vec::new();
        for run in line {
            for word in run.text.split_inclusive(' ') {
                words.push(Run { text: word.to_owned(), style: run.style.clone() });
            }
        }
        let mut lines = vec![Vec::new()];
        let mut used = 0.0;
        for word in words {
            let (_, advance, _) = self.line_runs(std::slice::from_ref(&word));
            let current = lines.last_mut().expect("lines starts non-empty");
            if used + advance > width && !current.is_empty() && width > 0.0 {
                lines.push(Vec::new());
                used = 0.0;
            }
            used += advance;
            lines.last_mut().expect("just pushed").push(word);
        }
        lines
    }
}

fn premultiply([r, g, b, a]: [f32; 4]) -> [f32; 4] {
    [r * a, g * a, b * a, a]
}

fn to_bitmap(raster: &Raster) -> Bitmap {
    Bitmap {
        width: raster.width,
        height: raster.height,
        pixels: Arc::new(raster.pixels.iter().map(|&p| premultiply(p)).collect()),
    }
}

/// A two-colour pattern: clear bits take the foreground, set bits the background.
fn two_colour(pattern: &Pattern, foreground: Color, background: Color) -> Bitmap {
    let row_bytes = pattern.width.div_ceil(8);
    let mut pixels = Vec::with_capacity(pattern.width * pattern.height);
    for y in 0..pattern.height {
        for x in 0..pattern.width {
            let byte = pattern.bits.get(y * row_bytes + x / 8).copied().unwrap_or(0);
            let colour = if byte & (0x80 >> (x % 8)) != 0 { background } else { foreground };
            pixels.push(colour.premultiplied());
        }
    }
    Bitmap { width: pattern.width, height: pattern.height, pixels: Arc::new(pixels) }
}
