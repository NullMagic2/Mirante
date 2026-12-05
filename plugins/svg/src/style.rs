//! Module: mirante_format_svg::style
//! Purpose: Computes each element's style from presentation attributes,
//! `<style>` rules and the `style` attribute, with SVG inheritance.
//! Created: 2026-12-05
//! Architecture: Cascade order is attributes, then rules by specificity and
//! source order, then the `style` attribute. Lengths stay unresolved until
//! drawing, where the viewport and font size are known.

use crate::css::Rule;
use crate::values::{self, Axis, Length, PaintValue};
use crate::xml::Element;
use mirante_vector::{Cap, Color, FillRule, Join};

/// The medium font size, in pixels.
const DEFAULT_FONT_SIZE: f64 = 16.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anchor {
    Start,
    Middle,
    End,
}

#[derive(Clone, Debug)]
pub struct Style {
    pub fill: PaintValue,
    pub fill_opacity: f32,
    pub fill_rule: FillRule,
    pub stroke: PaintValue,
    pub stroke_opacity: f32,
    pub stroke_width: Length,
    pub line_cap: Cap,
    pub line_join: Join,
    pub miter_limit: f64,
    pub dashes: Vec<Length>,
    pub dash_offset: Length,
    pub color: Color,
    pub font_family: Vec<String>,
    pub font_size: f64,
    pub font_weight: u16,
    pub italic: bool,
    pub anchor: Anchor,
    pub letter_spacing: f64,
    pub word_spacing: f64,
    /// `white-space: pre` or `xml:space="preserve"`: spaces are not collapsed.
    pub preserve_space: bool,
    /// marker-start, marker-mid and marker-end references.
    pub markers: [Option<String>; 3],
    pub visible: bool,
    pub clip_rule: FillRule,
    // Not inherited:
    pub displayed: bool,
    pub opacity: f32,
    pub clip_path: Option<String>,
    pub mask: Option<String>,
    pub filter: Option<String>,
    pub stop_color: Color,
    pub stop_opacity: f32,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            fill: PaintValue::Color(Color::BLACK),
            fill_opacity: 1.0,
            fill_rule: FillRule::NonZero,
            stroke: PaintValue::None,
            stroke_opacity: 1.0,
            stroke_width: Length::px(1.0),
            line_cap: Cap::Butt,
            line_join: Join::Miter,
            miter_limit: 4.0,
            dashes: Vec::new(),
            dash_offset: Length::ZERO,
            color: Color::BLACK,
            font_family: vec!["sans-serif".to_owned()],
            font_size: DEFAULT_FONT_SIZE,
            font_weight: 400,
            italic: false,
            anchor: Anchor::Start,
            letter_spacing: 0.0,
            word_spacing: 0.0,
            preserve_space: false,
            markers: [None, None, None],
            visible: true,
            clip_rule: FillRule::NonZero,
            displayed: true,
            opacity: 1.0,
            clip_path: None,
            mask: None,
            filter: None,
            stop_color: Color::BLACK,
            stop_opacity: 1.0,
        }
    }
}

/// Properties SVG also accepts as attributes.
const PRESENTATION: &[&str] = &[
    "fill",
    "fill-opacity",
    "fill-rule",
    "stroke",
    "stroke-opacity",
    "stroke-width",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-dasharray",
    "stroke-dashoffset",
    "color",
    "font-family",
    "font-size",
    "font-weight",
    "font-style",
    "text-anchor",
    "letter-spacing",
    "word-spacing",
    "visibility",
    "white-space",
    "xml:space",
    "marker",
    "marker-start",
    "marker-mid",
    "marker-end",
    "clip-rule",
    "display",
    "opacity",
    "clip-path",
    "mask",
    "filter",
    "stop-color",
    "stop-opacity",
    "font",
];

fn opacity(value: &str) -> Option<f32> {
    values::fraction(value).map(|v| v.clamp(0.0, 1.0) as f32)
}

fn rule(value: &str) -> Option<FillRule> {
    match value {
        "nonzero" => Some(FillRule::NonZero),
        "evenodd" => Some(FillRule::EvenOdd),
        _ => None,
    }
}

impl Style {
    /// The style of `lineage`'s last element, whose parent has style `self`.
    pub fn child(&self, lineage: &[&Element], rules: &[Rule]) -> Self {
        let Some(element) = lineage.last() else { return self.clone() };
        let parent = self;
        let mut style = Self {
            displayed: true,
            opacity: 1.0,
            clip_path: None,
            mask: None,
            filter: None,
            stop_color: Color::BLACK,
            stop_opacity: 1.0,
            ..self.clone()
        };
        for (name, value) in &element.attributes {
            if PRESENTATION.contains(&name.as_str()) {
                style.set(name, value.trim(), parent);
            }
        }
        let mut matching: Vec<(u32, usize, &Rule)> = rules
            .iter()
            .enumerate()
            .filter(|(_, r)| r.matches(lineage))
            .map(|(order, r)| (r.specificity, order, r))
            .collect();
        matching.sort_by_key(|&(specificity, order, _)| (specificity, order));
        for (_, _, rule) in matching {
            for (name, value) in &rule.declarations {
                style.set(name, value, parent);
            }
        }
        if let Some(inline) = element.attribute("style") {
            for (name, value) in crate::css::declarations(inline) {
                style.set(&name, &value, parent);
            }
        }
        style
    }

    fn set(&mut self, name: &str, value: &str, parent: &Self) {
        if value == "inherit" {
            return self.inherit(name, parent);
        }
        match name {
            "fill" => self.fill = values::paint(value).unwrap_or(self.fill.clone()),
            "stroke" => self.stroke = values::paint(value).unwrap_or(self.stroke.clone()),
            "fill-opacity" => self.fill_opacity = opacity(value).unwrap_or(self.fill_opacity),
            "stroke-opacity" => self.stroke_opacity = opacity(value).unwrap_or(self.stroke_opacity),
            "opacity" => self.opacity = opacity(value).unwrap_or(self.opacity),
            "stop-opacity" => self.stop_opacity = opacity(value).unwrap_or(self.stop_opacity),
            "fill-rule" => self.fill_rule = rule(value).unwrap_or(self.fill_rule),
            "clip-rule" => self.clip_rule = rule(value).unwrap_or(self.clip_rule),
            "stroke-width" => {
                self.stroke_width =
                    values::length(value).filter(|l| l.value >= 0.0).unwrap_or(self.stroke_width)
            }
            "stroke-linecap" => {
                self.line_cap = match value {
                    "round" => Cap::Round,
                    "square" => Cap::Square,
                    "butt" => Cap::Butt,
                    _ => self.line_cap,
                }
            }
            "stroke-linejoin" => {
                self.line_join = match value {
                    "round" => Join::Round,
                    "bevel" => Join::Bevel,
                    "miter" | "miter-clip" | "arcs" => Join::Miter,
                    _ => self.line_join,
                }
            }
            "stroke-miterlimit" => {
                self.miter_limit =
                    values::number(value).filter(|v| *v >= 1.0).unwrap_or(self.miter_limit)
            }
            "stroke-dasharray" => {
                self.dashes = if value == "none" { Vec::new() } else { values::lengths(value) }
            }
            "stroke-dashoffset" => {
                self.dash_offset = values::length(value).unwrap_or(self.dash_offset)
            }
            "color" => self.color = values::color(value).unwrap_or(self.color),
            "stop-color" => {
                self.stop_color = match value {
                    "currentColor" | "currentcolor" => self.color,
                    _ => values::color(value).unwrap_or(self.stop_color),
                }
            }
            "font-family" => {
                self.font_family = value
                    .split(',')
                    .map(|f| f.trim().trim_matches(['"', '\'']).to_owned())
                    .collect()
            }
            "font-size" => {
                self.font_size = font_size(value, parent.font_size).unwrap_or(self.font_size)
            }
            "font-weight" => {
                self.font_weight =
                    font_weight(value, parent.font_weight).unwrap_or(self.font_weight)
            }
            "font-style" => self.italic = matches!(value, "italic" | "oblique"),
            "font" => self.font_shorthand(value, parent),
            "text-anchor" => {
                self.anchor = match value {
                    "middle" => Anchor::Middle,
                    "end" => Anchor::End,
                    _ => Anchor::Start,
                }
            }
            "letter-spacing" => self.letter_spacing = spacing(value, self.font_size),
            "word-spacing" => self.word_spacing = spacing(value, self.font_size),
            "visibility" => self.visible = value == "visible",
            "white-space" => {
                self.preserve_space = matches!(value, "pre" | "pre-wrap" | "break-spaces")
            }
            "xml:space" => self.preserve_space = value == "preserve",
            "marker-start" => self.markers[0] = values::url_reference(value),
            "marker-mid" => self.markers[1] = values::url_reference(value),
            "marker-end" => self.markers[2] = values::url_reference(value),
            "marker" => self.markers = std::array::from_fn(|_| values::url_reference(value)),
            "display" => self.displayed = value != "none",
            "clip-path" => self.clip_path = values::url_reference(value),
            "mask" => self.mask = values::url_reference(value),
            "filter" => self.filter = values::url_reference(value),
            _ => {}
        }
    }

    /// `font: [style] [weight] size[/line-height] family`.
    fn font_shorthand(&mut self, value: &str, parent: &Self) {
        let mut words = value.split_whitespace().peekable();
        while let Some(word) = words.next() {
            if matches!(word, "italic" | "oblique") {
                self.italic = true;
            } else if let Some(weight) =
                font_weight(word, parent.font_weight).filter(|_| word != "normal")
            {
                self.font_weight = weight;
            } else if let Some(size) =
                font_size(word.split('/').next().unwrap_or(word), parent.font_size)
            {
                self.font_size = size;
                let family: Vec<&str> = words.collect();
                let family = family.join(" ");
                if !family.is_empty() {
                    self.font_family = family
                        .split(',')
                        .map(|f| f.trim().trim_matches(['"', '\'']).to_owned())
                        .collect();
                }
                return;
            }
        }
    }

    fn inherit(&mut self, name: &str, parent: &Self) {
        match name {
            "opacity" => self.opacity = parent.opacity,
            "display" => self.displayed = parent.displayed,
            "clip-path" => self.clip_path.clone_from(&parent.clip_path),
            "mask" => self.mask.clone_from(&parent.mask),
            "filter" => self.filter.clone_from(&parent.filter),
            "stop-color" => self.stop_color = parent.stop_color,
            "stop-opacity" => self.stop_opacity = parent.stop_opacity,
            _ => {}
        }
    }
}

fn font_size(value: &str, parent: f64) -> Option<f64> {
    let keyword = match value {
        "xx-small" => Some(9.0),
        "x-small" => Some(10.0),
        "small" => Some(13.0),
        "medium" => Some(16.0),
        "large" => Some(18.0),
        "x-large" => Some(24.0),
        "xx-large" => Some(32.0),
        "larger" => Some(parent * 1.2),
        "smaller" => Some(parent / 1.2),
        _ => None,
    };
    keyword.or_else(|| {
        let length = values::length(value)?;
        // Percentages and ems of font-size refer to the parent's font size.
        let size = match length.unit {
            values::Unit::Percent => length.value / 100.0 * parent,
            _ => length.resolve((0.0, 0.0), parent, Axis::Other),
        };
        (size >= 0.0).then_some(size)
    })
}

fn font_weight(value: &str, parent: u16) -> Option<u16> {
    match value {
        "normal" => Some(400),
        "bold" => Some(700),
        "bolder" => Some((parent + 300).min(900)),
        "lighter" => Some(parent.saturating_sub(300).max(100)),
        _ => value.parse::<u16>().ok().filter(|w| (1..=1000).contains(w)),
    }
}

fn spacing(value: &str, font_size: f64) -> f64 {
    if value == "normal" {
        return 0.0;
    }
    values::length(value).map_or(0.0, |l| l.resolve((0.0, 0.0), font_size, Axis::Other))
}
