//! Module: mirante_format_svg::values
//! Purpose: Parses SVG attribute values: numbers, lengths, colours, paints,
//! transform lists and viewBox / preserveAspectRatio.
//! Created: 2026-12-05
//! Architecture: Pure functions on strings; invalid values return None so the
//! caller can fall back to the property's default, as SVG requires.

use mirante_vector::{Color, Point, Rect, Transform};

/// CSS pixels per inch.
const PX_PER_INCH: f64 = 96.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unit {
    None,
    Px,
    Em,
    Ex,
    Percent,
    In,
    Cm,
    Mm,
    Pt,
    Pc,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Length {
    pub value: f64,
    pub unit: Unit,
}

/// Which viewport dimension a percentage refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    X,
    Y,
    /// The normalised diagonal, for radii and stroke widths.
    Other,
}

impl Length {
    pub const ZERO: Self = Self { value: 0.0, unit: Unit::None };

    pub const fn px(value: f64) -> Self {
        Self { value, unit: Unit::None }
    }

    /// The length in user units, given the viewport and the font size.
    pub fn resolve(&self, viewport: (f64, f64), font_size: f64, axis: Axis) -> f64 {
        let v = self.value;
        match self.unit {
            Unit::None | Unit::Px => v,
            Unit::Em => v * font_size,
            Unit::Ex => v * font_size / 2.0,
            Unit::In => v * PX_PER_INCH,
            Unit::Cm => v * PX_PER_INCH / 2.54,
            Unit::Mm => v * PX_PER_INCH / 25.4,
            Unit::Pt => v * PX_PER_INCH / 72.0,
            Unit::Pc => v * PX_PER_INCH / 6.0,
            Unit::Percent => {
                let reference = match axis {
                    Axis::X => viewport.0,
                    Axis::Y => viewport.1,
                    Axis::Other => (viewport.0.powi(2) + viewport.1.powi(2)).sqrt() / 2f64.sqrt(),
                };
                v / 100.0 * reference
            }
        }
    }
}

/// Splits off a leading number in SVG syntax ("1e-3", ".5", "-2.").
pub fn take_number(text: &str) -> Option<(f64, &str)> {
    let text = text.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
    let bytes = text.as_bytes();
    let mut end = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        end += 1;
    }
    let digits_start = end;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end < bytes.len() && bytes[end] == b'.' {
        end += 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
    }
    if end == digits_start || (end == digits_start + 1 && bytes[digits_start] == b'.') {
        return None;
    }
    if end < bytes.len() && matches!(bytes[end], b'e' | b'E') {
        let mut exponent = end + 1;
        if exponent < bytes.len() && matches!(bytes[exponent], b'+' | b'-') {
            exponent += 1;
        }
        if exponent < bytes.len() && bytes[exponent].is_ascii_digit() {
            end = exponent;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
        }
    }
    text[..end].parse().ok().map(|v| (v, &text[end..]))
}

pub fn number(text: &str) -> Option<f64> {
    let (value, rest) = take_number(text.trim())?;
    rest.trim().is_empty().then_some(value)
}

/// A number, or a percentage as a fraction (stop offsets, opacities).
pub fn fraction(text: &str) -> Option<f64> {
    let text = text.trim();
    match text.strip_suffix('%') {
        Some(percent) => number(percent).map(|v| v / 100.0),
        None => number(text),
    }
}

pub fn numbers(text: &str) -> Vec<f64> {
    let mut values = Vec::new();
    let mut rest = text;
    while let Some((value, after)) = take_number(rest) {
        values.push(value);
        rest = after;
    }
    values
}

pub fn length(text: &str) -> Option<Length> {
    let (value, unit) = take_number(text.trim())?;
    let unit = match unit.trim().to_ascii_lowercase().as_str() {
        "" => Unit::None,
        "px" => Unit::Px,
        "em" => Unit::Em,
        "ex" => Unit::Ex,
        "%" => Unit::Percent,
        "in" => Unit::In,
        "cm" => Unit::Cm,
        "mm" => Unit::Mm,
        "pt" => Unit::Pt,
        "pc" => Unit::Pc,
        _ => return None,
    };
    Some(Length { value, unit })
}

pub fn lengths(text: &str) -> Vec<Length> {
    text.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .filter_map(length)
        .collect()
}

/// A transform list such as `translate(10 20) rotate(45, 5, 5)`.
pub fn transform(text: &str) -> Option<Transform> {
    let mut result = Transform::IDENTITY;
    let mut rest = text.trim();
    while !rest.is_empty() {
        let open = rest.find('(')?;
        let close = rest.find(')')?;
        let name = rest[..open].trim().trim_start_matches(',').trim();
        let args = numbers(&rest[open + 1..close]);
        let step = match (name, args.as_slice()) {
            ("matrix", &[a, b, c, d, e, f]) => Transform::new(a, b, c, d, e, f),
            ("translate", &[x]) => Transform::translate(x, 0.0),
            ("translate", &[x, y]) => Transform::translate(x, y),
            ("scale", &[s]) => Transform::scale(s, s),
            ("scale", &[x, y]) => Transform::scale(x, y),
            ("rotate", &[a]) => Transform::rotate(a),
            ("rotate", &[a, x, y]) => Transform::translate(-x, -y)
                .then(&Transform::rotate(a))
                .then(&Transform::translate(x, y)),
            ("skewX", &[a]) => Transform::skew_x(a),
            ("skewY", &[a]) => Transform::skew_y(a),
            _ => return None,
        };
        result = result.pre(&step);
        rest = rest[close + 1..].trim_start_matches(|c: char| c.is_whitespace() || c == ',');
    }
    Some(result)
}

pub fn view_box(text: &str) -> Option<Rect> {
    match numbers(text)[..] {
        [x, y, w, h] if w > 0.0 && h > 0.0 => Some(Rect::new(x, y, w, h)),
        _ => None,
    }
}

/// The transform placing a viewBox into a viewport, per preserveAspectRatio.
pub fn fit_view_box(view_box: Rect, viewport: Rect, aspect: &str) -> Transform {
    let mut words = aspect.split_whitespace();
    let mut align = words.next().unwrap_or("xMidYMid");
    if align == "defer" {
        align = words.next().unwrap_or("xMidYMid");
    }
    let slice = words.next() == Some("slice");
    let (sx, sy) = (viewport.width() / view_box.width(), viewport.height() / view_box.height());
    if align == "none" {
        return Transform::translate(-view_box.x0, -view_box.y0)
            .then(&Transform::scale(sx, sy))
            .then(&Transform::translate(viewport.x0, viewport.y0));
    }
    let scale = if slice { sx.max(sy) } else { sx.min(sy) };
    let (free_x, free_y) = (
        viewport.width() - view_box.width() * scale,
        viewport.height() - view_box.height() * scale,
    );
    let fraction = |key: &str, mid: &str, max: &str| {
        if align.contains(max) {
            1.0
        } else if align.contains(mid) {
            0.5
        } else if align.contains(key) {
            0.0
        } else {
            0.5
        }
    };
    let dx = free_x * fraction("xMin", "xMid", "xMax");
    let dy = free_y * fraction("YMin", "YMid", "YMax");
    Transform::translate(-view_box.x0, -view_box.y0)
        .then(&Transform::scale(scale, scale))
        .then(&Transform::translate(viewport.x0 + dx, viewport.y0 + dy))
}

/// A fill or stroke value.
#[derive(Clone, Debug, PartialEq)]
pub enum PaintValue {
    None,
    Color(Color),
    CurrentColor,
    /// A paint server reference with an optional fallback.
    Url(String, Option<Box<PaintValue>>),
}

pub fn paint(text: &str) -> Option<PaintValue> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix("url(") {
        let close = rest.find(')')?;
        let id = rest[..close].trim().trim_matches(['"', '\'']).trim_start_matches('#').to_owned();
        let fallback = paint(&rest[close + 1..]).map(Box::new);
        return Some(PaintValue::Url(id, fallback));
    }
    match text {
        "none" => Some(PaintValue::None),
        "currentColor" | "currentcolor" => Some(PaintValue::CurrentColor),
        "" => None,
        _ => color(text).map(PaintValue::Color),
    }
}

/// `url(#id)` references such as clip-path and mask; None for `none`.
pub fn url_reference(text: &str) -> Option<String> {
    let rest = text.trim().strip_prefix("url(")?;
    let close = rest.find(')')?;
    Some(rest[..close].trim().trim_matches(['"', '\'']).trim_start_matches('#').to_owned())
}

pub fn color(text: &str) -> Option<Color> {
    let text = text.trim();
    if let Some(hex) = text.strip_prefix('#') {
        let digit = |i: usize| u8::from_str_radix(hex.get(i..i + 1)?, 16).ok();
        let pair = |i: usize| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok();
        let (r, g, b, a) = match hex.len() {
            3 => (digit(0)? * 17, digit(1)? * 17, digit(2)? * 17, 255),
            4 => (digit(0)? * 17, digit(1)? * 17, digit(2)? * 17, digit(3)? * 17),
            6 => (pair(0)?, pair(2)?, pair(4)?, 255),
            8 => (pair(0)?, pair(2)?, pair(4)?, pair(6)?),
            _ => return None,
        };
        return Some(Color::rgb8(r, g, b).with_alpha(f32::from(a) / 255.0));
    }
    let lower = text.to_ascii_lowercase();
    if let Some(open) = lower.find('(') {
        let function = lower[..open].trim();
        let inner = lower[open + 1..].trim_end_matches(')');
        let parts: Vec<&str> = inner
            .split(|c: char| c == ',' || c == '/' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .collect();
        let alpha = parts.get(3).and_then(|a| fraction(a)).unwrap_or(1.0).clamp(0.0, 1.0) as f32;
        let channel = |s: &str| -> Option<f32> {
            Some(match s.strip_suffix('%') {
                Some(p) => (number(p)? / 100.0) as f32,
                None => (number(s)? / 255.0) as f32,
            })
        };
        return match function {
            "rgb" | "rgba" if parts.len() >= 3 => {
                let [r, g, b] = [channel(parts[0])?, channel(parts[1])?, channel(parts[2])?];
                Some(Color::new(r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0), alpha))
            }
            "hsl" | "hsla" if parts.len() >= 3 => {
                let hue = number(parts[0].trim_end_matches("deg"))?;
                let saturation = fraction(parts[1])?;
                let lightness = fraction(parts[2])?;
                let (r, g, b) = hsl(hue, saturation, lightness);
                Some(Color::new(r as f32, g as f32, b as f32, alpha))
            }
            _ => None,
        };
    }
    if lower == "transparent" {
        return Some(Color::TRANSPARENT);
    }
    let index = NAMED_COLOURS.binary_search_by_key(&lower.as_str(), |&(name, _)| name).ok()?;
    let value = NAMED_COLOURS[index].1;
    Some(Color::rgb8((value >> 16) as u8, (value >> 8) as u8, value as u8))
}

fn hsl(hue: f64, saturation: f64, lightness: f64) -> (f64, f64, f64) {
    let (s, l) = (saturation.clamp(0.0, 1.0), lightness.clamp(0.0, 1.0));
    let h = hue.rem_euclid(360.0) / 60.0;
    let chroma = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = chroma * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let m = l - chroma / 2.0;
    (r + m, g + m, b + m)
}

/// Parses a `points` attribute into pairs.
pub fn points(text: &str) -> Vec<Point> {
    numbers(text).chunks_exact(2).map(|p| Point::new(p[0], p[1])).collect()
}

/// The CSS named colours, sorted by name for binary search.
const NAMED_COLOURS: &[(&str, u32)] = &[
    ("aliceblue", 0xF0F8FF),
    ("antiquewhite", 0xFAEBD7),
    ("aqua", 0x00FFFF),
    ("aquamarine", 0x7FFFD4),
    ("azure", 0xF0FFFF),
    ("beige", 0xF5F5DC),
    ("bisque", 0xFFE4C4),
    ("black", 0x000000),
    ("blanchedalmond", 0xFFEBCD),
    ("blue", 0x0000FF),
    ("blueviolet", 0x8A2BE2),
    ("brown", 0xA52A2A),
    ("burlywood", 0xDEB887),
    ("cadetblue", 0x5F9EA0),
    ("chartreuse", 0x7FFF00),
    ("chocolate", 0xD2691E),
    ("coral", 0xFF7F50),
    ("cornflowerblue", 0x6495ED),
    ("cornsilk", 0xFFF8DC),
    ("crimson", 0xDC143C),
    ("cyan", 0x00FFFF),
    ("darkblue", 0x00008B),
    ("darkcyan", 0x008B8B),
    ("darkgoldenrod", 0xB8860B),
    ("darkgray", 0xA9A9A9),
    ("darkgreen", 0x006400),
    ("darkgrey", 0xA9A9A9),
    ("darkkhaki", 0xBDB76B),
    ("darkmagenta", 0x8B008B),
    ("darkolivegreen", 0x556B2F),
    ("darkorange", 0xFF8C00),
    ("darkorchid", 0x9932CC),
    ("darkred", 0x8B0000),
    ("darksalmon", 0xE9967A),
    ("darkseagreen", 0x8FBC8F),
    ("darkslateblue", 0x483D8B),
    ("darkslategray", 0x2F4F4F),
    ("darkslategrey", 0x2F4F4F),
    ("darkturquoise", 0x00CED1),
    ("darkviolet", 0x9400D3),
    ("deeppink", 0xFF1493),
    ("deepskyblue", 0x00BFFF),
    ("dimgray", 0x696969),
    ("dimgrey", 0x696969),
    ("dodgerblue", 0x1E90FF),
    ("firebrick", 0xB22222),
    ("floralwhite", 0xFFFAF0),
    ("forestgreen", 0x228B22),
    ("fuchsia", 0xFF00FF),
    ("gainsboro", 0xDCDCDC),
    ("ghostwhite", 0xF8F8FF),
    ("gold", 0xFFD700),
    ("goldenrod", 0xDAA520),
    ("gray", 0x808080),
    ("green", 0x008000),
    ("greenyellow", 0xADFF2F),
    ("grey", 0x808080),
    ("honeydew", 0xF0FFF0),
    ("hotpink", 0xFF69B4),
    ("indianred", 0xCD5C5C),
    ("indigo", 0x4B0082),
    ("ivory", 0xFFFFF0),
    ("khaki", 0xF0E68C),
    ("lavender", 0xE6E6FA),
    ("lavenderblush", 0xFFF0F5),
    ("lawngreen", 0x7CFC00),
    ("lemonchiffon", 0xFFFACD),
    ("lightblue", 0xADD8E6),
    ("lightcoral", 0xF08080),
    ("lightcyan", 0xE0FFFF),
    ("lightgoldenrodyellow", 0xFAFAD2),
    ("lightgray", 0xD3D3D3),
    ("lightgreen", 0x90EE90),
    ("lightgrey", 0xD3D3D3),
    ("lightpink", 0xFFB6C1),
    ("lightsalmon", 0xFFA07A),
    ("lightseagreen", 0x20B2AA),
    ("lightskyblue", 0x87CEFA),
    ("lightslategray", 0x778899),
    ("lightslategrey", 0x778899),
    ("lightsteelblue", 0xB0C4DE),
    ("lightyellow", 0xFFFFE0),
    ("lime", 0x00FF00),
    ("limegreen", 0x32CD32),
    ("linen", 0xFAF0E6),
    ("magenta", 0xFF00FF),
    ("maroon", 0x800000),
    ("mediumaquamarine", 0x66CDAA),
    ("mediumblue", 0x0000CD),
    ("mediumorchid", 0xBA55D3),
    ("mediumpurple", 0x9370DB),
    ("mediumseagreen", 0x3CB371),
    ("mediumslateblue", 0x7B68EE),
    ("mediumspringgreen", 0x00FA9A),
    ("mediumturquoise", 0x48D1CC),
    ("mediumvioletred", 0xC71585),
    ("midnightblue", 0x191970),
    ("mintcream", 0xF5FFFA),
    ("mistyrose", 0xFFE4E1),
    ("moccasin", 0xFFE4B5),
    ("navajowhite", 0xFFDEAD),
    ("navy", 0x000080),
    ("oldlace", 0xFDF5E6),
    ("olive", 0x808000),
    ("olivedrab", 0x6B8E23),
    ("orange", 0xFFA500),
    ("orangered", 0xFF4500),
    ("orchid", 0xDA70D6),
    ("palegoldenrod", 0xEEE8AA),
    ("palegreen", 0x98FB98),
    ("paleturquoise", 0xAFEEEE),
    ("palevioletred", 0xDB7093),
    ("papayawhip", 0xFFEFD5),
    ("peachpuff", 0xFFDAB9),
    ("peru", 0xCD853F),
    ("pink", 0xFFC0CB),
    ("plum", 0xDDA0DD),
    ("powderblue", 0xB0E0E6),
    ("purple", 0x800080),
    ("rebeccapurple", 0x663399),
    ("red", 0xFF0000),
    ("rosybrown", 0xBC8F8F),
    ("royalblue", 0x4169E1),
    ("saddlebrown", 0x8B4513),
    ("salmon", 0xFA8072),
    ("sandybrown", 0xF4A460),
    ("seagreen", 0x2E8B57),
    ("seashell", 0xFFF5EE),
    ("sienna", 0xA0522D),
    ("silver", 0xC0C0C0),
    ("skyblue", 0x87CEEB),
    ("slateblue", 0x6A5ACD),
    ("slategray", 0x708090),
    ("slategrey", 0x708090),
    ("snow", 0xFFFAFA),
    ("springgreen", 0x00FF7F),
    ("steelblue", 0x4682B4),
    ("tan", 0xD2B48C),
    ("teal", 0x008080),
    ("thistle", 0xD8BFD8),
    ("tomato", 0xFF6347),
    ("turquoise", 0x40E0D0),
    ("violet", 0xEE82EE),
    ("wheat", 0xF5DEB3),
    ("white", 0xFFFFFF),
    ("whitesmoke", 0xF5F5F5),
    ("yellow", 0xFFFF00),
    ("yellowgreen", 0x9ACD32),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_colours() {
        assert_eq!(color("#f00"), Some(Color::rgb8(255, 0, 0)));
        assert_eq!(color("rgb(0, 128, 255)"), Some(Color::rgb8(0, 128, 255)));
        assert_eq!(color("SteelBlue"), Some(Color::rgb8(0x46, 0x82, 0xB4)));
        assert!(NAMED_COLOURS.windows(2).all(|w| w[0].0 < w[1].0));
        let half = color("rgba(255,0,0,0.5)").unwrap();
        assert_eq!(half.a, 0.5);
    }

    #[test]
    fn parses_compact_numbers() {
        assert_eq!(numbers("10-20.5.5e1,3"), vec![10.0, -20.5, 5.0, 3.0]);
    }

    #[test]
    fn rotation_about_a_point_keeps_that_point() {
        let t = transform("rotate(90 10 10)").unwrap();
        let p = t.apply(Point::new(10.0, 10.0));
        assert!((p.x - 10.0).abs() < 1e-9 && (p.y - 10.0).abs() < 1e-9);
    }

    #[test]
    fn view_box_is_centred() {
        let t =
            fit_view_box(Rect::new(0.0, 0.0, 10.0, 10.0), Rect::new(0.0, 0.0, 200.0, 100.0), "");
        assert_eq!(t.apply(Point::new(0.0, 0.0)), Point::new(50.0, 0.0));
    }
}
