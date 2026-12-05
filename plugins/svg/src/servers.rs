//! Module: mirante_format_svg::servers
//! Purpose: Paint servers: linear and radial gradients, and patterns.
//! Created: 2026-12-05
//! Architecture: Attributes and stops are inherited along `href` chains.
//! A pattern tile is drawn once at device resolution and repeated by the
//! rasterizer as a Pattern paint.

use crate::render::{Document, State, bbox_transform};
use crate::values::{self, Axis};
use crate::xml::Element;
use mirante_vector::{
    Canvas, Gradient, GradientShape, Paint, Pattern, Point, Rect, Spread, Stop, Transform,
};

/// Links followed when one paint server inherits from another.
const MAX_CHAIN: usize = 16;
/// Largest pattern tile drawn, in pixels per side.
const MAX_TILE_SIDE: f64 = 2048.0;

/// The server and the servers it inherits from, each with its lineage.
fn chain<'a>(document: &Document<'a>, lineage: &[&'a Element]) -> Vec<Vec<&'a Element>> {
    let mut chain = vec![lineage.to_vec()];
    while chain.len() < MAX_CHAIN {
        let Some(last) = chain.last().and_then(|l| l.last()) else { break };
        let href = last.attribute("href").or_else(|| last.attribute("xlink:href"));
        let Some(next) = href.and_then(|h| document.lookup(h)) else { break };
        let Some(&target) = next.last() else { break };
        if chain.iter().any(|l| l.last().is_some_and(|e| std::ptr::eq(*e, target))) {
            break;
        }
        chain.push(next.clone());
    }
    chain
}

fn attribute<'a>(chain: &[Vec<&'a Element>], name: &str) -> Option<&'a str> {
    chain.iter().find_map(|l| l.last()?.attribute(name))
}

pub fn paint<'a>(
    document: &Document<'a>,
    lineage: &[&'a Element],
    bounds: Rect,
    state: &State<'a>,
) -> Option<Paint> {
    match lineage.last()?.name.as_str() {
        "linearGradient" | "radialGradient" => gradient(document, lineage, bounds, state),
        "pattern" => pattern(document, lineage, bounds, state),
        _ => None,
    }
}

fn gradient<'a>(
    document: &Document<'a>,
    lineage: &[&'a Element],
    bounds: Rect,
    state: &State<'a>,
) -> Option<Paint> {
    let chain = chain(document, lineage);
    let element = *lineage.last()?;
    let object_units = attribute(&chain, "gradientUnits") != Some("userSpaceOnUse");
    if object_units && (bounds.is_empty() || bounds.width() <= 0.0 || bounds.height() <= 0.0) {
        return None;
    }
    let style = document.style_of(lineage);
    let coordinate = |name: &str, default: &str, axis: Axis| -> f64 {
        let value = attribute(&chain, name).unwrap_or(default);
        if object_units {
            values::fraction(value).unwrap_or_else(|| values::fraction(default).unwrap_or(0.0))
        } else {
            values::length(value).map_or(0.0, |l| l.resolve(state.viewport, style.font_size, axis))
        }
    };
    let shape = if element.name == "linearGradient" {
        GradientShape::Linear {
            start: Point::new(coordinate("x1", "0%", Axis::X), coordinate("y1", "0%", Axis::Y)),
            end: Point::new(coordinate("x2", "100%", Axis::X), coordinate("y2", "0%", Axis::Y)),
        }
    } else {
        let centre = Point::new(coordinate("cx", "50%", Axis::X), coordinate("cy", "50%", Axis::Y));
        let focus = Point::new(
            attribute(&chain, "fx").map_or(centre.x, |_| coordinate("fx", "50%", Axis::X)),
            attribute(&chain, "fy").map_or(centre.y, |_| coordinate("fy", "50%", Axis::Y)),
        );
        GradientShape::Radial {
            centre,
            radius: coordinate("r", "50%", Axis::Other),
            focus,
            focus_radius: coordinate("fr", "0%", Axis::Other),
        }
    };
    let mut transform =
        attribute(&chain, "gradientTransform").and_then(values::transform).unwrap_or_default();
    if object_units {
        transform = transform.then(&bbox_transform(bounds));
    }
    let spread = match attribute(&chain, "spreadMethod") {
        Some("reflect") => Spread::Reflect,
        Some("repeat") => Spread::Repeat,
        _ => Spread::Pad,
    };
    let stops = chain.iter().map(|l| stops(document, l)).find(|s| !s.is_empty())?;
    Some(Paint::Gradient(Gradient {
        shape,
        stops,
        spread,
        transform: transform.then(&state.transform),
    }))
}

fn stops<'a>(document: &Document<'a>, lineage: &[&'a Element]) -> Vec<Stop> {
    let Some(element) = lineage.last() else { return Vec::new() };
    let mut previous = 0.0_f32;
    element
        .elements()
        .filter(|e| e.name == "stop")
        .map(|stop| {
            let mut stop_lineage = lineage.to_vec();
            stop_lineage.push(stop);
            let style = document.style_of(&stop_lineage);
            let offset = stop.attribute("offset").and_then(values::fraction).unwrap_or(0.0) as f32;
            previous = offset.clamp(0.0, 1.0).max(previous);
            Stop { offset: previous, color: style.stop_color.with_alpha(style.stop_opacity) }
        })
        .collect()
}

fn pattern<'a>(
    document: &Document<'a>,
    lineage: &[&'a Element],
    bounds: Rect,
    state: &State<'a>,
) -> Option<Paint> {
    let chain = chain(document, lineage);
    let style = document.style_of(lineage);
    let object_units = attribute(&chain, "patternUnits") != Some("userSpaceOnUse");
    let has_bounds = !bounds.is_empty() && bounds.width() > 0.0 && bounds.height() > 0.0;
    if object_units && !has_bounds {
        return None;
    }
    let value = |name: &str, axis: Axis| -> f64 {
        let text = attribute(&chain, name).unwrap_or("0");
        if object_units {
            let fraction = values::fraction(text).unwrap_or(0.0);
            match name {
                "x" => bounds.x0 + fraction * bounds.width(),
                "y" => bounds.y0 + fraction * bounds.height(),
                "width" => fraction * bounds.width(),
                _ => fraction * bounds.height(),
            }
        } else {
            values::length(text).map_or(0.0, |l| l.resolve(state.viewport, style.font_size, axis))
        }
    };
    let tile = Rect::new(
        value("x", Axis::X),
        value("y", Axis::Y),
        value("width", Axis::X),
        value("height", Axis::Y),
    );
    if tile.width() <= 0.0 || tile.height() <= 0.0 || state.depth >= 8 {
        return None;
    }
    let placement =
        attribute(&chain, "patternTransform").and_then(values::transform).unwrap_or_default();
    let device = placement.then(&state.transform);
    let scale = device.mean_scale();
    let pixels = |size: f64| (size * scale).ceil().clamp(1.0, MAX_TILE_SIDE);
    let (pw, ph) = (pixels(tile.width()), pixels(tile.height()));
    let tile_box = Rect::new(0.0, 0.0, tile.width(), tile.height());
    let content = match attribute(&chain, "viewBox").and_then(values::view_box) {
        Some(view_box) => values::fit_view_box(
            view_box,
            tile_box,
            attribute(&chain, "preserveAspectRatio").unwrap_or(""),
        ),
        None if attribute(&chain, "patternContentUnits") == Some("objectBoundingBox")
            && has_bounds =>
        {
            Transform::scale(bounds.width(), bounds.height())
                .then(&Transform::translate(bounds.x0 - tile.x0, bounds.y0 - tile.y0))
        }
        None => Transform::IDENTITY,
    };
    let to_pixels = Transform::scale(pw / tile.width(), ph / tile.height());
    let source = chain.iter().find(|l| l.last().is_some_and(|e| e.elements().next().is_some()))?;
    let source_element = *source.last()?;
    let mut canvas = Canvas::new(pw as usize, ph as usize);
    let inner = State {
        transform: content.then(&to_pixels),
        clip: None,
        depth: state.depth + 1,
        lineage: source.clone(),
        ..state.clone()
    };
    document.children(&mut canvas, source_element, &document.style_of(source), &inner);
    let to_device = Transform::scale(tile.width() / pw, tile.height() / ph)
        .then(&Transform::translate(tile.x0, tile.y0))
        .then(&device);
    Some(Paint::Pattern(Pattern {
        bitmap: canvas.to_bitmap(),
        transform: to_device,
        repeat: true,
        smooth: true,
    }))
}
