//! Module: mirante_format_webp::encode
//! Purpose: Writes an sRGB image as a WebP file, lossy or lossless.
//! Created: 2026-12-07
//! Architecture: Lossy files hold a VP8 frame, plus a VP8X header and an
//! ALPH plane when the image has transparency; lossless files hold one VP8L
//! frame, which carries its own alpha. Invisible pixels are simplified
//! first, as libwebp does by default, since nobody can see them.

use crate::{alpha, lossless, vp8, yuv};
use mirante_core::{EncodeError, Image, Quality};

/// VP8 stores sizes in 14 bits, VP8L in 14 bits holding size - 1.
const MAX_LOSSY_SIDE: usize = (1 << 14) - 1;
const MAX_LOSSLESS_SIDE: usize = 1 << 14;
const FLAG_ALPHA: u8 = 0x10;

fn chunk(out: &mut Vec<u8>, id: &[u8; 4], payload: &[u8]) -> Result<(), EncodeError> {
    let size = u32::try_from(payload.len()).map_err(|_| too_large())?;
    out.extend_from_slice(id);
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        out.push(0);
    }
    Ok(())
}

fn too_large() -> EncodeError {
    EncodeError("the image is too large for WebP".into())
}

fn le24(value: usize) -> [u8; 3] {
    let bytes = (value as u32).to_le_bytes();
    [bytes[0], bytes[1], bytes[2]]
}

/// Encodes `image` (sRGB, values in 0..1) at `quality`.
pub fn encode(image: &Image, quality: Quality) -> Result<Vec<u8>, EncodeError> {
    let (width, height) = (image.width() as usize, image.height() as usize);
    let limit = if quality == Quality::Lossless { MAX_LOSSLESS_SIDE } else { MAX_LOSSY_SIDE };
    if width > limit || height > limit {
        return Err(EncodeError(format!("WebP images are at most {limit} pixels on a side")));
    }
    let rgba: Vec<u8> = image
        .pixels()
        .iter()
        .flat_map(|pixel| pixel.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8))
        .collect();
    let has_alpha = rgba.chunks_exact(4).any(|pixel| pixel[3] != u8::MAX);

    let mut chunks = Vec::new();
    match quality {
        Quality::Lossless => {
            let argb: Vec<u32> = rgba
                .chunks_exact(4)
                .map(|p| match p[3] {
                    0 => 0,
                    a => u32::from_be_bytes([a, p[0], p[1], p[2]]),
                })
                .collect();
            chunk(&mut chunks, b"VP8L", &lossless::encode_lossless(&argb, width, height))?;
        }
        Quality::Lossy(level) => {
            let mut frame = yuv::from_rgba(&rgba, width, height);
            if has_alpha {
                let alpha: Vec<u8> = rgba.chunks_exact(4).map(|p| p[3]).collect();
                yuv::clean_transparent_area(&mut frame, &alpha);
                let mut header = vec![FLAG_ALPHA, 0, 0, 0];
                header.extend_from_slice(&le24(width - 1));
                header.extend_from_slice(&le24(height - 1));
                chunk(&mut chunks, b"VP8X", &header)?;
                chunk(&mut chunks, b"ALPH", &alpha::encode_alpha(&alpha, width, height))?;
            }
            let frame_data = vp8::encode::encode(&frame, level).map_err(EncodeError)?;
            chunk(&mut chunks, b"VP8 ", &frame_data)?;
        }
    }
    let riff_size = u32::try_from(4 + chunks.len()).map_err(|_| too_large())?;
    let mut out = Vec::with_capacity(12 + chunks.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(&chunks);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mirante_core::ColorSpace;

    fn test_image(width: u32, height: u32, transparent: bool) -> Image {
        let rgba: Vec<u8> = (0..width * height)
            .flat_map(|i| {
                let (x, y) = (i % width, i / width);
                let alpha = if transparent { (x * 255 / width) as u8 } else { 255 };
                [(x * 9) as u8, (y * 5) as u8, ((x + y) * 3) as u8, alpha]
            })
            .collect();
        Image::from_rgba8(width, height, &rgba, ColorSpace::Srgb).unwrap()
    }

    fn bytes(image: &Image) -> Vec<u8> {
        image.pixels().iter().flat_map(|p| p.map(|v| (v * 255.0).round() as u8)).collect()
    }

    #[test]
    fn lossless_keeps_every_visible_pixel() {
        let image = test_image(37, 21, true);
        let file = encode(&image, Quality::Lossless).unwrap();
        let (back, original) = (bytes(&crate::decode(&file).unwrap()), bytes(&image));
        for (b, o) in back.chunks(4).zip(original.chunks(4)) {
            // Invisible pixels lose their colour, which nobody can see.
            assert_eq!(b, if o[3] == 0 { &[0; 4] } else { o });
        }
    }

    #[test]
    fn lossy_keeps_alpha_and_stays_close() {
        let image = test_image(45, 29, true);
        let file = encode(&image, Quality::Lossy(90)).unwrap();
        assert_eq!(&file[12..16], b"VP8X");
        let (back, original) = (bytes(&crate::decode(&file).unwrap()), bytes(&image));
        for (b, o) in back.chunks(4).zip(original.chunks(4)) {
            assert_eq!(b[3], o[3]);
            if o[3] == 255 {
                assert!(b[..3].iter().zip(&o[..3]).all(|(x, y)| x.abs_diff(*y) < 24));
            }
        }
    }

    #[test]
    fn every_quality_decodes() {
        let image = test_image(20, 18, false);
        for level in [0, 1, 50, 99, 100] {
            let file = encode(&image, Quality::Lossy(level)).unwrap();
            assert_eq!(&file[12..16], b"VP8 ");
            assert_eq!(crate::decode(&file).unwrap().width(), 20);
        }
    }
}
