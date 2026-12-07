//! Module: mirante_format_webp::lossless::transform
//! Purpose: Applies and undoes the four VP8L image transforms.
//! Created: 2026-12-07
//! Architecture: Each transform works on the whole image in one pass; the
//! predictor, cross-colour and subtract-green transforms rewrite the pixels in
//! place, colour indexing expands bundled indices into a new buffer. The encoder
//! uses the same predictors and channel arithmetic through the forward helpers.
//! Arithmetic follows libwebp's dsp/lossless.c exactly; ported from libwebp
//! (BSD-3-Clause).

pub const ARGB_BLACK: u32 = 0xff00_0000;
/// Predictor modes 0 to 13 are defined; 14 and 15 decode like mode 0.
pub const NUM_PREDICTOR_MODES: u32 = 14;

pub enum Transform {
    Predictor {
        bits: u32,
        width: usize,
        modes: Vec<u32>,
    },
    CrossColor {
        bits: u32,
        width: usize,
        multipliers: Vec<u32>,
    },
    SubtractGreen,
    /// `palette` always holds every value a bundled index can take (256, 16, 4 or
    /// 2 entries), padded with transparent black.
    ColorIndexing {
        bits: u32,
        width: usize,
        palette: Vec<u32>,
    },
}

pub fn subsample_size(size: usize, bits: u32) -> usize {
    (size + (1 << bits) - 1) >> bits
}

impl Transform {
    /// Undoes the transform on `pixels`, `height` rows of the width the transform
    /// produced, and returns rows of the width it was applied to.
    pub fn apply_inverse(&self, mut pixels: Vec<u32>, height: usize) -> Vec<u32> {
        match self {
            Self::Predictor { bits, width, modes } => {
                add_predictions(&mut pixels, *width, height, *bits, modes);
                pixels
            }
            Self::CrossColor { bits, width, multipliers } => {
                undo_cross_color(&mut pixels, *width, *bits, multipliers);
                pixels
            }
            Self::SubtractGreen => {
                pixels.iter_mut().for_each(|pixel| *pixel = add_green(*pixel));
                pixels
            }
            Self::ColorIndexing { bits, width, palette } => {
                expand_indices(&pixels, *width, height, *bits, palette)
            }
        }
    }
}

/// Per-channel sum modulo 256.
pub fn add_pixels(a: u32, b: u32) -> u32 {
    let alpha_green = (a & 0xff00_ff00).wrapping_add(b & 0xff00_ff00);
    let red_blue = (a & 0x00ff_00ff).wrapping_add(b & 0x00ff_00ff);
    (alpha_green & 0xff00_ff00) | (red_blue & 0x00ff_00ff)
}

/// Per-channel difference modulo 256.
pub fn sub_pixels(a: u32, b: u32) -> u32 {
    // The added bytes absorb the borrows between channels.
    let alpha_green = (0x00ff_00ff + (a & 0xff00_ff00)).wrapping_sub(b & 0xff00_ff00);
    let red_blue = (0xff00_ff00 + (a & 0x00ff_00ff)).wrapping_sub(b & 0x00ff_00ff);
    (alpha_green & 0xff00_ff00) | (red_blue & 0x00ff_00ff)
}

fn average2(a: u32, b: u32) -> u32 {
    (((a ^ b) & 0xfefe_fefe) >> 1) + (a & b)
}

fn channel(pixel: u32, shift: u32) -> i32 {
    ((pixel >> shift) & 0xff) as i32
}

fn clip255(value: i32) -> u32 {
    value.clamp(0, 255) as u32
}

fn map_channels(f: impl Fn(u32) -> u32) -> u32 {
    (f(24) << 24) | (f(16) << 16) | (f(8) << 8) | f(0)
}

/// Picks whichever of `left` and `top` is closer to the gradient estimate.
fn select(top: u32, left: u32, top_left: u32) -> u32 {
    let distance: i32 = [24, 16, 8, 0]
        .iter()
        .map(|&shift| {
            let (a, b, c) = (channel(top, shift), channel(left, shift), channel(top_left, shift));
            (b - c).abs() - (a - c).abs()
        })
        .sum();
    if distance <= 0 { top } else { left }
}

fn clamped_add_subtract_full(left: u32, top: u32, top_left: u32) -> u32 {
    map_channels(|shift| {
        clip255(channel(left, shift) + channel(top, shift) - channel(top_left, shift))
    })
}

fn clamped_add_subtract_half(left: u32, top: u32, top_left: u32) -> u32 {
    let average = average2(left, top);
    map_channels(|shift| {
        let a = channel(average, shift);
        // Division truncates towards zero, as in C.
        clip255(a + (a - channel(top_left, shift)) / 2)
    })
}

/// A loop over pixels that needs the prediction of one mode at index `i` from
/// the pixels already known; generic so each predictor is inlined into its loop.
pub trait PredictorLoop {
    fn run(&mut self, predict: impl Fn(&[u32], usize) -> u32);
}

/// Runs `body` with the predictor of `mode`, valid for x >= 1 on rows other than
/// the first (top-right of the last column is the first pixel of the current row).
pub fn with_predictor(mode: u32, width: usize, body: &mut impl PredictorLoop) {
    let w = width;
    match mode {
        1 => body.run(|p, i| p[i - 1]),
        2 => body.run(|p, i| p[i - w]),
        3 => body.run(|p, i| p[i - w + 1]),
        4 => body.run(|p, i| p[i - w - 1]),
        5 => body.run(|p, i| average2(average2(p[i - 1], p[i - w + 1]), p[i - w])),
        6 => body.run(|p, i| average2(p[i - 1], p[i - w - 1])),
        7 => body.run(|p, i| average2(p[i - 1], p[i - w])),
        8 => body.run(|p, i| average2(p[i - w - 1], p[i - w])),
        9 => body.run(|p, i| average2(p[i - w], p[i - w + 1])),
        10 => body.run(|p, i| {
            average2(average2(p[i - 1], p[i - w - 1]), average2(p[i - w], p[i - w + 1]))
        }),
        11 => body.run(|p, i| select(p[i - w], p[i - 1], p[i - w - 1])),
        12 => body.run(|p, i| clamped_add_subtract_full(p[i - 1], p[i - w], p[i - w - 1])),
        13 => body.run(|p, i| clamped_add_subtract_half(p[i - 1], p[i - w], p[i - w - 1])),
        _ => body.run(|_, _| ARGB_BLACK),
    }
}

/// Adds each pixel's prediction to its residual, in place.
struct AddPredictions<'a> {
    pixels: &'a mut [u32],
    start: usize,
    end: usize,
}

impl PredictorLoop for AddPredictions<'_> {
    fn run(&mut self, predict: impl Fn(&[u32], usize) -> u32) {
        for i in self.start..self.end {
            let prediction = predict(self.pixels, i);
            self.pixels[i] = add_pixels(self.pixels[i], prediction);
        }
    }
}

/// Subtracts each pixel's prediction, writing the residuals to a separate buffer
/// so later predictions still see the original pixels.
struct SubtractPredictions<'a> {
    pixels: &'a [u32],
    start: usize,
    residuals: &'a mut [u32],
}

impl PredictorLoop for SubtractPredictions<'_> {
    fn run(&mut self, predict: impl Fn(&[u32], usize) -> u32) {
        for (offset, residual) in self.residuals.iter_mut().enumerate() {
            let i = self.start + offset;
            *residual = sub_pixels(self.pixels[i], predict(self.pixels, i));
        }
    }
}

/// Writes to `residuals` the residuals of row `y` from column `x` on, under
/// `mode`, including the fixed predictors of the first row and column.
pub fn predict_residuals(
    pixels: &[u32],
    width: usize,
    y: usize,
    mut x: usize,
    mode: u32,
    mut residuals: &mut [u32],
) {
    let row = y * width;
    if x == 0 && !residuals.is_empty() {
        let prediction = if y == 0 { ARGB_BLACK } else { pixels[row - width] };
        residuals[0] = sub_pixels(pixels[row], prediction);
        residuals = &mut residuals[1..];
        x = 1;
    }
    let start = row + x;
    if y == 0 {
        for (offset, residual) in residuals.iter_mut().enumerate() {
            *residual = sub_pixels(pixels[start + offset], pixels[start + offset - 1]);
        }
    } else {
        with_predictor(mode, width, &mut SubtractPredictions { pixels, start, residuals });
    }
}

fn add_predictions(pixels: &mut [u32], width: usize, height: usize, bits: u32, modes: &[u32]) {
    if width == 0 || height == 0 {
        return;
    }
    // The first row predicts from the left, its first pixel from black.
    pixels[0] = add_pixels(pixels[0], ARGB_BLACK);
    for x in 1..width {
        pixels[x] = add_pixels(pixels[x], pixels[x - 1]);
    }
    let tiles_per_row = subsample_size(width, bits);
    let tile_width = 1usize << bits;
    for y in 1..height {
        let row = y * width;
        // The first column predicts from the top.
        pixels[row] = add_pixels(pixels[row], pixels[row - width]);
        let tile_row = &modes[(y >> bits) * tiles_per_row..][..tiles_per_row];
        let mut x = 1;
        while x < width {
            let x_end = ((x & !(tile_width - 1)) + tile_width).min(width);
            let mode = (tile_row[x >> bits] >> 8) & 0xf;
            let mut run = AddPredictions { pixels: &mut *pixels, start: row + x, end: row + x_end };
            with_predictor(mode, width, &mut run);
            x = x_end;
        }
    }
}

fn color_delta(predictor: u8, color: u8) -> i32 {
    (i32::from(predictor as i8) * i32::from(color as i8)) >> 5
}

fn undo_cross_color(pixels: &mut [u32], width: usize, bits: u32, multipliers: &[u32]) {
    let tiles_per_row = subsample_size(width, bits);
    for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
        let tile_row = &multipliers[(y >> bits) * tiles_per_row..][..tiles_per_row];
        for (x, pixel) in row.iter_mut().enumerate() {
            let code = tile_row[x >> bits];
            let [green_to_red, green_to_blue, red_to_blue, _] = code.to_le_bytes();
            let argb = *pixel;
            let green = (argb >> 8) as u8;
            let red = (channel(argb, 16) + color_delta(green_to_red, green)) & 0xff;
            let blue = (channel(argb, 0)
                + color_delta(green_to_blue, green)
                + color_delta(red_to_blue, red as u8))
                & 0xff;
            *pixel = (argb & 0xff00_ff00) | ((red as u32) << 16) | blue as u32;
        }
    }
}

/// Forward cross-colour transform of the red channel.
pub fn transform_red(green_to_red: u8, argb: u32) -> u8 {
    let green = (argb >> 8) as u8;
    (channel(argb, 16) - color_delta(green_to_red, green)) as u8
}

/// Forward cross-colour transform of the blue channel.
pub fn transform_blue(green_to_blue: u8, red_to_blue: u8, argb: u32) -> u8 {
    let (green, red) = ((argb >> 8) as u8, (argb >> 16) as u8);
    (channel(argb, 0) - color_delta(green_to_blue, green) - color_delta(red_to_blue, red)) as u8
}

/// Applies the cross-colour transform `code` (as stored in the transform image) to
/// one pixel.
pub fn transform_color(code: u32, argb: u32) -> u32 {
    let [green_to_red, green_to_blue, red_to_blue, _] = code.to_le_bytes();
    let red = transform_red(green_to_red, argb);
    let blue = transform_blue(green_to_blue, red_to_blue, argb);
    (argb & 0xff00_ff00) | (u32::from(red) << 16) | u32::from(blue)
}

fn add_green(argb: u32) -> u32 {
    let green = (argb >> 8) & 0xff;
    let red_blue = ((argb & 0x00ff_00ff) + ((green << 16) | green)) & 0x00ff_00ff;
    (argb & 0xff00_ff00) | red_blue
}

pub fn subtract_green(argb: u32) -> u32 {
    let green = (argb >> 8) & 0xff;
    let red_blue = ((argb & 0x00ff_00ff) | 0xff00_ff00).wrapping_sub((green << 16) | green);
    (argb & 0xff00_ff00) | (red_blue & 0x00ff_00ff)
}

fn expand_indices(
    packed: &[u32],
    width: usize,
    height: usize,
    bits: u32,
    palette: &[u32],
) -> Vec<u32> {
    let lookup = |index: u32| palette[(index & 0xff) as usize];
    if bits == 0 {
        return packed.iter().map(|&pixel| lookup(pixel >> 8)).collect();
    }
    let bits_per_pixel = 8 >> bits;
    let index_mask = (1u32 << bits_per_pixel) - 1;
    let packed_width = subsample_size(width, bits);
    let mut output = Vec::with_capacity(width * height);
    for packed_row in packed.chunks_exact(packed_width).take(height) {
        for x in 0..width {
            let byte = (packed_row[x >> bits] >> 8) & 0xff;
            let shift = (x & ((1 << bits) - 1)) as u32 * bits_per_pixel;
            output.push(lookup((byte >> shift) & index_mask));
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_channels_modulo_256() {
        assert_eq!(add_pixels(0xff80_0102, 0x0180_ffff), 0x0000_0001);
    }

    #[test]
    fn half_add_subtract_truncates_towards_zero() {
        // a = 10, c = 13: 10 + (-3 / 2) = 9 (C truncation), not 8.
        let left = 0x0a0a_0a0a;
        assert_eq!(clamped_add_subtract_half(left, left, 0x0d0d_0d0d), 0x0909_0909);
        assert_eq!(clamped_add_subtract_full(0xffff_ffff, 0x1010_1010, 0), 0xffff_ffff);
    }

    #[test]
    fn select_prefers_top_on_ties() {
        assert_eq!(select(3, 5, 4), 3);
        assert_eq!(select(0x10, 0x01, 0x00), 0x10);
        assert_eq!(select(0x01, 0x10, 0x00), 0x10);
    }

    #[test]
    fn adds_green_to_red_and_blue() {
        assert_eq!(add_green(0x80_10_20_30), 0x80_30_20_50);
    }

    #[test]
    fn unbundles_two_bit_indices() {
        let palette = vec![0xff00_0000, 0xffff_0000, 0xff00_ff00, 0xff00_00ff];
        // Indices 1, 2, 3, 0, 2 packed four per byte, low bits first.
        let first = 0b00_11_10_01u32 << 8;
        let second = 0b10u32 << 8;
        let pixels = expand_indices(&[first, second], 5, 1, 2, &palette);
        assert_eq!(pixels, [palette[1], palette[2], palette[3], palette[0], palette[2]]);
    }

    #[test]
    fn predictor_top_right_wraps_to_row_start() {
        // 2x2 image, mode 3 everywhere: the last pixel of row 1 predicts from the
        // first pixel of row 1 itself.
        let mut pixels = vec![0x0100_0001, 0x0000_0001, 0x0000_0005, 0x0000_0007];
        let modes = vec![3 << 8];
        add_predictions(&mut pixels, 2, 2, 2, &modes);
        assert_eq!(pixels[0], 0x0000_0001);
        assert_eq!(pixels[1], 0x0000_0002);
        assert_eq!(pixels[2], 0x0000_0006);
        assert_eq!(pixels[3], 0x0000_000d);
    }
}
