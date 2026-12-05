//! Module: mirante_format_svg
//! Purpose: Registers the SVG plugin (read only), for .svg and gzipped .svgz.
//! Created: 2026-12-05
//! Architecture: xml.rs parses, css.rs and style.rs compute styles, render.rs
//! draws with mirante-vector; servers.rs, text.rs, image.rs and filter.rs
//! handle paint servers, text, embedded images and filters.

mod css;
mod filter;
mod image;
mod markers;
mod path_data;
mod render;
mod servers;
mod style;
mod text;
mod values;
mod xml;

use mirante_core::{DecodeError, Decoder, FormatInfo, Image, PluginRegistry};
use mirante_vector::Canvas;

const GZIP_SIGNATURE: &[u8] = &[0x1F, 0x8B];
/// Largest uncompressed .svgz document accepted.
const MAX_DOCUMENT: usize = 256 << 20;

/// SVG is text, so it is recognised by extension rather than magic bytes.
pub static FORMAT: FormatInfo = FormatInfo {
    id: "svg",
    name: "SVG",
    extensions: &["svg", "svgz"],
    mime_types: &["image/svg+xml", "image/svg+xml-compressed"],
    magic: &[],
};

pub fn register(registry: &mut PluginRegistry) {
    registry.add_decoder(Plugin);
}

struct Plugin;

impl Decoder for Plugin {
    fn info(&self) -> &'static FormatInfo {
        &FORMAT
    }

    fn decode(&self, bytes: &[u8]) -> Result<Image, DecodeError> {
        decode(bytes)
    }
}

pub fn decode(bytes: &[u8]) -> Result<Image, DecodeError> {
    let inflated;
    let bytes = if bytes.starts_with(GZIP_SIGNATURE) {
        inflated = mirante_codec::inflate::gunzip(bytes, MAX_DOCUMENT)?;
        &inflated
    } else {
        bytes
    };
    let text = std::str::from_utf8(bytes)
        .map_err(|_| DecodeError::unsupported("SVG text is not UTF-8"))?;
    let root = xml::parse(text)?;
    if root.name != "svg" {
        return Err(DecodeError::unsupported("the XML document is not SVG"));
    }
    let document = render::Document::new(&root);
    let (width, height) = document.size();
    let (pixels_wide, pixels_high, scale) = mirante_vector::render_size(width, height)
        .ok_or_else(|| DecodeError::corrupt("SVG has no size"))?;
    DecodeError::check_size(pixels_wide, pixels_high)?;
    let mut canvas = Canvas::new(pixels_wide as usize, pixels_high as usize);
    document.draw(&mut canvas, scale)?;
    Ok(canvas.into_image()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(image: &Image, x: u32, y: u32) -> [u8; 4] {
        image.pixels()[(y * image.width() + x) as usize].map(|v| (v * 255.0).round() as u8)
    }

    #[test]
    fn draws_shapes_with_styles_and_gradients() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10">
            <style>.half { fill: blue; opacity: 0.5 }</style>
            <defs><linearGradient id="g"><stop offset="0" stop-color="#000"/><stop offset="1" stop-color="#fff"/></linearGradient></defs>
            <rect width="10" height="10" fill="url(#g)"/>
            <rect x="10" width="10" height="10" fill="red"/>
            <rect class="half" x="15" width="5" height="10"/>
        </svg>"##;
        let image = decode(svg).unwrap();
        // 20x10 art is enlarged to 2048 pixels wide, scale 102.4.
        assert_eq!((image.width(), image.height()), (2048, 1024));
        assert_eq!(pixel(&image, 1300, 500), [255, 0, 0, 255]);
        assert_eq!(pixel(&image, 1800, 500), [128, 0, 128, 255]);
        let left = pixel(&image, 10, 500)[0];
        let right = pixel(&image, 1000, 500)[0];
        assert!(left < 10 && right > 245);
    }

    #[test]
    fn rejects_other_xml() {
        assert!(decode(b"<html><body/></html>").is_err());
    }
}
