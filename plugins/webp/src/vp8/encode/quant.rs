//! Module: mirante_format_webp::vp8::encode::quant
//! Purpose: Turns a quality level into quantizers, filter strength and
//! rate-distortion weights, and quantizes coefficient blocks.
//! Created: 2026-12-07
//! Architecture: Follows libwebp's enc/quant_enc.c and filter_enc.c
//! (BSD-3-Clause) at their defaults (SNS strength 50, filter strength 60,
//! sharpness 0). Each segment gets its own Params, its quantizer bent from
//! the quality's by the segment's susceptibility. Dequantized values use the
//! decoder's tables, so both sides agree on every reconstruction.

use crate::vp8::{AC_TABLE, DC_TABLE, ZIGZAG};

const QUANT_FIX: u32 = 17;
const SHARPEN_BITS: u32 = 11;
/// libwebp's defaults for spatial noise shaping and filtering.
pub const SNS_STRENGTH: i32 = 50;
/// Scales susceptibility into the exponent applied to the compression level.
const SNS_TO_DQ: f64 = 0.9;
const MAX_SUSCEPTIBILITY: f64 = 128.0;
const FILTER_STRENGTH: i32 = 60;
/// Filter levels this weak are not worth the decoding time.
const FILTER_CUTOFF: i32 = 2;
const MAX_FILTER_LEVEL: i32 = 63;
/// The second-order AC quantizer, scaled by 155/100 as libwebp does.
static AC_TABLE2: [u16; 128] = [
    8, 8, 9, 10, 12, 13, 15, 17, 18, 20, 21, 23, 24, 26, 27, 29, 31, 32, 34, 35, 37, 38, 40, 41,
    43, 44, 46, 48, 49, 51, 52, 54, 55, 57, 58, 60, 62, 63, 65, 66, 68, 69, 71, 72, 74, 75, 77, 79,
    80, 82, 83, 85, 86, 88, 89, 93, 96, 99, 102, 105, 108, 111, 114, 117, 120, 124, 127, 130, 133,
    136, 139, 142, 145, 148, 151, 155, 158, 161, 164, 167, 170, 173, 176, 179, 184, 189, 193, 198,
    203, 207, 212, 217, 221, 226, 230, 235, 240, 244, 249, 254, 258, 263, 268, 274, 280, 286, 292,
    299, 305, 311, 317, 323, 330, 336, 342, 348, 354, 362, 370, 379, 385, 393, 401, 409, 416, 424,
    432, 440,
];
/// Rounding bias as a fraction of 256, [DC, AC], for luma AC, luma DC and chroma.
const BIAS: [[u32; 2]; 3] = [[96, 110], [96, 108], [110, 115]];
/// Raises high frequencies slightly, which looks sharper at mid qualities.
const SHARPENING: [u32; 16] = [0, 30, 60, 90, 30, 60, 90, 90, 60, 90, 90, 90, 90, 90, 90, 90];

/// Which coefficients a matrix quantizes; selects the bias and sharpening.
#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    LumaAc,
    LumaDc,
    Chroma,
}

/// Quantizer step, its reciprocal, rounding bias and the largest value that
/// rounds to zero, per raster position.
#[derive(Clone)]
pub struct Matrix {
    pub q: [u32; 16],
    iq: [u32; 16],
    bias: [u32; 16],
    zero_threshold: [u32; 16],
    sharpen: [u32; 16],
}

impl Matrix {
    fn new(dc: u32, ac: u32, kind: Kind) -> Self {
        let bias_row = BIAS[kind as usize];
        let entry = |i: usize| {
            let q = if i == 0 { dc } else { ac };
            let iq = (1 << QUANT_FIX) / q;
            let bias = bias_row[usize::from(i > 0)] << (QUANT_FIX - 8);
            (q, iq, bias, ((1 << QUANT_FIX) - 1 - bias) / iq)
        };
        let mut matrix = Self {
            q: [0; 16],
            iq: [0; 16],
            bias: [0; 16],
            zero_threshold: [0; 16],
            sharpen: [0; 16],
        };
        for (i, &sharpening) in SHARPENING.iter().enumerate() {
            let (q, iq, bias, zero_threshold) = entry(i);
            matrix.q[i] = q;
            matrix.iq[i] = iq;
            matrix.bias[i] = bias;
            matrix.zero_threshold[i] = zero_threshold;
            if kind == Kind::LumaAc {
                matrix.sharpen[i] = (sharpening * q) >> SHARPEN_BITS;
            }
        }
        matrix
    }

    /// The rounded average step, which the rate-distortion weights scale with.
    fn average(&self) -> i32 {
        ((self.q.iter().sum::<u32>() + 8) >> 4) as i32
    }

    /// Quantizes one DC value in place; returns half the rounding error, the
    /// part that error diffusion passes on.
    pub fn quantize_dc(&self, value: &mut i16) -> i32 {
        let magnitude = u32::from(value.unsigned_abs());
        let sign = if *value < 0 { -1 } else { 1 };
        if magnitude > self.zero_threshold[0] {
            let quantized = ((magnitude * self.iq[0] + self.bias[0]) >> QUANT_FIX) * self.q[0];
            *value = (sign * quantized as i32) as i16;
            (sign * (magnitude as i32 - quantized as i32)) >> 1
        } else {
            *value = 0;
            (sign * magnitude as i32) >> 1
        }
    }

    /// Quantizes `coeffs` (raster order) from position `first`, replacing them
    /// with their dequantized values; returns the levels in zigzag order.
    pub fn quantize(&self, coeffs: &mut [i16; 16], first: usize) -> [i16; 16] {
        let mut levels = [0i16; 16];
        for n in first..16 {
            let j = ZIGZAG[n];
            let negative = coeffs[j] < 0;
            let magnitude = u32::from(coeffs[j].unsigned_abs()) + self.sharpen[j];
            if magnitude > self.zero_threshold[j] {
                let level = ((magnitude * self.iq[j] + self.bias[j]) >> QUANT_FIX)
                    .min(super::cost::MAX_LEVEL as u32) as i32;
                let level = if negative { -level } else { level };
                coeffs[j] = (level * self.q[j] as i32) as i16;
                levels[n] = level as i16;
            } else {
                coeffs[j] = 0;
            }
        }
        levels
    }
}

/// Everything the encoder derives from the quality level.
#[derive(Clone)]
pub struct Params {
    /// The base quantizer index, 0..=127.
    pub index: i32,
    pub uv_dc_delta: i32,
    pub uv_ac_delta: i32,
    pub y1: Matrix,
    pub y2: Matrix,
    pub uv: Matrix,
    pub lambda_i4: u32,
    pub lambda_i16: u32,
    pub lambda_uv: u32,
    pub lambda_mode: u32,
    /// Weight of the texture distortion.
    pub texture_lambda: u32,
    /// The loop filter level before blockiness is taken into account.
    pub filter_level: i32,
}

/// libwebp's mapping: quality 75 is "good", and file size grows roughly as
/// the cube of the quantizer.
fn quality_to_compression(quality: f64) -> f64 {
    let linear = if quality < 0.75 { quality * (2.0 / 3.0) } else { 2.0 * quality - 1.0 };
    linear.cbrt()
}

impl Params {
    /// Parameters for a segment whose susceptibility is `alpha` (-127..=127,
    /// positive for smoother areas) and `beta` (0..=255, its rank among the
    /// segments), with the frame's chroma AC quantizer delta.
    pub fn new(quality: u8, alpha: i32, beta: i32, uv_ac_delta: i32) -> Self {
        let base = quality_to_compression(f64::from(quality.min(100)) / 100.0);
        let amplitude = SNS_TO_DQ * f64::from(SNS_STRENGTH) / 100.0 / MAX_SUSCEPTIBILITY;
        let compression = base.powf(1.0 - amplitude * f64::from(alpha));
        let index = ((127.0 * (1.0 - compression)) as i32).clamp(0, 127);
        // Chroma DC is quantized a little finer: flat chroma blocks show.
        let uv_dc_delta = (-4 * SNS_STRENGTH / 100).clamp(-15, 15);

        let dc = |q: i32, limit: i32| u32::from(DC_TABLE[q.clamp(0, limit) as usize]);
        let ac = |q: i32| u32::from(AC_TABLE[q.clamp(0, 127) as usize]);
        let y1 = Matrix::new(dc(index, 127), ac(index), Kind::LumaAc);
        let y2_ac = u32::from(AC_TABLE2[index as usize]);
        let y2 = Matrix::new(dc(index, 127) * 2, y2_ac, Kind::LumaDc);
        let uv = Matrix::new(dc(index + uv_dc_delta, 117), ac(index + uv_ac_delta), Kind::Chroma);

        let (q_i4, q_i16, q_uv) = (y1.average(), y2.average(), uv.average());
        let at_least_one = |value: i32| value.max(1) as u32;
        let qstep = i32::from(AC_TABLE[index as usize]) >> 2;
        // Smoother segments (lower beta) are filtered less.
        let strength = qstep.min(MAX_FILTER_LEVEL) * 5 * FILTER_STRENGTH / (256 + beta);
        Self {
            index,
            uv_dc_delta,
            uv_ac_delta,
            lambda_i4: at_least_one((3 * q_i4 * q_i4) >> 7),
            lambda_i16: at_least_one(3 * q_i16 * q_i16),
            lambda_uv: at_least_one((3 * q_uv * q_uv) >> 6),
            lambda_mode: at_least_one((q_i4 * q_i4) >> 7),
            texture_lambda: at_least_one((SNS_STRENGTH * q_i4) >> 5),
            filter_level: if strength < FILTER_CUTOFF { 0 } else { strength.min(MAX_FILTER_LEVEL) },
            y1,
            y2,
            uv,
        }
    }

    /// The final filter level: blocky macroblocks coded with DC only need at
    /// least enough filtering to smooth steps of `max_edge`.
    pub fn final_filter_level(&self, max_edge: u32) -> i32 {
        let delta = ((max_edge * self.y2.q[1]) >> 3) as i32;
        self.filter_level.max(delta.min(MAX_FILTER_LEVEL))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_maps_to_libwebp_quantizers() {
        assert_eq!(Params::new(100, 0, 0, 0).index, 0);
        assert_eq!(Params::new(75, 0, 0, 0).index, 26);
        assert_eq!(Params::new(0, 0, 0, 0).index, 127);
        assert!(Params::new(75, 100, 0, 0).index < Params::new(75, -100, 0, 0).index);
    }

    #[test]
    fn quantizing_keeps_large_values_and_drops_small_ones() {
        let matrix = Params::new(50, 0, 0, 0).y1;
        let mut coeffs = [0i16; 16];
        coeffs[0] = 400;
        coeffs[1] = 3;
        let levels = matrix.quantize(&mut coeffs, 0);
        assert!(levels[0] > 0 && levels[1] == 0);
        assert_eq!(i32::from(coeffs[0]), i32::from(levels[0]) * matrix.q[0] as i32);
        assert_eq!(coeffs[1], 0);
    }
}
