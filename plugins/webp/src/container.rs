//! Module: mirante_format_webp::container
//! Purpose: Walks the RIFF container and assembles the picture: the lossy or
//! lossless frame, its ALPH plane, the ICC profile and the EXIF orientation.
//! Created: 2026-12-07
//! Architecture: Follows libwebp's demuxer (BSD-3-Clause) in what it accepts.
//! An animation shows its first frame, placed on a transparent canvas the
//! way libwebp's animation decoder starts.

use crate::{alpha, lossless, vp8, yuv};
use mirante_codec::tiff::{Tiff, tag};
use mirante_core::{ColorSpace, DecodeError, Image};
use std::sync::Arc;

type FourCc = [u8; 4];

const VP8: &FourCc = b"VP8 ";
const VP8L: &FourCc = b"VP8L";
const VP8X: &FourCc = b"VP8X";
const ALPH: &FourCc = b"ALPH";
const ICCP: &FourCc = b"ICCP";
const EXIF: &FourCc = b"EXIF";
const ANMF: &FourCc = b"ANMF";

/// VP8X flag bits.
const FLAG_ANIMATION: u8 = 0x02;

fn corrupt(reason: &str) -> DecodeError {
    DecodeError::corrupt(format!("WebP: {reason}"))
}

struct Chunk<'a> {
    id: FourCc,
    payload: &'a [u8],
}

/// The chunks in `data`, which starts at a chunk header. A final chunk that
/// claims more bytes than remain is cut short rather than refused, so a
/// truncated file still shows what arrived.
fn chunks(mut data: &[u8]) -> Vec<Chunk<'_>> {
    let mut list = Vec::new();
    while data.len() >= 8 {
        let id: FourCc = data[..4].try_into().expect("four bytes");
        let size = u32::from_le_bytes(data[4..8].try_into().expect("four bytes")) as usize;
        let body = &data[8..];
        list.push(Chunk { id, payload: &body[..size.min(body.len())] });
        data = body.get(size.saturating_add(size & 1)..).unwrap_or(&[]);
    }
    list
}

fn le24(bytes: &[u8]) -> usize {
    usize::from(bytes[0]) | usize::from(bytes[1]) << 8 | usize::from(bytes[2]) << 16
}

/// One frame's image data: a VP8 or VP8L chunk with an optional ALPH.
struct FrameData<'a> {
    alpha: Option<&'a [u8]>,
    bitstream: &'a Chunk<'a>,
}

fn frame_data<'a>(list: &'a [Chunk<'a>]) -> Result<FrameData<'a>, DecodeError> {
    let mut alpha = None;
    for chunk in list {
        match &chunk.id {
            ALPH if alpha.is_none() => alpha = Some(chunk.payload),
            VP8 | VP8L => return Ok(FrameData { alpha, bitstream: chunk }),
            _ => {}
        }
    }
    Err(corrupt("no image data"))
}

/// Decodes one frame to straight RGBA bytes with its size.
fn decode_frame(frame: &FrameData<'_>) -> Result<(usize, usize, Vec<u8>), DecodeError> {
    if &frame.bitstream.id == VP8L {
        let image = lossless::decode_lossless(frame.bitstream.payload)?;
        let rgba = image
            .pixels
            .iter()
            .flat_map(|&argb| {
                let [a, r, g, b] = argb.to_be_bytes();
                [r, g, b, a]
            })
            .collect();
        return Ok((image.width, image.height, rgba));
    }
    let yuv_frame = vp8::decode(frame.bitstream.payload)?;
    let (width, height) = (yuv_frame.width, yuv_frame.height);
    // libwebp refuses a file whose alpha plane is damaged; showing the
    // colour opaque is more useful in a viewer.
    let alpha_plane = frame.alpha.and_then(|data| alpha::decode_alpha(data, width, height).ok());
    Ok((width, height, yuv::to_rgba(&yuv_frame, alpha_plane.as_deref())))
}

fn exif_orientation(exif: &[u8]) -> u16 {
    let tiff = exif.strip_prefix(b"Exif\0\0").unwrap_or(exif);
    let value = Tiff::parse(tiff)
        .ok()
        .and_then(|tiff| tiff.get_u32(tiff.ifds.first()?, tag::ORIENTATION).ok().flatten());
    match value {
        Some(orientation @ 1..=8) => orientation as u16,
        _ => 1,
    }
}

/// Decodes a whole WebP file.
pub fn decode(bytes: &[u8]) -> Result<Image, DecodeError> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return Err(corrupt("not a RIFF WebP file"));
    }
    let riff_size = u32::from_le_bytes(bytes[4..8].try_into().expect("four bytes")) as usize;
    let end = riff_size.saturating_add(8).min(bytes.len());
    let list = chunks(&bytes[12..end]);
    let first = list.first().ok_or_else(|| corrupt("no chunks"))?;

    let mut icc = None;
    let mut orientation = 1;
    let (width, height, rgba) = if &first.id == VP8X {
        if first.payload.len() < 10 {
            return Err(corrupt("VP8X chunk is truncated"));
        }
        let flags = first.payload[0];
        let canvas_width = le24(&first.payload[4..7]) + 1;
        let canvas_height = le24(&first.payload[7..10]) + 1;
        for chunk in &list[1..] {
            match &chunk.id {
                ICCP if icc.is_none() => icc = Some(chunk.payload),
                EXIF if orientation == 1 => orientation = exif_orientation(chunk.payload),
                _ => {}
            }
        }
        if flags & FLAG_ANIMATION != 0 {
            first_animation_frame(&list[1..], canvas_width, canvas_height)?
        } else {
            decode_frame(&frame_data(&list[1..])?)?
        }
    } else {
        decode_frame(&frame_data(&list)?)?
    };

    let color_space = match icc {
        Some(profile) if !profile.is_empty() => ColorSpace::Icc(Arc::from(profile)),
        _ => ColorSpace::Srgb,
    };
    DecodeError::check_size(width as u32, height as u32)?;
    Ok(Image::from_rgba8(width as u32, height as u32, &rgba, color_space)?.oriented(orientation))
}

/// The first ANMF frame placed on a transparent canvas.
fn first_animation_frame(
    list: &[Chunk<'_>],
    canvas_width: usize,
    canvas_height: usize,
) -> Result<(usize, usize, Vec<u8>), DecodeError> {
    let pixels = DecodeError::check_size(canvas_width as u32, canvas_height as u32)?;
    let anmf = list.iter().find(|chunk| &chunk.id == ANMF).ok_or_else(|| corrupt("no frames"))?;
    if anmf.payload.len() < 16 {
        return Err(corrupt("ANMF chunk is truncated"));
    }
    let x = 2 * le24(&anmf.payload[0..3]);
    let y = 2 * le24(&anmf.payload[3..6]);
    let sub_chunks = chunks(&anmf.payload[16..]);
    let (width, height, frame) = decode_frame(&frame_data(&sub_chunks)?)?;
    if x + width > canvas_width || y + height > canvas_height {
        return Err(corrupt("animation frame lies outside the canvas"));
    }
    let mut canvas = vec![0u8; 4 * pixels];
    for row in 0..height {
        let to = 4 * ((y + row) * canvas_width + x);
        canvas[to..to + 4 * width].copy_from_slice(&frame[4 * row * width..4 * (row + 1) * width]);
    }
    Ok((canvas_width, canvas_height, canvas))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_padded_chunks() {
        let data =
            [b"ABCD", &3u32.to_le_bytes()[..], b"xyz\0", b"EFGH", &0u32.to_le_bytes()].concat();
        let list = chunks(&data);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].payload, b"xyz");
        assert_eq!(&list[1].id, b"EFGH");
    }

    #[test]
    fn rejects_other_riff_files() {
        assert!(decode(b"RIFF\x04\0\0\0WAVE").is_err());
    }

    /// An 8x6 lossy image with lossless alpha, encoded by libwebp from a
    /// synthetic gradient whose right half is half transparent.
    static TINY_LOSSY: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x94, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x58, 0x0a, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x05, 0x00, 0x00,
        0x41, 0x4c, 0x50, 0x48, 0x12, 0x00, 0x00, 0x00, 0x01, 0x0f, 0xf0, 0xc0, 0xff, 0x88, 0x88,
        0x00, 0x10, 0xc4, 0xff, 0xad, 0x07, 0x13, 0x11, 0xfd, 0x0f, 0x01, 0x56, 0x50, 0x38, 0x20,
        0x5c, 0x00, 0x00, 0x00, 0x70, 0x03, 0x00, 0x9d, 0x01, 0x2a, 0x08, 0x00, 0x06, 0x00, 0x00,
        0x80, 0x12, 0x25, 0xb0, 0x02, 0x74, 0xba, 0x01, 0xf2, 0x01, 0x4a, 0x03, 0xf0, 0x02, 0xe0,
        0x03, 0xd7, 0xfc, 0x0f, 0x44, 0xcb, 0x45, 0xbb, 0x6c, 0x00, 0x00, 0xfe, 0xfe, 0x79, 0xfb,
        0xf8, 0x3f, 0x0d, 0xd9, 0x27, 0x4a, 0xeb, 0x33, 0x6d, 0x76, 0xf7, 0x46, 0xe6, 0xf3, 0x67,
        0x98, 0x03, 0xcf, 0x55, 0xd7, 0xeb, 0x1a, 0xea, 0xb7, 0x1b, 0x53, 0xff, 0x35, 0xdb, 0x21,
        0xb3, 0xfd, 0x9b, 0x0f, 0xf9, 0xcb, 0xff, 0x12, 0x3f, 0xe0, 0x70, 0x91, 0x3e, 0xd2, 0xd1,
        0x45, 0x97, 0x73, 0x00, 0x00, 0x00,
    ];

    /// The same gradient, lossless.
    static TINY_LOSSLESS: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x3a, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x4c, 0x2d, 0x00, 0x00, 0x00, 0x2f, 0x07, 0x40, 0x01, 0x10, 0xb9, 0x32, 0x44, 0xf4, 0x3f,
        0x76, 0x11, 0xd1, 0xff, 0x30, 0x28, 0x68, 0xdb, 0x86, 0x09, 0x9c, 0xf2, 0xc7, 0xb8, 0x0b,
        0x21, 0x03, 0x22, 0x10, 0x48, 0xf2, 0x27, 0x1b, 0x66, 0x88, 0x09, 0x9c, 0x00, 0x84, 0x53,
        0x5e, 0x0d, 0x40, 0xfd, 0x07, 0x00,
    ];

    fn rgba8(image: &Image, x: u32, y: u32) -> [u8; 4] {
        image.row(y)[x as usize].map(|v| (v * 255.0).round() as u8)
    }

    #[test]
    fn decodes_lossy_with_alpha_like_libwebp() {
        let image = decode(TINY_LOSSY).unwrap();
        assert_eq!((image.width(), image.height()), (8, 6));
        assert_eq!(rgba8(&image, 0, 0), [0, 5, 179, 255]);
        assert_eq!(rgba8(&image, 7, 5), [223, 192, 89, 128]);
    }

    #[test]
    fn decodes_lossless_exactly() {
        let image = decode(TINY_LOSSLESS).unwrap();
        assert_eq!((image.width(), image.height()), (8, 6));
        assert_eq!(rgba8(&image, 0, 0), [0, 0, 200, 255]);
        assert_eq!(rgba8(&image, 7, 5), [224, 200, 60, 128]);
    }

    #[test]
    fn damaged_files_fail_without_panicking() {
        for file in [TINY_LOSSY, TINY_LOSSLESS] {
            for length in 0..file.len() {
                let _ = decode(&file[..length]);
            }
            for position in 12..file.len() {
                for flip in [0x01, 0x10, 0x80, 0xff] {
                    let mut damaged = file.to_vec();
                    damaged[position] ^= flip;
                    let _ = decode(&damaged);
                }
            }
        }
    }

    /// Decodes every `*.webp` in the directories listed in MIRANTE_WEBP_FILES
    /// (separated by `:`) and compares it with libwebp's RGBA decode in the
    /// matching `*.rgba`. Files named `exif_*` carry an orientation libwebp
    /// ignores, so only their rotated size is checked.
    #[test]
    #[ignore = "needs MIRANTE_WEBP_FILES: WebP files with libwebp RGBA decodes"]
    fn matches_libwebp() {
        let dirs = std::env::var("MIRANTE_WEBP_FILES").expect("MIRANTE_WEBP_FILES");
        let mut paths: Vec<_> = dirs
            .split(':')
            .flat_map(|dir| std::fs::read_dir(dir).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "webp"))
            .collect();
        paths.sort();
        let mut failures = Vec::new();
        for path in &paths {
            let name = path.file_stem().unwrap().to_string_lossy().into_owned();
            let reference = std::fs::read(path.with_extension("rgba")).unwrap();
            let size = std::fs::read_to_string(path.with_extension("size")).unwrap();
            let (width, height) = size.split_once(' ').unwrap();
            let (width, height): (u32, u32) = (width.parse().unwrap(), height.parse().unwrap());
            let outcome = std::panic::catch_unwind(|| decode(&std::fs::read(path).unwrap()));
            let verdict = match outcome {
                Err(_) => "panicked".to_owned(),
                Ok(Err(error)) => format!("error: {error}"),
                Ok(Ok(image)) if name.starts_with("exif_") => {
                    if (image.width(), image.height()) == (height, width) {
                        "ok".to_owned()
                    } else {
                        "not rotated".to_owned()
                    }
                }
                Ok(Ok(image)) => {
                    let ours: Vec<u8> = image
                        .pixels()
                        .iter()
                        .flat_map(|p| p.map(|v| (v * 255.0).round() as u8))
                        .collect();
                    let differing = ours.iter().zip(&reference).filter(|(a, b)| a != b).count();
                    if (image.width(), image.height()) != (width, height) {
                        format!("size {}x{}", image.width(), image.height())
                    } else if differing > 0 {
                        format!("{differing} samples differ")
                    } else {
                        "ok".to_owned()
                    }
                }
            };
            println!("{name}: {verdict}");
            if verdict != "ok" {
                failures.push(name);
            }
        }
        println!("{} files, {} mismatches", paths.len(), failures.len());
        assert!(failures.is_empty(), "mismatches: {failures:?}");
    }
}
