//! Module: mirante_format_webp::vp8::filter
//! Purpose: The VP8 loop filter, which smooths block edges after decoding.
//! Created: 2026-12-07
//! Architecture: Ported from libwebp's dsp/dec.c (BSD-3-Clause). The whole
//! frame is reconstructed first, then filtered macroblock by macroblock in
//! raster order; intra prediction always saw unfiltered pixels, so this
//! matches libwebp's row-delayed filtering.

/// Per-macroblock filter settings.
#[derive(Clone, Copy, Default)]
pub struct FilterInfo {
    /// Edge limit; 0 turns filtering off for the macroblock.
    pub limit: u8,
    pub interior_limit: u8,
    /// Whether the edges between the 4x4 blocks inside are filtered too.
    pub inner: bool,
    pub hev_threshold: u8,
}

/// One plane being filtered.
pub struct Plane<'a> {
    pub data: &'a mut [u8],
    pub stride: usize,
}

fn sclip1(value: i32) -> i32 {
    value.clamp(-128, 127)
}

fn sclip2(value: i32) -> i32 {
    value.clamp(-16, 15)
}

fn clip1(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

/// Four pixels on each side of an edge: index `p` is the first pixel past
/// it, `step` moves across it.
struct Edge<'a> {
    data: &'a mut [u8],
    p: usize,
    step: usize,
}

impl Edge<'_> {
    fn at(&self, offset: isize) -> i32 {
        i32::from(self.data[self.p.wrapping_add_signed(offset * self.step as isize)])
    }

    fn set(&mut self, offset: isize, value: u8) {
        self.data[self.p.wrapping_add_signed(offset * self.step as isize)] = value;
    }

    fn needs_filter(&self, threshold: i32) -> bool {
        let (p1, p0, q0, q1) = (self.at(-2), self.at(-1), self.at(0), self.at(1));
        4 * (p0 - q0).abs() + (p1 - q1).abs() <= threshold
    }

    fn needs_filter2(&self, threshold: i32, interior: i32) -> bool {
        if !self.needs_filter(threshold) {
            return false;
        }
        let v: [i32; 8] = std::array::from_fn(|i| self.at(i as isize - 4));
        // p3 p2 p1 p0 | q0 q1 q2 q3
        (v[0] - v[1]).abs() <= interior
            && (v[1] - v[2]).abs() <= interior
            && (v[2] - v[3]).abs() <= interior
            && (v[7] - v[6]).abs() <= interior
            && (v[6] - v[5]).abs() <= interior
            && (v[5] - v[4]).abs() <= interior
    }

    fn high_edge_variance(&self, threshold: i32) -> bool {
        let (p1, p0, q0, q1) = (self.at(-2), self.at(-1), self.at(0), self.at(1));
        (p1 - p0).abs() > threshold || (q1 - q0).abs() > threshold
    }

    fn filter2(&mut self) {
        let (p1, p0, q0, q1) = (self.at(-2), self.at(-1), self.at(0), self.at(1));
        let a = 3 * (q0 - p0) + sclip1(p1 - q1);
        let a1 = sclip2((a + 4) >> 3);
        let a2 = sclip2((a + 3) >> 3);
        self.set(-1, clip1(p0 + a2));
        self.set(0, clip1(q0 - a1));
    }

    fn filter4(&mut self) {
        let (p1, p0, q0, q1) = (self.at(-2), self.at(-1), self.at(0), self.at(1));
        let a = 3 * (q0 - p0);
        let a1 = sclip2((a + 4) >> 3);
        let a2 = sclip2((a + 3) >> 3);
        let a3 = (a1 + 1) >> 1;
        self.set(-2, clip1(p1 + a3));
        self.set(-1, clip1(p0 + a2));
        self.set(0, clip1(q0 - a1));
        self.set(1, clip1(q1 - a3));
    }

    fn filter6(&mut self) {
        let (p2, p1, p0) = (self.at(-3), self.at(-2), self.at(-1));
        let (q0, q1, q2) = (self.at(0), self.at(1), self.at(2));
        let a = sclip1(3 * (q0 - p0) + sclip1(p1 - q1));
        let a1 = (27 * a + 63) >> 7;
        let a2 = (18 * a + 63) >> 7;
        let a3 = (9 * a + 63) >> 7;
        self.set(-3, clip1(p2 + a3));
        self.set(-2, clip1(p1 + a2));
        self.set(-1, clip1(p0 + a1));
        self.set(0, clip1(q0 - a1));
        self.set(1, clip1(q1 - a2));
        self.set(2, clip1(q2 - a3));
    }
}

/// Which way an edge runs relative to the pixels it separates.
#[derive(Clone, Copy)]
enum Direction {
    /// A vertical edge between horizontally adjacent pixels.
    Vertical,
    /// A horizontal edge between vertically adjacent pixels.
    Horizontal,
}

/// Filters `length` pixels along an edge starting at `start`.
fn edge_loop(
    plane: &mut Plane<'_>,
    start: usize,
    direction: Direction,
    length: usize,
    mut filter: impl FnMut(&mut Edge<'_>),
) {
    let (step, along) = match direction {
        Direction::Vertical => (1, plane.stride),
        Direction::Horizontal => (plane.stride, 1),
    };
    for i in 0..length {
        let mut edge = Edge { data: plane.data, p: start + i * along, step };
        filter(&mut edge);
    }
}

fn simple_edge(plane: &mut Plane<'_>, start: usize, direction: Direction, limit: i32) {
    let threshold = 2 * limit + 1;
    edge_loop(plane, start, direction, 16, |edge| {
        if edge.needs_filter(threshold) {
            edge.filter2();
        }
    });
}

/// The normal filter on a macroblock edge (`outer`) or an inner edge.
#[allow(clippy::too_many_arguments, reason = "mirrors libwebp's FilterLoop26/24")]
fn normal_edge(
    plane: &mut Plane<'_>,
    start: usize,
    direction: Direction,
    length: usize,
    limit: i32,
    interior: i32,
    hev: i32,
    outer: bool,
) {
    let threshold = 2 * limit + 1;
    edge_loop(plane, start, direction, length, |edge| {
        if edge.needs_filter2(threshold, interior) {
            if edge.high_edge_variance(hev) {
                edge.filter2();
            } else if outer {
                edge.filter6();
            } else {
                edge.filter4();
            }
        }
    });
}

/// Filters one macroblock with the simple filter, which touches luma only.
pub fn simple_macroblock(luma: &mut Plane<'_>, mb_x: usize, mb_y: usize, info: FilterInfo) {
    let origin = mb_y * 16 * luma.stride + mb_x * 16;
    let limit = i32::from(info.limit);
    if mb_x > 0 {
        simple_edge(luma, origin, Direction::Vertical, limit + 4);
    }
    if info.inner {
        for k in 1..4 {
            simple_edge(luma, origin + 4 * k, Direction::Vertical, limit);
        }
    }
    if mb_y > 0 {
        simple_edge(luma, origin, Direction::Horizontal, limit + 4);
    }
    if info.inner {
        for k in 1..4 {
            simple_edge(luma, origin + 4 * k * luma.stride, Direction::Horizontal, limit);
        }
    }
}

/// Filters one macroblock with the normal filter: luma and both chroma planes.
pub fn normal_macroblock(planes: &mut [Plane<'_>; 3], mb_x: usize, mb_y: usize, info: FilterInfo) {
    let limit = i32::from(info.limit);
    let interior = i32::from(info.interior_limit);
    let hev = i32::from(info.hev_threshold);
    let [luma, u, v] = planes;
    let y_origin = mb_y * 16 * luma.stride + mb_x * 16;
    let uv_origin = mb_y * 8 * u.stride + mb_x * 8;
    let uv_stride = u.stride;
    if mb_x > 0 {
        normal_edge(luma, y_origin, Direction::Vertical, 16, limit + 4, interior, hev, true);
        for chroma in [&mut *u, &mut *v] {
            normal_edge(chroma, uv_origin, Direction::Vertical, 8, limit + 4, interior, hev, true);
        }
    }
    if info.inner {
        for k in 1..4 {
            let start = y_origin + 4 * k;
            normal_edge(luma, start, Direction::Vertical, 16, limit, interior, hev, false);
        }
        for chroma in [&mut *u, &mut *v] {
            let start = uv_origin + 4;
            normal_edge(chroma, start, Direction::Vertical, 8, limit, interior, hev, false);
        }
    }
    if mb_y > 0 {
        normal_edge(luma, y_origin, Direction::Horizontal, 16, limit + 4, interior, hev, true);
        for chroma in [&mut *u, &mut *v] {
            let start = uv_origin;
            normal_edge(chroma, start, Direction::Horizontal, 8, limit + 4, interior, hev, true);
        }
    }
    if info.inner {
        for k in 1..4 {
            let start = y_origin + 4 * k * luma.stride;
            normal_edge(luma, start, Direction::Horizontal, 16, limit, interior, hev, false);
        }
        for chroma in [&mut *u, &mut *v] {
            let start = uv_origin + 4 * uv_stride;
            normal_edge(chroma, start, Direction::Horizontal, 8, limit, interior, hev, false);
        }
    }
}
