//! Module: mirante_format_webp::lossless::encode::tests
//! Purpose: Checks that encoded images decode to the exact input pixels.
//! Created: 2026-12-07
//! Architecture: Small generated images exercise each transform choice (palette
//! with each bundling width, predictor, cross-colour, plain) and the edge sizes;
//! every stream goes back through decode/.

use super::*;
use crate::lossless::{decode_image_stream, decode_lossless};

/// Cheap deterministic generator.
fn xorshift(state: &mut u64) -> u32 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state as u32
}

fn generate(width: usize, height: usize, pixel: impl Fn(usize, usize) -> u32) -> Vec<u32> {
    (0..height).flat_map(|y| (0..width).map(move |x| (x, y))).map(|(x, y)| pixel(x, y)).collect()
}

fn assert_round_trip(pixels: &[u32], width: usize, height: usize) {
    let encoded = encode_lossless(pixels, width, height);
    let decoded = decode_lossless(&encoded).expect("encoder output decodes");
    assert_eq!((decoded.width, decoded.height), (width, height));
    assert!(decoded.pixels == pixels, "{width}x{height} image changed");
    let alpha_used = (encoded[4] >> 4) & 1 == 1;
    assert_eq!(alpha_used, pixels.iter().any(|&argb| argb >> 24 != 0xff));
    let stream = encode_image_stream(pixels, width, height);
    assert!(decode_image_stream(&stream, width, height).unwrap() == pixels);
}

#[test]
fn round_trips_tiny_and_solid_images() {
    assert_round_trip(&[0xff12_3456], 1, 1);
    assert_round_trip(&[0x0000_0000], 1, 1);
    assert_round_trip(&[0x8000_00ff; 2], 2, 1);
    assert_round_trip(&vec![0xff00_ff00; 37 * 23], 37, 23);
    assert_round_trip(&vec![0x0000_0000; 300 * 2], 300, 2);
}

#[test]
fn round_trips_gradients() {
    let opaque =
        generate(67, 45, |x, y| 0xff00_0000 | ((x * 3) << 16 | (y * 5) << 8 | (x + y)) as u32);
    assert_round_trip(&opaque, 67, 45);
    let translucent =
        generate(40, 31, |x, y| ((x * 6) << 24 | (255 - y * 8) << 16 | x << 8 | y) as u32);
    assert_round_trip(&translucent, 40, 31);
    let column = generate(1, 70, |_, y| 0xff00_0000 | (y * 3) as u32);
    assert_round_trip(&column, 1, 70);
    let row = generate(70, 1, |x, _| 0xff00_0000 | (x * 0x0001_0307) as u32);
    assert_round_trip(&row, 70, 1);
}

#[test]
fn round_trips_palettes_of_every_bundling_width() {
    let mut state = 0x2545_f491_4f6c_dd1d;
    for colors in [2usize, 3, 11, 17, 200] {
        let palette: Vec<u32> = (0..colors).map(|_| xorshift(&mut state) | 0xff00_0000).collect();
        let (width, height) = (29, 19);
        let pixels: Vec<u32> = (0..width * height)
            .map(|i| if (i / 7) % 3 == 0 { palette[i % colors] } else { palette[(i / 5) % colors] })
            .collect();
        assert_round_trip(&pixels, width, height);
    }
    // Transparent black last in a large palette is not stored.
    let pixels: Vec<u32> =
        (0..40 * 9).map(|i| if i % 4 == 0 { 0 } else { 0xff00_0000 | (i % 30) as u32 }).collect();
    assert_round_trip(&pixels, 40, 9);
}

#[test]
fn round_trips_noise_and_repeated_patterns() {
    let mut state = 0x9e37_79b9_7f4a_7c15;
    let noise: Vec<u32> = (0..53 * 41).map(|_| xorshift(&mut state)).collect();
    assert_round_trip(&noise, 53, 41);
    let tile: Vec<u32> = (0..16).map(|_| xorshift(&mut state) | 0xff00_0000).collect();
    let pattern = generate(96, 50, |x, y| tile[(x + y * 3) % 16]);
    assert_round_trip(&pattern, 96, 50);
    // A photo-like image: smooth colour with noise, to use the cross-colour
    // transform and colour groups.
    let photo = generate(130, 90, |x, y| {
        let noise =
            xorshift(&mut 0x1234_5678_9abc_def1u64.wrapping_add((x * 977 + y * 131) as u64)) % 9;
        let red = (x + noise as usize) as u32 & 0xff;
        let green = (x + y + noise as usize / 2) as u32 & 0xff;
        let blue = (y * 2 + noise as usize) as u32 & 0xff;
        0xff00_0000 | red << 16 | green << 8 | blue
    });
    assert_round_trip(&photo, 130, 90);
}
