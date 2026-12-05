//! Module: mirante_format_svg::text
//! Purpose: `<text>` and `<tspan>`: white space, x/y/dx/dy positioning,
//! text-anchor, and painting the glyph outlines like any other shape.
//! Created: 2026-12-05
//! Architecture: Characters are grouped into runs of one style without a new
//! position, laid out by mirante_vector::layout, then each anchored chunk is
//! shifted. Painting reuses Document::paint_path with the whole text's box.

use crate::render::{Document, State};
use crate::style::{Anchor, Style};
use crate::values::{self, Axis, Length};
use crate::xml::{Element, Node};
use mirante_vector::{Path, Rect, TextStyle, Transform, layout};

struct Run {
    outline: Path,
    style: Style,
    chunk: usize,
}

struct Chunk {
    start: f64,
    end: f64,
    anchor: Anchor,
}

/// Per-character position lists of one element, starting at a character index.
struct Positions {
    first: usize,
    x: Vec<Length>,
    y: Vec<Length>,
    dx: Vec<Length>,
    dy: Vec<Length>,
}

struct Layout<'d, 'a> {
    document: &'d Document<'a>,
    state: State<'a>,
    runs: Vec<Run>,
    chunks: Vec<Chunk>,
    pen: (f64, f64),
    index: usize,
    stack: Vec<Positions>,
    pending: String,
    pending_style: Option<Style>,
    last_was_space: bool,
}

pub fn draw<'a>(
    document: &Document<'a>,
    canvas: &mut mirante_vector::Canvas,
    element: &'a Element,
    style: &Style,
    state: &State<'a>,
) {
    let runs = runs(document, element, style, state);
    let mut bounds = Rect::EMPTY;
    for run in &runs {
        let b = run.outline.bounds();
        if !b.is_empty() {
            bounds = bounds.union(&b);
        }
    }
    for run in runs {
        document.paint_path(canvas, &run.outline, &run.style, state, Some(bounds));
    }
}

/// The text's glyphs as one outline, for clipping and bounding boxes.
pub fn outline<'a>(
    document: &Document<'a>,
    element: &'a Element,
    style: &Style,
    state: &State<'a>,
) -> Path {
    let mut path = Path::new();
    for run in runs(document, element, style, state) {
        path.extend(&run.outline);
    }
    path
}

fn runs<'a>(
    document: &Document<'a>,
    element: &'a Element,
    style: &Style,
    state: &State<'a>,
) -> Vec<Run> {
    let mut layout = Layout {
        document,
        state: state.clone(),
        runs: Vec::new(),
        chunks: vec![Chunk { start: 0.0, end: 0.0, anchor: style.anchor }],
        pen: (0.0, 0.0),
        index: 0,
        stack: Vec::new(),
        pending: String::new(),
        pending_style: None,
        last_was_space: true,
    };
    layout.element(element, style, state.lineage.clone());
    // Trailing white space is dropped, as CSS does at the end of a line.
    if !style.preserve_space {
        let kept = layout.pending.trim_end().len();
        layout.pending.truncate(kept);
    }
    layout.flush();
    let Layout { mut runs, chunks, .. } = layout;
    for run in &mut runs {
        let chunk = &chunks[run.chunk];
        let width = chunk.end - chunk.start;
        let shift = match chunk.anchor {
            Anchor::Start => 0.0,
            Anchor::Middle => -width / 2.0,
            Anchor::End => -width,
        };
        if shift != 0.0 {
            run.outline = run.outline.transformed(&Transform::translate(shift, 0.0));
        }
    }
    runs
}

impl<'a> Layout<'_, 'a> {
    fn element(&mut self, element: &'a Element, style: &Style, lineage: Vec<&'a Element>) {
        let list = |name: &str| element.attribute(name).map(values::lengths).unwrap_or_default();
        self.stack.push(Positions {
            first: self.index,
            x: list("x"),
            y: list("y"),
            dx: list("dx"),
            dy: list("dy"),
        });
        for child in &element.children {
            match child {
                Node::Text(text) => self.text(text, style, style.preserve_space),
                Node::Element(child)
                    if matches!(child.name.as_str(), "tspan" | "textPath" | "a") =>
                {
                    let mut child_lineage = lineage.clone();
                    child_lineage.push(child);
                    let child_style = style.child(&child_lineage, &self.document.rules);
                    if child_style.displayed {
                        self.element(child, &child_style, child_lineage);
                    }
                }
                Node::Element(_) => {}
            }
        }
        self.stack.pop();
    }

    fn text(&mut self, text: &str, style: &Style, preserve: bool) {
        for ch in text.chars() {
            let ch = if matches!(ch, '\n' | '\r' | '\t') { ' ' } else { ch };
            if ch == ' ' && !preserve {
                if self.last_was_space {
                    continue;
                }
                self.last_was_space = true;
            } else {
                self.last_was_space = false;
            }
            self.character(ch, style);
        }
    }

    /// The innermost value given for the current character in one of the lists.
    fn position(&self, pick: fn(&Positions) -> &Vec<Length>) -> Option<Length> {
        self.stack.iter().rev().find_map(|p| pick(p).get(self.index.checked_sub(p.first)?).copied())
    }

    fn character(&mut self, ch: char, style: &Style) {
        let resolve = |l: Length, axis: Axis| l.resolve(self.state.viewport, style.font_size, axis);
        let x = self.position(|p| &p.x).map(|l| resolve(l, Axis::X));
        let y = self.position(|p| &p.y).map(|l| resolve(l, Axis::Y));
        let dx = self.position(|p| &p.dx).map_or(0.0, |l| resolve(l, Axis::X));
        let dy = self.position(|p| &p.dy).map_or(0.0, |l| resolve(l, Axis::Y));
        let style_changed =
            self.pending_style.as_ref().is_some_and(|s| !same_font_and_paint(s, style));
        if x.is_some() || y.is_some() || dx != 0.0 || dy != 0.0 || style_changed {
            self.flush();
        }
        if x.is_some() || y.is_some() {
            let pen_x = x.unwrap_or(self.pen.0);
            self.pen = (pen_x, y.unwrap_or(self.pen.1));
            if self.index > 0 {
                self.chunks.push(Chunk { start: pen_x, end: pen_x, anchor: style.anchor });
            } else if let Some(first) = self.chunks.last_mut() {
                *first = Chunk { start: pen_x, end: pen_x, anchor: style.anchor };
            }
        }
        self.pen.0 += dx;
        self.pen.1 += dy;
        if self.pending_style.is_none() {
            self.pending_style = Some(style.clone());
        }
        self.pending.push(ch);
        self.index += 1;
    }

    fn flush(&mut self) {
        let Some(style) = self.pending_style.take() else { return };
        let text = std::mem::take(&mut self.pending);
        let text_style = TextStyle {
            families: style.font_family.clone(),
            size: style.font_size,
            weight: style.font_weight,
            italic: style.italic,
            letter_spacing: style.letter_spacing,
            word_spacing: style.word_spacing,
        };
        let line = layout(self.document.fonts(), &text, &text_style);
        let outline = line.outline.transformed(&Transform::translate(self.pen.0, self.pen.1));
        self.pen.0 += line.advance;
        let chunk = self.chunks.len() - 1;
        self.chunks[chunk].end = self.pen.0;
        self.runs.push(Run { outline, style, chunk });
    }
}

fn same_font_and_paint(a: &Style, b: &Style) -> bool {
    a.font_family == b.font_family
        && a.font_size == b.font_size
        && a.font_weight == b.font_weight
        && a.italic == b.italic
        && a.fill == b.fill
        && a.stroke == b.stroke
        && a.fill_opacity == b.fill_opacity
        && a.stroke_opacity == b.stroke_opacity
        && a.stroke_width == b.stroke_width
        && a.letter_spacing == b.letter_spacing
        && a.visible == b.visible
}
