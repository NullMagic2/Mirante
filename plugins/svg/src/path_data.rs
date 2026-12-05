//! Module: mirante_format_svg::path_data
//! Purpose: Parses the `d` attribute of `<path>` into a Path.
//! Created: 2026-12-05
//! Architecture: Follows SVG's error rule: drawing stops at the first bad
//! command and everything before it is kept.

use crate::values::take_number;
use mirante_vector::{Path, Point};

/// Arc flags may be written without separators ("a1 1 0 01 5 5").
fn take_flag(text: &str) -> Option<(bool, &str)> {
    let text = text.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
    match text.as_bytes().first()? {
        b'0' => Some((false, &text[1..])),
        b'1' => Some((true, &text[1..])),
        _ => None,
    }
}

pub fn parse(d: &str) -> Path {
    let mut path = Path::new();
    let mut rest = d;
    let mut command = b' ';
    // Reflected control points for S/T commands.
    let mut last_cubic: Option<Point> = None;
    let mut last_quad: Option<Point> = None;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        let Some(&next) = rest.as_bytes().first() else { break };
        if next.is_ascii_alphabetic() {
            command = next;
            rest = &rest[1..];
        } else if command == b' ' {
            break;
        }
        let relative = command.is_ascii_lowercase();
        let origin = if relative { path.current() } else { Point::default() };
        let numbers = |count: usize, input: &mut &str| -> Option<Vec<f64>> {
            let mut values = Vec::with_capacity(count);
            for _ in 0..count {
                let (value, after) = take_number(input)?;
                values.push(value);
                *input = after;
            }
            Some(values)
        };
        let point = |x: f64, y: f64| Point::new(origin.x + x, origin.y + y);
        let (mut cubic, mut quad) = (None, None);
        match command.to_ascii_uppercase() {
            b'M' => {
                let Some(v) = numbers(2, &mut rest) else { break };
                path.move_to(point(v[0], v[1]));
                // Further pairs after a moveto are implicit linetos.
                command = if relative { b'l' } else { b'L' };
            }
            b'L' => {
                let Some(v) = numbers(2, &mut rest) else { break };
                path.line_to(point(v[0], v[1]));
            }
            b'H' => {
                let Some(v) = numbers(1, &mut rest) else { break };
                let x = if relative { path.current().x + v[0] } else { v[0] };
                path.line_to(Point::new(x, path.current().y));
            }
            b'V' => {
                let Some(v) = numbers(1, &mut rest) else { break };
                let y = if relative { path.current().y + v[0] } else { v[0] };
                path.line_to(Point::new(path.current().x, y));
            }
            b'C' => {
                let Some(v) = numbers(6, &mut rest) else { break };
                let (c2, end) = (point(v[2], v[3]), point(v[4], v[5]));
                path.cubic_to(point(v[0], v[1]), c2, end);
                cubic = Some(c2);
            }
            b'S' => {
                let Some(v) = numbers(4, &mut rest) else { break };
                let current = path.current();
                let c1 = last_cubic.map_or(current, |c| current * 2.0 - c);
                let (c2, end) = (point(v[0], v[1]), point(v[2], v[3]));
                path.cubic_to(c1, c2, end);
                cubic = Some(c2);
            }
            b'Q' => {
                let Some(v) = numbers(4, &mut rest) else { break };
                let c = point(v[0], v[1]);
                path.quad_to(c, point(v[2], v[3]));
                quad = Some(c);
            }
            b'T' => {
                let Some(v) = numbers(2, &mut rest) else { break };
                let current = path.current();
                let c = last_quad.map_or(current, |q| current * 2.0 - q);
                path.quad_to(c, point(v[0], v[1]));
                quad = Some(c);
            }
            b'A' => {
                let Some(radii) = numbers(3, &mut rest) else { break };
                let Some((large, after)) = take_flag(rest) else { break };
                let Some((sweep, after)) = take_flag(after) else { break };
                rest = after;
                let Some(end) = numbers(2, &mut rest) else { break };
                path.arc_to((radii[0], radii[1]), radii[2], large, sweep, point(end[0], end[1]));
            }
            b'Z' => path.close(),
            _ => break,
        }
        (last_cubic, last_quad) = (cubic, quad);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use mirante_vector::Segment;

    #[test]
    fn implicit_lineto_after_relative_moveto() {
        let path = parse("m10 10 5 0 0 5z");
        assert_eq!(
            path.segments(),
            &[
                Segment::MoveTo(Point::new(10.0, 10.0)),
                Segment::LineTo(Point::new(15.0, 10.0)),
                Segment::LineTo(Point::new(15.0, 15.0)),
                Segment::Close,
            ]
        );
    }

    #[test]
    fn keeps_everything_before_an_error() {
        assert_eq!(parse("M0 0 L10 10 L oops").segments().len(), 2);
    }

    #[test]
    fn compact_arc_flags() {
        let path = parse("M0 0a5 5 0 105 5");
        assert_eq!(path.current(), Point::new(5.0, 5.0));
    }
}
