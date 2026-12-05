//! Module: mirante_format_svg::filter
//! Purpose: Runs a `<filter>` on an element drawn into its own layer.
//! Created: 2026-12-05
//! Architecture: Primitives map to mirante_vector::effects on full-canvas
//! layers; results are named as SVG does and the output is cropped to the
//! filter region. Work happens in linear RGB unless the filter asks for
//! sRGB. Lighting, turbulence, displacement and images pass input through.

use crate::render::{Document, State};
use crate::values::{self, Axis};
use crate::xml::Element;
use mirante_vector::effects::{self, Blend, Composite, Transfer};
use mirante_vector::{Canvas, Color, FillRule, Mask, Path, Point, Rect};
use std::collections::HashMap;

/// Largest blur, in pixels, so a huge stdDeviation cannot stall decoding.
const MAX_SIGMA: f64 = 512.0;

pub fn apply<'a>(
    document: &Document<'a>,
    lineage: &[&'a Element],
    source: Canvas,
    bounds: Rect,
    state: &State<'a>,
) -> Option<Canvas> {
    let filter = *lineage.last()?;
    if filter.name != "filter" {
        return None;
    }
    let style = document.style_of(lineage);
    let object_units = filter.attribute("filterUnits") != Some("userSpaceOnUse");
    let primitive_object_units = filter.attribute("primitiveUnits") == Some("objectBoundingBox");
    let has_bounds = !bounds.is_empty() && bounds.width() > 0.0 && bounds.height() > 0.0;
    if (object_units || primitive_object_units) && !has_bounds {
        return Some(Canvas::new(source.width(), source.height()));
    }
    let region = if object_units {
        let fraction = |name: &str, default: f64| {
            filter.attribute(name).and_then(values::fraction).unwrap_or(default)
        };
        Rect::new(
            bounds.x0 + fraction("x", -0.1) * bounds.width(),
            bounds.y0 + fraction("y", -0.1) * bounds.height(),
            fraction("width", 1.2) * bounds.width(),
            fraction("height", 1.2) * bounds.height(),
        )
    } else {
        let length = |name: &str, axis: Axis, default: &str| {
            values::length(filter.attribute(name).unwrap_or(default))
                .map_or(0.0, |l| l.resolve(state.viewport, style.font_size, axis))
        };
        Rect::new(
            length("x", Axis::X, "-10%"),
            length("y", Axis::Y, "-10%"),
            length("width", Axis::X, "120%"),
            length("height", Axis::Y, "120%"),
        )
    };
    if region.width() <= 0.0 || region.height() <= 0.0 {
        return Some(Canvas::new(source.width(), source.height()));
    }
    let t = state.transform;
    // Pixels per user unit along each axis, for blur radii and offsets.
    let (scale_x, scale_y) = (t.a.hypot(t.b), t.c.hypot(t.d));
    let primitive_scale = |value: f64, axis: Axis| {
        if !primitive_object_units {
            value
        } else if axis == Axis::X {
            value * bounds.width()
        } else {
            value * bounds.height()
        }
    };
    let linear = !declares(filter, "color-interpolation-filters", "sRGB");
    let mut source = source;
    if linear {
        to_linear(&mut source);
    }
    let (width, height) = (source.width(), source.height());
    let mut results: HashMap<&str, Canvas> = HashMap::new();
    let mut last: Option<Canvas> = None;
    for primitive in filter.elements() {
        let input = |name: Option<&str>| -> Canvas {
            match name {
                Some("SourceGraphic") => source.clone(),
                Some("SourceAlpha") => effects::alpha_only(&source),
                Some(other) if results.contains_key(other) => results[other].clone(),
                Some("BackgroundImage" | "BackgroundAlpha" | "FillPaint" | "StrokePaint") => {
                    Canvas::new(width, height)
                }
                _ => last.clone().unwrap_or_else(|| source.clone()),
            }
        };
        let in1 = || input(primitive.attribute("in"));
        let number = |name: &str, default: f64| {
            primitive.attribute(name).and_then(values::number).unwrap_or(default)
        };
        let output = match primitive.name.as_str() {
            "feGaussianBlur" => {
                let deviation = values::numbers(primitive.attribute("stdDeviation").unwrap_or("0"));
                let (dx, dy) = match deviation[..] {
                    [d] => (d, d),
                    [dx, dy, ..] => (dx, dy),
                    _ => (0.0, 0.0),
                };
                let mut image = in1();
                let sx = (primitive_scale(dx, Axis::X) * scale_x).min(MAX_SIGMA);
                let sy = (primitive_scale(dy, Axis::Y) * scale_y).min(MAX_SIGMA);
                effects::gaussian_blur(&mut image, sx, sy);
                image
            }
            "feOffset" => {
                let dx = primitive_scale(number("dx", 0.0), Axis::X);
                let dy = primitive_scale(number("dy", 0.0), Axis::Y);
                let shift = t.apply_vector(Point::new(dx, dy));
                effects::offset(&in1(), shift.x, shift.y)
            }
            "feFlood" => {
                let primitive_style = flood_style(primitive);
                let mut colour = primitive_style.0.with_alpha(primitive_style.1);
                if linear {
                    colour = linear_colour(colour);
                }
                effects::flood(width, height, colour)
            }
            "feComposite" => {
                let operator = match primitive.attribute("operator").unwrap_or("over") {
                    "in" => Composite::In,
                    "out" => Composite::Out,
                    "atop" => Composite::Atop,
                    "xor" => Composite::Xor,
                    "arithmetic" => Composite::Arithmetic(
                        ["k1", "k2", "k3", "k4"].map(|k| number(k, 0.0) as f32),
                    ),
                    _ => Composite::Over,
                };
                effects::composite(&in1(), &input(primitive.attribute("in2")), operator)
            }
            "feMerge" => {
                let mut merged = Canvas::new(width, height);
                for node in primitive.elements().filter(|e| e.name == "feMergeNode") {
                    merged =
                        effects::composite(&input(node.attribute("in")), &merged, Composite::Over);
                }
                merged
            }
            "feBlend" => {
                let mode = match primitive.attribute("mode").unwrap_or("normal") {
                    "multiply" => Blend::Multiply,
                    "screen" => Blend::Screen,
                    "darken" => Blend::Darken,
                    "lighten" => Blend::Lighten,
                    "overlay" => Blend::Overlay,
                    _ => Blend::Normal,
                };
                effects::blend(&in1(), &input(primitive.attribute("in2")), mode)
            }
            "feColorMatrix" => {
                let mut image = in1();
                if let Some(matrix) = colour_matrix(primitive) {
                    effects::color_matrix(&mut image, &matrix);
                }
                image
            }
            "feComponentTransfer" => {
                let mut functions = [
                    Transfer::Identity,
                    Transfer::Identity,
                    Transfer::Identity,
                    Transfer::Identity,
                ];
                for function in primitive.elements() {
                    let channel = match function.name.as_str() {
                        "feFuncR" => 0,
                        "feFuncG" => 1,
                        "feFuncB" => 2,
                        "feFuncA" => 3,
                        _ => continue,
                    };
                    functions[channel] = transfer(function);
                }
                let mut image = in1();
                effects::component_transfer(&mut image, &functions);
                image
            }
            "feMorphology" => {
                let radius = values::numbers(primitive.attribute("radius").unwrap_or("0"));
                let (rx, ry) = match radius[..] {
                    [r] => (r, r),
                    [rx, ry, ..] => (rx, ry),
                    _ => (0.0, 0.0),
                };
                let pixels = |r: f64, s: f64| (r * s).round().clamp(0.0, 256.0) as usize;
                let dilate = primitive.attribute("operator") == Some("dilate");
                effects::morphology(&in1(), pixels(rx, scale_x), pixels(ry, scale_y), dilate)
            }
            "feTurbulence" | "feImage" => Canvas::new(width, height),
            _ => in1(),
        };
        if let Some(name) = primitive.attribute("result") {
            results.insert(name, output.clone());
        }
        last = Some(output);
    }
    let mut output = last.unwrap_or(source);
    if linear {
        to_srgb(&mut output);
    }
    let mut crop = Mask::new(width, height, 0.0);
    crop.add(&Path::rect(region), &t, FillRule::NonZero);
    let mut clipped = Canvas::new(width, height);
    clipped.composite(&output, 1.0, Some(&crop));
    Some(clipped)
}

fn declares(element: &Element, name: &str, value: &str) -> bool {
    element.attribute(name) == Some(value)
        || element.attribute("style").is_some_and(|s| {
            crate::css::declarations(s).iter().any(|(n, v)| n == name && v == value)
        })
}

/// flood-color and flood-opacity from attributes or the style attribute.
fn flood_style(element: &Element) -> (Color, f32) {
    let mut colour = Color::BLACK;
    let mut opacity = 1.0;
    let mut set = |name: &str, value: &str| match name {
        "flood-color" => colour = values::color(value).unwrap_or(colour),
        "flood-opacity" => opacity = values::fraction(value).unwrap_or(1.0).clamp(0.0, 1.0) as f32,
        _ => {}
    };
    for (name, value) in &element.attributes {
        set(name, value);
    }
    if let Some(style) = element.attribute("style") {
        for (name, value) in crate::css::declarations(style) {
            set(&name, &value);
        }
    }
    (colour, opacity)
}

fn colour_matrix(element: &Element) -> Option<[f32; 20]> {
    let values_list: Vec<f32> = values::numbers(element.attribute("values").unwrap_or(""))
        .iter()
        .map(|&v| v as f32)
        .collect();
    match element.attribute("type").unwrap_or("matrix") {
        "matrix" => values_list.try_into().ok(),
        "saturate" => {
            let s = values_list.first().copied().unwrap_or(1.0);
            Some([
                0.213 + 0.787 * s,
                0.715 - 0.715 * s,
                0.072 - 0.072 * s,
                0.0,
                0.0,
                0.213 - 0.213 * s,
                0.715 + 0.285 * s,
                0.072 - 0.072 * s,
                0.0,
                0.0,
                0.213 - 0.213 * s,
                0.715 - 0.715 * s,
                0.072 + 0.928 * s,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
            ])
        }
        "hueRotate" => {
            let (sin, cos) = values_list.first().copied().unwrap_or(0.0).to_radians().sin_cos();
            Some([
                0.213 + cos * 0.787 - sin * 0.213,
                0.715 - cos * 0.715 - sin * 0.715,
                0.072 - cos * 0.072 + sin * 0.928,
                0.0,
                0.0,
                0.213 - cos * 0.213 + sin * 0.143,
                0.715 + cos * 0.285 + sin * 0.140,
                0.072 - cos * 0.072 - sin * 0.283,
                0.0,
                0.0,
                0.213 - cos * 0.213 - sin * 0.787,
                0.715 - cos * 0.715 + sin * 0.715,
                0.072 + cos * 0.928 + sin * 0.072,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
            ])
        }
        "luminanceToAlpha" => Some([
            0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.2125,
            0.7154, 0.0721, 0.0, 0.0,
        ]),
        _ => None,
    }
}

fn transfer(function: &Element) -> Transfer {
    let number = |name: &str, default: f64| {
        function.attribute(name).and_then(values::number).unwrap_or(default) as f32
    };
    let table = || {
        values::numbers(function.attribute("tableValues").unwrap_or(""))
            .iter()
            .map(|&v| v as f32)
            .collect()
    };
    match function.attribute("type").unwrap_or("identity") {
        "table" => Transfer::Table(table()),
        "discrete" => Transfer::Discrete(table()),
        "linear" => {
            Transfer::Linear { slope: number("slope", 1.0), intercept: number("intercept", 0.0) }
        }
        "gamma" => Transfer::Gamma {
            amplitude: number("amplitude", 1.0),
            exponent: number("exponent", 1.0),
            offset: number("offset", 0.0),
        },
        _ => Transfer::Identity,
    }
}

fn decode_srgb(v: f32) -> f32 {
    if v <= 0.040_45 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
}

fn encode_srgb(v: f32) -> f32 {
    if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }
}

fn linear_colour(c: Color) -> Color {
    Color::new(decode_srgb(c.r), decode_srgb(c.g), decode_srgb(c.b), c.a)
}

fn convert(canvas: &mut Canvas, curve: fn(f32) -> f32) {
    for pixel in canvas.pixels_mut() {
        let a = pixel[3];
        if a > 0.0 {
            for v in &mut pixel[..3] {
                *v = curve((*v / a).clamp(0.0, 1.0)) * a;
            }
        }
    }
}

fn to_linear(canvas: &mut Canvas) {
    convert(canvas, decode_srgb);
}

fn to_srgb(canvas: &mut Canvas) {
    convert(canvas, encode_srgb);
}
