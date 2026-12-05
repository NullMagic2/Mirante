//! Module: mirante_vector::raster
//! Purpose: Turns closed polylines in device pixels into anti-aliased coverage.
//! Created: 2026-12-05
//! Architecture: A sparse scanline rasterizer: each pixel row is sampled on
//! SUBSAMPLES lines, crossings are sorted and walked with the fill rule, and
//! span ends add exact fractional coverage. Rows reach the caller as spans.

use crate::path::Polyline;

/// Sample lines per pixel row; 16 gives smooth near-horizontal edges.
const SUBSAMPLES: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FillRule {
    #[default]
    NonZero,
    EvenOdd,
}

struct Edge {
    top: f64,
    bottom: f64,
    x_at_top: f64,
    slope: f64,
    winding: i32,
}

/// Coverage in 0..=1 for every pixel a shape touches, row by row.
/// `span(y, x, coverage)` receives `coverage[i]` for pixel `(x + i, y)`.
pub fn rasterize(
    polylines: &[Polyline],
    rule: FillRule,
    width: usize,
    height: usize,
    mut span: impl FnMut(usize, usize, &[f32]),
) {
    let mut edges = build_edges(polylines, height as f64);
    if edges.is_empty() || width == 0 {
        return;
    }
    edges.sort_by(|a, b| a.top.total_cmp(&b.top));
    let first_row = edges[0].top.floor().max(0.0) as usize;
    let last_row = edges.iter().map(|e| e.bottom).fold(0.0, f64::max).ceil().min(height as f64);

    let mut direct = vec![0.0_f32; width + 1];
    let mut running = vec![0.0_f32; width + 2];
    let mut coverage = vec![0.0_f32; width];
    let mut active: Vec<usize> = Vec::new();
    let mut crossings: Vec<(f64, i32)> = Vec::new();
    let mut next_edge = 0;
    let weight = 1.0 / SUBSAMPLES as f32;

    for row in first_row..last_row as usize {
        let (mut min_x, mut max_x) = (width, 0);
        for sample in 0..SUBSAMPLES {
            let y = row as f64 + (sample as f64 + 0.5) / SUBSAMPLES as f64;
            while next_edge < edges.len() && edges[next_edge].top <= y {
                active.push(next_edge);
                next_edge += 1;
            }
            active.retain(|&e| edges[e].bottom > y);
            crossings.clear();
            for &e in &active {
                let edge = &edges[e];
                if edge.top <= y {
                    crossings.push((edge.x_at_top + (y - edge.top) * edge.slope, edge.winding));
                }
            }
            crossings.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut winding = 0;
            let mut start = 0.0;
            for &(x, direction) in &crossings {
                let was_inside = inside(winding, rule);
                winding += direction;
                match (was_inside, inside(winding, rule)) {
                    (false, true) => start = x,
                    (true, false) => {
                        let added = add_span(&mut direct, &mut running, width, start, x, weight);
                        if let Some((first, last)) = added {
                            min_x = min_x.min(first);
                            max_x = max_x.max(last);
                        }
                    }
                    _ => {}
                }
            }
        }
        if min_x > max_x {
            continue;
        }
        let end = (max_x + 1).min(width);
        let mut run = 0.0;
        for x in min_x..end {
            run += running[x];
            coverage[x] = (direct[x] + run).clamp(0.0, 1.0);
        }
        span(row, min_x, &coverage[min_x..end]);
        direct[min_x..=end.min(width)].fill(0.0);
        running[min_x..=end + 1].fill(0.0);
    }
}

fn inside(winding: i32, rule: FillRule) -> bool {
    match rule {
        FillRule::NonZero => winding != 0,
        FillRule::EvenOdd => winding % 2 != 0,
    }
}

/// Adds coverage for the interval [from, to) and returns the pixels it touched.
fn add_span(
    direct: &mut [f32],
    running: &mut [f32],
    width: usize,
    from: f64,
    to: f64,
    weight: f32,
) -> Option<(usize, usize)> {
    let (from, to) = (from.max(0.0), to.min(width as f64));
    if to <= from {
        return None;
    }
    let (first, last) = (from.floor() as usize, (to.floor() as usize).min(width));
    if first == last {
        direct[first] += (to - from) as f32 * weight;
        return Some((first, first));
    }
    direct[first] += (first as f64 + 1.0 - from) as f32 * weight;
    running[first + 1] += weight;
    running[last] -= weight;
    if last < width {
        direct[last] += (to - last as f64) as f32 * weight;
    }
    Some((first, last.min(width - 1)))
}

fn build_edges(polylines: &[Polyline], height: f64) -> Vec<Edge> {
    let mut edges = Vec::new();
    for line in polylines {
        let points = &line.points;
        for (i, &from) in points.iter().enumerate() {
            let to = points[(i + 1) % points.len()];
            if from.y == to.y || !(from.y.is_finite() && to.y.is_finite()) {
                continue;
            }
            if !(from.x.is_finite() && to.x.is_finite()) {
                continue;
            }
            let (upper, lower, winding) =
                if from.y < to.y { (from, to, 1) } else { (to, from, -1) };
            if lower.y <= 0.0 || upper.y >= height {
                continue;
            }
            let slope = (lower.x - upper.x) / (lower.y - upper.y);
            edges.push(Edge { top: upper.y, bottom: lower.y, x_at_top: upper.x, slope, winding });
        }
    }
    edges
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::Point;

    fn square(x0: f64, y0: f64, x1: f64, y1: f64, clockwise: bool) -> Polyline {
        let mut points =
            vec![Point::new(x0, y0), Point::new(x1, y0), Point::new(x1, y1), Point::new(x0, y1)];
        if !clockwise {
            points.reverse();
        }
        Polyline { points, closed: true }
    }

    fn coverage_map(lines: &[Polyline], rule: FillRule, size: usize) -> Vec<f32> {
        let mut map = vec![0.0; size * size];
        rasterize(lines, rule, size, size, |y, x, row| {
            map[y * size + x..y * size + x + row.len()].copy_from_slice(row);
        });
        map
    }

    #[test]
    fn half_pixel_edge_gives_half_coverage() {
        let map = coverage_map(&[square(1.5, 1.0, 3.0, 3.0, true)], FillRule::NonZero, 4);
        assert!((map[4 + 1] - 0.5).abs() < 1e-6);
        assert!((map[4 + 2] - 1.0).abs() < 1e-6);
        assert_eq!(map[4 + 3], 0.0);
    }

    #[test]
    fn even_odd_punches_a_hole() {
        let lines = [square(0.0, 0.0, 6.0, 6.0, true), square(2.0, 2.0, 4.0, 4.0, true)];
        assert_eq!(coverage_map(&lines, FillRule::EvenOdd, 6)[3 * 6 + 3], 0.0);
        assert_eq!(coverage_map(&lines, FillRule::NonZero, 6)[3 * 6 + 3], 1.0);
        // Opposite winding cancels under the non-zero rule.
        let hole = [square(0.0, 0.0, 6.0, 6.0, true), square(2.0, 2.0, 4.0, 4.0, false)];
        assert_eq!(coverage_map(&hole, FillRule::NonZero, 6)[3 * 6 + 3], 0.0);
    }

    #[test]
    fn shapes_off_canvas_are_clipped() {
        let map = coverage_map(&[square(-10.0, -10.0, 20.0, 2.0, true)], FillRule::NonZero, 4);
        assert_eq!(map[0], 1.0);
        assert_eq!(map[3 * 4], 0.0);
    }
}
