//! Module: mirante_format_svg::render
//! Purpose: Draws a parsed SVG document onto a Canvas.
//! Created: 2026-12-05
//! Architecture: A recursive walk carrying the user-to-device transform, the
//! viewport for percentages and the current clip. Group opacity and masks
//! draw into a layer that is composited afterwards. Paint servers live in
//! servers.rs, text in text.rs, filters in filter.rs and markers in markers.rs.

use crate::css::Rule;
use crate::path_data;
use crate::style::Style;
use crate::values::{self, Axis, Length, PaintValue};
use crate::xml::Element;
use mirante_core::DecodeError;
use mirante_vector::{
    Canvas, FillRule, FontDatabase, Mask, Paint, Path, Point, Rect, Stroke, Transform,
};
use std::cell::OnceCell;
use std::collections::HashMap;

/// `use`, pattern and nested-image references deeper than this are ignored.
const MAX_REFERENCE_DEPTH: u32 = 24;
/// Size browsers give an SVG with neither width, height nor viewBox.
const DEFAULT_SIZE: (f64, f64) = (300.0, 150.0);

/// Elements that are only drawn when something references them.
const NEVER_DRAWN: &[&str] = &[
    "defs",
    "symbol",
    "clipPath",
    "mask",
    "linearGradient",
    "radialGradient",
    "pattern",
    "marker",
    "style",
    "title",
    "desc",
    "metadata",
    "filter",
    "script",
    "foreignObject",
    "font",
    "font-face",
];

pub struct Document<'a> {
    pub root: &'a Element,
    pub rules: Vec<Rule>,
    /// Every element with an id, with its ancestors (root first, itself last).
    pub ids: HashMap<&'a str, Vec<&'a Element>>,
    fonts: OnceCell<FontDatabase>,
}

/// What is inherited down the tree while drawing.
#[derive(Clone)]
pub struct State<'a> {
    pub transform: Transform,
    pub viewport: (f64, f64),
    pub clip: Option<std::rc::Rc<Mask>>,
    pub depth: u32,
    pub lineage: Vec<&'a Element>,
}

impl<'a> Document<'a> {
    pub fn new(root: &'a Element) -> Self {
        let mut ids = HashMap::new();
        let mut rules = Vec::new();
        collect(root, &mut Vec::new(), &mut ids, &mut rules);
        Self { root, rules, ids, fonts: OnceCell::new() }
    }

    pub fn fonts(&self) -> &FontDatabase {
        self.fonts.get_or_init(FontDatabase::system)
    }

    /// The computed style of an element given its whole lineage.
    pub fn style_of(&self, lineage: &[&Element]) -> Style {
        let mut style = Style::default();
        for end in 1..=lineage.len() {
            style = style.child(&lineage[..end], &self.rules);
        }
        style
    }

    pub fn lookup(&self, href: &str) -> Option<&Vec<&'a Element>> {
        self.ids.get(href.trim().trim_start_matches('#'))
    }

    /// The natural size of the document in CSS pixels.
    pub fn size(&self) -> (f64, f64) {
        let absolute = |name: &str| {
            let length = values::length(self.root.attribute(name)?)?;
            (length.unit != values::Unit::Percent && length.value > 0.0)
                .then(|| length.resolve((0.0, 0.0), 16.0, Axis::Other))
        };
        let view_box = self.root.attribute("viewBox").and_then(values::view_box);
        match (absolute("width"), absolute("height"), view_box) {
            (Some(w), Some(h), _) => (w, h),
            (Some(w), None, Some(b)) => (w, w * b.height() / b.width()),
            (None, Some(h), Some(b)) => (h * b.width() / b.height(), h),
            (None, None, Some(b)) => (b.width(), b.height()),
            (Some(w), None, None) => (w, DEFAULT_SIZE.1),
            (None, Some(h), None) => (DEFAULT_SIZE.0, h),
            (None, None, None) => DEFAULT_SIZE,
        }
    }

    pub fn draw(&self, canvas: &mut Canvas, scale: f64) -> Result<(), DecodeError> {
        let (width, height) = self.size();
        let state = State {
            transform: Transform::scale(scale, scale),
            viewport: (width, height),
            clip: None,
            depth: 0,
            lineage: Vec::new(),
        };
        let style = Style::default();
        self.viewport_element(
            canvas,
            self.root,
            &style,
            &state,
            Rect::new(0.0, 0.0, width, height),
        );
        Ok(())
    }

    fn length(
        &self,
        element: &Element,
        name: &str,
        state: &State,
        style: &Style,
        axis: Axis,
    ) -> Option<f64> {
        let length = values::length(element.attribute(name)?)?;
        Some(length.resolve(state.viewport, style.font_size, axis))
    }

    pub fn length_or(
        &self,
        element: &Element,
        name: &str,
        state: &State,
        style: &Style,
        axis: Axis,
        default: f64,
    ) -> f64 {
        self.length(element, name, state, style, axis).unwrap_or(default)
    }

    /// An `<svg>` (or a referenced `<symbol>`) placed in `area`, in parent user units.
    fn viewport_element(
        &self,
        canvas: &mut Canvas,
        element: &'a Element,
        parent: &Style,
        state: &State<'a>,
        area: Rect,
    ) {
        let mut lineage = state.lineage.clone();
        lineage.push(element);
        let style = parent.child(&lineage, &self.rules);
        if !style.displayed || area.width() <= 0.0 || area.height() <= 0.0 {
            return;
        }
        let aspect = element.attribute("preserveAspectRatio").unwrap_or("");
        let view_box = element.attribute("viewBox").and_then(values::view_box);
        let inner = match view_box {
            Some(view_box) => values::fit_view_box(view_box, area, aspect),
            None => Transform::translate(area.x0, area.y0),
        };
        let mut state = State {
            transform: inner.then(&state.transform),
            viewport: view_box.map_or((area.width(), area.height()), |b| (b.width(), b.height())),
            clip: state.clip.clone(),
            depth: state.depth,
            lineage,
        };
        // Nested viewports clip to their area; the root is clipped by the canvas.
        if state.depth > 0 || !std::ptr::eq(element, self.root) {
            let parent_transform =
                inner.invert().map_or(state.transform, |i| i.then(&state.transform));
            state.clip = Some(self.intersect(
                canvas,
                &state,
                &Path::rect(area),
                &parent_transform,
                FillRule::NonZero,
            ));
        }
        self.with_effects(canvas, element, &style, &state, |canvas, state| {
            self.children(canvas, element, &style, state);
        });
    }

    pub fn children(
        &self,
        canvas: &mut Canvas,
        element: &'a Element,
        style: &Style,
        state: &State<'a>,
    ) {
        if element.name == "switch" {
            let chosen = element.elements().find(|child| {
                child.attribute("requiredExtensions").is_none()
                    && child.attribute("requiredFeatures").is_none()
            });
            if let Some(child) = chosen {
                self.element(canvas, child, style, state);
            }
            return;
        }
        for child in element.elements() {
            self.element(canvas, child, style, state);
        }
    }

    pub fn element(
        &self,
        canvas: &mut Canvas,
        element: &'a Element,
        parent: &Style,
        state: &State<'a>,
    ) {
        if NEVER_DRAWN.contains(&element.name.as_str()) {
            return;
        }
        let mut lineage = state.lineage.clone();
        lineage.push(element);
        let style = parent.child(&lineage, &self.rules);
        if !style.displayed {
            return;
        }
        let own = element.attribute("transform").and_then(values::transform).unwrap_or_default();
        let state = State { transform: own.then(&state.transform), lineage, ..state.clone() };
        match element.name.as_str() {
            "svg" => {
                let x = self.length_or(element, "x", &state, &style, Axis::X, 0.0);
                let y = self.length_or(element, "y", &state, &style, Axis::Y, 0.0);
                let w = self.length_or(element, "width", &state, &style, Axis::X, state.viewport.0);
                let h =
                    self.length_or(element, "height", &state, &style, Axis::Y, state.viewport.1);
                let outer = State {
                    lineage: state.lineage[..state.lineage.len() - 1].to_vec(),
                    ..state.clone()
                };
                self.viewport_element(canvas, element, parent, &outer, Rect::new(x, y, w, h));
            }
            "g" | "a" | "switch" => {
                self.with_effects(canvas, element, &style, &state, |canvas, state| {
                    self.children(canvas, element, &style, state);
                })
            }
            "use" => self.use_element(canvas, element, &style, &state),
            "text" => self.with_effects(canvas, element, &style, &state, |canvas, state| {
                crate::text::draw(self, canvas, element, &style, state);
            }),
            "image" => self.with_effects(canvas, element, &style, &state, |canvas, state| {
                crate::image::draw(self, canvas, element, &style, state);
            }),
            _ => {
                let Some(path) = self.shape(element, &style, &state) else { return };
                self.with_effects(canvas, element, &style, &state, |canvas, state| {
                    self.paint_path(canvas, &path, &style, state, None);
                    if matches!(element.name.as_str(), "path" | "line" | "polyline" | "polygon")
                        && style.visible
                    {
                        crate::markers::draw(self, canvas, &path, &style, state);
                    }
                });
            }
        }
    }

    fn use_element(
        &self,
        canvas: &mut Canvas,
        element: &'a Element,
        style: &Style,
        state: &State<'a>,
    ) {
        let href =
            element.attribute("href").or_else(|| element.attribute("xlink:href")).unwrap_or("");
        let Some(target) = self.lookup(href).and_then(|lineage| lineage.last().copied()) else {
            return;
        };
        // A reference to itself or an ancestor would recurse forever.
        if state.depth >= MAX_REFERENCE_DEPTH
            || state.lineage.iter().any(|e| std::ptr::eq(*e, target))
        {
            return;
        }
        let x = self.length_or(element, "x", state, style, Axis::X, 0.0);
        let y = self.length_or(element, "y", state, style, Axis::Y, 0.0);
        let inner = State {
            transform: Transform::translate(x, y).then(&state.transform),
            depth: state.depth + 1,
            ..state.clone()
        };
        self.with_effects(canvas, element, style, state, |canvas, _| {
            if matches!(target.name.as_str(), "symbol" | "svg") {
                let size = |name: &str, axis: Axis, default: f64| {
                    self.length(element, name, state, style, axis)
                        .or_else(|| self.length(target, name, state, style, axis))
                        .unwrap_or(default)
                };
                let w = size("width", Axis::X, state.viewport.0);
                let h = size("height", Axis::Y, state.viewport.1);
                self.viewport_element(canvas, target, style, &inner, Rect::new(0.0, 0.0, w, h));
            } else {
                self.element(canvas, target, style, &inner);
            }
        });
    }

    /// The outline of a basic shape or path, in user units.
    pub fn shape(&self, element: &Element, style: &Style, state: &State) -> Option<Path> {
        let length =
            |name: &str, axis: Axis| self.length_or(element, name, state, style, axis, 0.0);
        let path = match element.name.as_str() {
            "path" => path_data::parse(element.attribute("d")?),
            "rect" => {
                let (w, h) = (length("width", Axis::X), length("height", Axis::Y));
                if w <= 0.0 || h <= 0.0 {
                    return None;
                }
                let rx = self.length(element, "rx", state, style, Axis::X);
                let ry = self.length(element, "ry", state, style, Axis::Y);
                let (rx, ry) = match (rx, ry) {
                    (Some(rx), Some(ry)) => (rx, ry),
                    (Some(r), None) | (None, Some(r)) => (r, r),
                    (None, None) => (0.0, 0.0),
                };
                Path::rounded_rect(
                    Rect::new(length("x", Axis::X), length("y", Axis::Y), w, h),
                    rx,
                    ry,
                )
            }
            "circle" => {
                let r = length("r", Axis::Other);
                Path::ellipse(Point::new(length("cx", Axis::X), length("cy", Axis::Y)), r, r)
            }
            "ellipse" => {
                let rx = self.length(element, "rx", state, style, Axis::X);
                let ry = self.length(element, "ry", state, style, Axis::Y);
                let (rx, ry) = (rx.or(ry).unwrap_or(0.0), ry.or(rx).unwrap_or(0.0));
                Path::ellipse(Point::new(length("cx", Axis::X), length("cy", Axis::Y)), rx, ry)
            }
            "line" => {
                let mut path = Path::new();
                path.move_to(Point::new(length("x1", Axis::X), length("y1", Axis::Y)));
                path.line_to(Point::new(length("x2", Axis::X), length("y2", Axis::Y)));
                path
            }
            "polyline" | "polygon" => {
                let points = values::points(element.attribute("points")?);
                let mut path = Path::new();
                let (first, rest) = points.split_first()?;
                path.move_to(*first);
                rest.iter().for_each(|&p| path.line_to(p));
                if element.name == "polygon" {
                    path.close();
                }
                path
            }
            _ => return None,
        };
        Some(path)
    }

    /// Fills then strokes a path with the element's style.
    pub fn paint_path(
        &self,
        canvas: &mut Canvas,
        path: &Path,
        style: &Style,
        state: &State<'a>,
        bounds: Option<Rect>,
    ) {
        if !style.visible || (path.is_empty() && style.line_cap == mirante_vector::Cap::Butt) {
            return;
        }
        let bounds = bounds.unwrap_or_else(|| path.bounds());
        let clip = state.clip.as_deref();
        if let Some(paint) = self.paint(&style.fill, style, bounds, state) {
            canvas.fill(path, &state.transform, style.fill_rule, &paint, style.fill_opacity, clip);
        }
        if let Some(paint) = self.paint(&style.stroke, style, bounds, state) {
            let resolve = |l: &Length| l.resolve(state.viewport, style.font_size, Axis::Other);
            let stroke = Stroke {
                width: resolve(&style.stroke_width),
                cap: style.line_cap,
                join: style.line_join,
                miter_limit: style.miter_limit,
                dashes: style.dashes.iter().map(resolve).collect(),
                dash_offset: resolve(&style.dash_offset),
            };
            canvas.stroke(path, &state.transform, &stroke, &paint, style.stroke_opacity, clip);
        }
    }

    pub fn paint(
        &self,
        value: &PaintValue,
        style: &Style,
        bounds: Rect,
        state: &State<'a>,
    ) -> Option<Paint> {
        match value {
            PaintValue::None => None,
            PaintValue::Color(color) => Some(Paint::Solid(*color)),
            PaintValue::CurrentColor => Some(Paint::Solid(style.color)),
            PaintValue::Url(id, fallback) => match self.lookup(id) {
                Some(lineage) => crate::servers::paint(self, lineage, bounds, state),
                None => fallback.as_deref().and_then(|f| self.paint(f, style, bounds, state)),
            },
        }
    }

    /// Runs `draw` with the element's clip-path, mask and group opacity applied.
    fn with_effects(
        &self,
        canvas: &mut Canvas,
        element: &'a Element,
        style: &Style,
        state: &State<'a>,
        draw: impl FnOnce(&mut Canvas, &State<'a>),
    ) {
        let mut state = state.clone();
        let filter = style.filter.as_deref().and_then(|id| self.lookup(id));
        let needs_bounds = style.clip_path.is_some() || style.mask.is_some() || filter.is_some();
        let bounds = if needs_bounds { self.bounds(element, style, &state) } else { Rect::EMPTY };
        if let Some(id) = &style.clip_path {
            match self
                .lookup(id)
                .and_then(|lineage| self.clip_mask(canvas, lineage, bounds, &state))
            {
                Some(mask) => state.clip = Some(std::rc::Rc::new(mask)),
                // A reference to a missing clip path hides the element.
                None if self.lookup(id).is_none() => {}
                None => return,
            }
        }
        let mask = style
            .mask
            .as_deref()
            .and_then(|id| self.lookup(id))
            .map(|l| self.mask(canvas, l, bounds, &state));
        if mask.is_none() && filter.is_none() && style.opacity >= 1.0 {
            return draw(canvas, &state);
        }
        let mut layer = Canvas::new(canvas.width(), canvas.height());
        let unclipped = State { clip: None, ..state.clone() };
        draw(&mut layer, if filter.is_some() { &unclipped } else { &state });
        if let Some(filter) = filter {
            // Filters see the unclipped drawing; the clip applies to their output.
            let Some(filtered) = crate::filter::apply(self, filter, layer, bounds, &state) else {
                return;
            };
            layer = filtered;
            if let Some(clip) = &state.clip {
                let mut clipped = Canvas::new(canvas.width(), canvas.height());
                clipped.composite(&layer, 1.0, Some(clip));
                layer = clipped;
            }
        }
        canvas.composite(&layer, style.opacity, mask.as_ref());
    }

    /// A new clip: the current one, narrowed to a path.
    fn intersect(
        &self,
        canvas: &Canvas,
        state: &State,
        path: &Path,
        transform: &Transform,
        rule: FillRule,
    ) -> std::rc::Rc<Mask> {
        let mut mask = Mask::new(canvas.width(), canvas.height(), 0.0);
        mask.add(path, transform, rule);
        if let Some(clip) = &state.clip {
            mask.intersect(clip);
        }
        std::rc::Rc::new(mask)
    }

    fn clip_mask(
        &self,
        canvas: &Canvas,
        lineage: &[&'a Element],
        bounds: Rect,
        state: &State<'a>,
    ) -> Option<Mask> {
        let clip = *lineage.last()?;
        if clip.name != "clipPath" {
            return None;
        }
        let mut transform =
            clip.attribute("transform").and_then(values::transform).unwrap_or_default();
        if clip.attribute("clipPathUnits") == Some("objectBoundingBox") {
            if bounds.is_empty() {
                return Some(Mask::new(canvas.width(), canvas.height(), 0.0));
            }
            transform = transform.then(&bbox_transform(bounds));
        }
        let transform = transform.then(&state.transform);
        let mut mask = Mask::new(canvas.width(), canvas.height(), 0.0);
        for child in clip.elements() {
            let mut child_lineage = lineage.to_vec();
            child_lineage.push(child);
            let mut target = child;
            let mut child_transform =
                child.attribute("transform").and_then(values::transform).unwrap_or_default();
            if child.name == "use" {
                let href =
                    child.attribute("href").or_else(|| child.attribute("xlink:href")).unwrap_or("");
                let Some(found) = self.lookup(href).and_then(|l| l.last().copied()) else {
                    continue;
                };
                let x = self.length_or(child, "x", state, &Style::default(), Axis::X, 0.0);
                let y = self.length_or(child, "y", state, &Style::default(), Axis::Y, 0.0);
                let inner =
                    found.attribute("transform").and_then(values::transform).unwrap_or_default();
                child_transform = inner.then(&Transform::translate(x, y)).then(&child_transform);
                target = found;
                child_lineage.push(found);
            }
            let style = self.style_of(&child_lineage);
            if !style.displayed || !style.visible {
                continue;
            }
            let place = child_transform.then(&transform);
            let local = State { transform: place, ..state.clone() };
            if target.name == "text" {
                let outline = crate::text::outline(self, target, &style, &local);
                mask.add(&outline, &place, style.clip_rule);
            } else if let Some(path) = self.shape(target, &style, &local) {
                mask.add(&path, &place, style.clip_rule);
            }
        }
        if let Some(current) = &state.clip {
            mask.intersect(current);
        }
        Some(mask)
    }

    fn mask(
        &self,
        canvas: &Canvas,
        lineage: &[&'a Element],
        bounds: Rect,
        state: &State<'a>,
    ) -> Mask {
        let empty = Mask::new(canvas.width(), canvas.height(), 0.0);
        let Some(&mask) = lineage.last().filter(|e| e.name == "mask") else { return empty };
        let style = self.style_of(lineage);
        let object_units = mask.attribute("maskUnits") != Some("userSpaceOnUse");
        let fraction = |name: &str, default: f64| {
            mask.attribute(name).and_then(values::fraction).unwrap_or(default)
        };
        let area = if object_units {
            if bounds.is_empty() {
                return empty;
            }
            Rect::new(
                bounds.x0 + fraction("x", -0.1) * bounds.width(),
                bounds.y0 + fraction("y", -0.1) * bounds.height(),
                fraction("width", 1.2) * bounds.width(),
                fraction("height", 1.2) * bounds.height(),
            )
        } else {
            let length = |name: &str, axis: Axis, default: &str| {
                let value = mask.attribute(name).unwrap_or(default);
                values::length(value)
                    .map_or(0.0, |l| l.resolve(state.viewport, style.font_size, axis))
            };
            Rect::new(
                length("x", Axis::X, "-10%"),
                length("y", Axis::Y, "-10%"),
                length("width", Axis::X, "120%"),
                length("height", Axis::Y, "120%"),
            )
        };
        let mut content = state.transform;
        if mask.attribute("maskContentUnits") == Some("objectBoundingBox") {
            content = bbox_transform(bounds).then(&content);
        }
        let area_clip = self.intersect(
            canvas,
            &State { clip: None, ..state.clone() },
            &Path::rect(area),
            &state.transform,
            FillRule::NonZero,
        );
        let inner = State {
            transform: content,
            clip: Some(area_clip),
            depth: state.depth + 1,
            lineage: lineage.to_vec(),
            ..state.clone()
        };
        let mut layer = Canvas::new(canvas.width(), canvas.height());
        if state.depth < MAX_REFERENCE_DEPTH {
            self.children(&mut layer, mask, &style, &inner);
        }
        let alpha = mask.attribute("mask-type") == Some("alpha")
            || style_declares(mask, "mask-type", "alpha");
        if alpha { Mask::from_alpha(&layer) } else { Mask::from_luminance(&layer) }
    }

    /// The element's bounding box in its own user space, for objectBoundingBox units.
    pub fn bounds(&self, element: &'a Element, style: &Style, state: &State<'a>) -> Rect {
        let local = State { transform: Transform::IDENTITY, ..state.clone() };
        match element.name.as_str() {
            "text" => crate::text::outline(self, element, style, &local).bounds(),
            "g" | "a" | "switch" | "svg" | "symbol" => {
                let mut bounds = Rect::EMPTY;
                for child in element.elements() {
                    if NEVER_DRAWN.contains(&child.name.as_str()) {
                        continue;
                    }
                    let mut lineage = state.lineage.clone();
                    lineage.push(child);
                    let child_style = style.child(&lineage, &self.rules);
                    let own = child
                        .attribute("transform")
                        .and_then(values::transform)
                        .unwrap_or_default();
                    let child_state = State { lineage, ..local.clone() };
                    let child_bounds = self.bounds(child, &child_style, &child_state);
                    if !child_bounds.is_empty() {
                        bounds = bounds.union(&child_bounds.transformed(&own));
                    }
                }
                bounds
            }
            "use" => {
                let href = element
                    .attribute("href")
                    .or_else(|| element.attribute("xlink:href"))
                    .unwrap_or("");
                match self.lookup(href).and_then(|l| l.last().copied()) {
                    Some(target)
                        if state.depth < MAX_REFERENCE_DEPTH && !std::ptr::eq(target, element) =>
                    {
                        let deeper = State { depth: state.depth + 1, ..local.clone() };
                        self.bounds(target, style, &deeper)
                    }
                    _ => Rect::EMPTY,
                }
            }
            _ => self.shape(element, style, &local).map_or(Rect::EMPTY, |p| p.bounds()),
        }
    }
}

/// Maps the unit square onto a bounding box.
pub fn bbox_transform(bounds: Rect) -> Transform {
    Transform::new(bounds.width(), 0.0, 0.0, bounds.height(), bounds.x0, bounds.y0)
}

fn style_declares(element: &Element, name: &str, value: &str) -> bool {
    element
        .attribute("style")
        .is_some_and(|s| crate::css::declarations(s).iter().any(|(n, v)| n == name && v == value))
}

/// Indexes ids and gathers `<style>` sheets in document order.
fn collect<'a>(
    element: &'a Element,
    lineage: &mut Vec<&'a Element>,
    ids: &mut HashMap<&'a str, Vec<&'a Element>>,
    rules: &mut Vec<Rule>,
) {
    lineage.push(element);
    if let Some(id) = element.attribute("id") {
        ids.entry(id).or_insert_with(|| lineage.clone());
    }
    if element.name == "style" {
        rules.extend(crate::css::stylesheet(&element.text()));
    }
    for child in element.elements() {
        collect(child, lineage, ids, rules);
    }
    lineage.pop();
}
