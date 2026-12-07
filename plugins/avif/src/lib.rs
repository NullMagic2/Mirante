//! Module: mirante_format_avif
//! Purpose: Registers the AVIF plugin (read only).
//! Created: 2026-12-06
//! Architecture: AVIF is HEIF with AV1-coded items: the HEIC plugin's HEIF
//! pipeline does the container, grids, alpha, colour and geometry, and calls
//! back into av1/, our own AV1 still-image decoder, for each `av01` item.

mod av1;

use av1::obu::{OBU_SEQUENCE_HEADER, obus, sequence_header};
use mirante_core::{DecodeError, Decoder, FormatInfo, Image, Magic, PluginRegistry};
use mirante_format_heic::{ChromaFormat, ItemCodec, Nclx, Plane, Planes};

pub static FORMAT: FormatInfo = FormatInfo {
    id: "avif",
    name: "AVIF",
    extensions: &["avif"],
    mime_types: &["image/avif"],
    // `mif1` is generic HEIF, also HEIC's: the extension then breaks the tie.
    magic: &[Magic::at(4, b"ftypavif"), Magic::at(4, b"ftypavis"), Magic::at(4, b"ftypmif1")],
};

/// The av1C box starts with four bytes of codec parameters; the
/// configuration OBUs (normally the sequence header) follow.
const AV1C_HEADER_BYTES: usize = 4;

const AV1_CODEC: ItemCodec =
    ItemCodec { item_type: *b"av01", config_box: *b"av1C", decode: decode_item, colour };

pub fn register(registry: &mut PluginRegistry) {
    registry.add_decoder(Plugin);
}

pub fn decode(bytes: &[u8]) -> Result<Image, DecodeError> {
    mirante_format_heic::decode_with(bytes, &[AV1_CODEC])
}

struct Plugin;

impl Decoder for Plugin {
    fn info(&self) -> &'static FormatInfo {
        &FORMAT
    }

    fn sniff(&self, header: &[u8]) -> bool {
        mirante_codec::isobmff::is_avif(header)
    }

    fn decode(&self, bytes: &[u8]) -> Result<Image, DecodeError> {
        decode(bytes)
    }
}

fn config_obus(config: &[u8]) -> Result<&[u8], DecodeError> {
    config.get(AV1C_HEADER_BYTES..).ok_or_else(|| DecodeError::corrupt("av1C box is too short"))
}

fn decode_item(config: &[u8], data: &[u8]) -> Result<Planes, DecodeError> {
    let picture = av1::frame::decode(config_obus(config)?, data)?;
    let plane = |index: usize| {
        let buffer = &picture.planes[index];
        let size = |value: usize| u32::try_from(value).map_err(|_| DecodeError::corrupt("size"));
        Plane::new(
            size(buffer.width)?,
            size(buffer.height)?,
            picture.bit_depth,
            buffer.data.clone(),
        )
    };
    let format = match (picture.planes.len(), picture.subsampling_x, picture.subsampling_y) {
        (1, ..) => ChromaFormat::Monochrome,
        (_, true, true) => ChromaFormat::Yuv420,
        (_, true, false) => ChromaFormat::Yuv422,
        _ => ChromaFormat::Yuv444,
    };
    let chroma =
        if format == ChromaFormat::Monochrome { None } else { Some([plane(1)?, plane(2)?]) };
    Planes::new(format, plane(0)?, chroma)
}

/// The colour description in the sequence header of the configuration.
fn colour(config: &[u8]) -> Option<Nclx> {
    let obus = obus(config_obus(config).ok()?).ok()?;
    let obu = obus.iter().find(|obu| obu.kind == OBU_SEQUENCE_HEADER)?;
    let seq = sequence_header(obu.payload).ok()?;
    Some(Nclx {
        primaries: u16::try_from(seq.primaries).ok()?,
        transfer: u16::try_from(seq.transfer).ok()?,
        matrix: u16::try_from(seq.matrix).ok()?,
        full_range: seq.full_range,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decodes every `*.avif` in MIRANTE_AVIF_CASES and compares it with the
    /// `*.rgba` ffmpeg made of it, and the alpha of `alpha.avif` with
    /// `alpha_src.rgba`. The AV1 planes are compared exactly elsewhere; here
    /// chroma upsampling differs at sharp edges, so only the mean is bounded.
    #[test]
    #[ignore = "needs MIRANTE_AVIF_CASES: AVIF files with ffmpeg RGBA decodes"]
    fn matches_ffmpeg_rgb() {
        let dir = std::path::PathBuf::from(std::env::var("MIRANTE_AVIF_CASES").unwrap());
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "avif"))
            .collect();
        names.sort();
        let mut worst = 0.0_f32;
        for path in names {
            let image = decode(&std::fs::read(&path).unwrap()).unwrap();
            let reference = std::fs::read(path.with_extension("rgba")).unwrap();
            let (mut max, mut sum) = (0.0_f32, 0.0_f32);
            for (pixel, expected) in image.pixels().iter().zip(reference.chunks(4)) {
                for channel in 0..3 {
                    let diff = (pixel[channel] * 255.0 - f32::from(expected[channel])).abs();
                    max = max.max(diff);
                    sum += diff;
                }
            }
            let mean = sum / (3 * image.pixels().len()) as f32;
            println!(
                "{}: {}x{} max {max:.1} mean {mean:.2}",
                path.display(),
                image.width(),
                image.height()
            );
            worst = worst.max(mean);
            let source =
                dir.join(format!("{}_src.rgba", path.file_stem().unwrap().to_string_lossy()));
            if let Ok(source) = std::fs::read(source) {
                let alpha_max = image
                    .pixels()
                    .iter()
                    .zip(source.chunks(4))
                    .map(|(p, s)| (p[3] * 255.0 - f32::from(s[3])).abs())
                    .fold(0.0, f32::max);
                println!("  alpha max diff {alpha_max:.1}");
                assert!(alpha_max < 8.0);
            }
        }
        assert!(worst < 4.0, "mean difference {worst}");
    }
}
