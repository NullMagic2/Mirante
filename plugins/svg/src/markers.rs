//! Module: mirante_format_svg::markers
//! Purpose: Draws `<marker>` symbols (arrowheads, dots) at the vertices of
//! paths, lines, polylines and polygons.
//! Created: 2026-12-05
//! Architecture: Vertices and their tangents come from the Path's segments;
//! each marker is drawn like a small nested viewport, clipped to its box.

use crate::render::{Document, State};
use crate::style::Style;
use crate::values::{self, Axis};
use crate::xml::Element;
use mirante_vector::{Canvas, FillRule, Mask, Path, Point, Rect, Segment, Transform};
use std::rc::Rc;

/// A vertex with the directions of the segments arriving and leaving.
struct Vertex {
    at: Point,
    incoming: Option<Point>,
    outgoing: Option<Point>,
}

fn direction(from: Point, candidates: &[Point]) -> Option<Point> {
    candidates.iter().map(|&p| p - from).find(|d| d.x != 0.0 || d.y != 0.0)
}

fn vertices(path: &Path) -> Vec<Vertex> {
    let mut list: Vec<Vertex> = Vec::new();
    let mut current = Point::default();
    let mut start_index = 0;
    for segment in path.segments() {
        let (end, leave, arrive) = match *segment {
            Segment::MoveTo(p) => {
                start_index = list.len();
                list.push(Vertex { at: p, incoming: None, outgoing: None });
                current = p;
                continue;
            }
            Segment::LineTo(p) => (p, direction(current, &[p]), direction(current, &[p])),
            Segment::QuadTo(c, p) => {
                (p, direction(current, &[c, p]), direction(c, &[p]).or(direction(current, &[p])))
            }
            Segment::CubicTo(c1, c2, p) => (
                p,
                direction(current, &[c1, c2, p]),
                direction(c2, &[p]).or(direction(c1, &[p])).or(direction(current, &[p])),
            ),
            Segment::Close => {
                let start = list.get(start_index).map_or(current, |v| v.at);
                let closing = direction(current, &[start]);
                if let Some(last) = list.last_mut() {
                    last.outgoing = closing.or(last.outgoing);
                }
                let first_out = list.get(start_index).and_then(|v| v.outgoing);
                list.push(Vertex { at: start, incoming: closing, outgoing: first_out });
                if let Some(first) = list.get_mut(start_index) {
                    first.incoming = closing;
                }
                current = start;
                continue;
            }
        };
        if let Some(last) = list.last_mut() {
            last.outgoing = leave;
        }
        list.push(Vertex { at: end, incoming: arrive, outgoing: None });
        current = end;
    }
    list
}

fn angle(vertex: &Vertex) -> f64 {
    let unit = |d: Point| {
        let length = d.x.hypot(d.y);
        Point::new(d.x / length, d.y / length)
    };
    let d = match (vertex.incoming, vertex.outgoing) {
        (Some(a), Some(b)) => {
            let sum = unit(a) + unit(b);
            if sum.x == 0.0 && sum.y == 0.0 { unit(b) } else { sum }
        }
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => Point::new(1.0, 0.0),
    };
    d.y.atan2(d.x).to_degrees()
}

pub fn draw<'a>(
    document: &Document<'a>,
    canvas: &mut Canvas,
    path: &Path,
    style: &Style,
    state: &State<'a>,
) {
    if style.markers.iter().all(Option::is_none) {
        return;
    }
    let list = vertices(path);
    let count = list.len();
    for (i, vertex) in list.iter().enumerate() {
        let (slot, is_start) = if i == 0 {
            (0, true)
        } else if i + 1 == count {
            (2, false)
        } else {
            (1, false)
        };
        let Some(id) = &style.markers[slot] else { continue };
        let Some(lineage) = document.lookup(id) else { continue };
        if lineage.last().is_some_and(|e| e.name == "marker") {
            one(document, canvas, lineage, vertex, is_start, style, state);
        }
    }
}

fn one<'a>(
    document: &Document<'a>,
    canvas: &mut Canvas,
    lineage: &[&'a Element],
    vertex: &Vertex,
    is_start: bool,
    path_style: &Style,
    state: &State<'a>,
) {
    let Some(&marker) = lineage.last() else { return };
    if state.depth >= 8 {
        return;
    }
    let marker_style = document.style_of(lineage);
    let number = |name: &str, default: f64| {
        marker
            .attribute(name)
            .and_then(values::length)
            .map_or(default, |l| l.resolve(state.viewport, marker_style.font_size, Axis::Other))
    };
    let (width, height) = (number("markerWidth", 3.0), number("markerHeight", 3.0));
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let rotation = match marker.attribute("orient").unwrap_or("0") {
        "auto" => angle(vertex),
        "auto-start-reverse" if is_start => angle(vertex) + 180.0,
        "auto-start-reverse" => angle(vertex),
        other => values::number(other.trim_end_matches("deg")).unwrap_or(0.0),
    };
    let scale = if marker.attribute("markerUnits") == Some("userSpaceOnUse") {
        1.0
    } else {
        path_style.stroke_width.resolve(state.viewport, path_style.font_size, Axis::Other)
    };
    let fit = match marker.attribute("viewBox").and_then(values::view_box) {
        Some(view_box) => values::fit_view_box(
            view_box,
            Rect::new(0.0, 0.0, width, height),
            marker.attribute("preserveAspectRatio").unwrap_or(""),
        ),
        None => Transform::IDENTITY,
    };
    let reference = fit.apply(Point::new(number("refX", 0.0), number("refY", 0.0)));
    let placement = Transform::translate(-reference.x, -reference.y)
        .then(&Transform::scale(scale, scale))
        .then(&Transform::rotate(rotation))
        .then(&Transform::translate(vertex.at.x, vertex.at.y))
        .then(&state.transform);
    // Markers clip to their box unless overflow is visible, as Inkscape's are.
    let overflow = marker.attribute("overflow").unwrap_or("hidden");
    let visible = matches!(overflow, "visible" | "auto")
        || marker
            .attribute("style")
            .is_some_and(|s| s.replace(' ', "").contains("overflow:visible"));
    let clip = if visible {
        state.clip.clone()
    } else {
        let mut clip = Mask::new(canvas.width(), canvas.height(), 0.0);
        clip.add(&Path::rect(Rect::new(0.0, 0.0, width, height)), &placement, FillRule::NonZero);
        if let Some(current) = &state.clip {
            clip.intersect(current);
        }
        Some(Rc::new(clip))
    };
    let inner = State {
        transform: fit.then(&placement),
        viewport: (width, height),
        clip,
        depth: state.depth + 1,
        lineage: lineage.to_vec(),
    };
    document.children(canvas, marker, &marker_style, &inner);
}
