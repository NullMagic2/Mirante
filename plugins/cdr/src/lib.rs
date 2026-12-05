//! Module: mirante_format_cdr
//! Purpose: Registers the CorelDRAW plugin (read only), versions 6 to 2017+.
//! Created: 2026-12-05
//! Architecture: container.rs unpacks, riff.rs reads chunks, document.rs
//! builds pages from styles.rs, shapes.rs, text.rs and bitmaps.rs, and
//! draw.rs paints the first page with mirante-vector. The record layouts
//! are ported from libcdr (MPL-2.0); see the README's licence section.

mod bitmaps;
mod codepage;
mod colour;
mod container;
mod cursor;
mod document;
mod draw;
mod json;
mod riff;
mod shapes;
mod styles;
mod text;

use mirante_core::{DecodeError, Decoder, FormatInfo, Image, Magic, PluginRegistry};
use mirante_vector::Canvas;

/// RIFF files carry "CDR" and a version letter; ZIP packages are known by extension.
pub static FORMAT: FormatInfo = FormatInfo {
    id: "cdr",
    name: "CorelDRAW",
    extensions: &["cdr", "cdt"],
    mime_types: &[
        "application/vnd.corel-draw",
        "application/x-cdr",
        "application/coreldraw",
        "image/x-coreldraw",
    ],
    magic: &[Magic::at(8, b"CDR"), Magic::at(8, b"cdr")],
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
    let source = container::open(bytes)?;
    let mut parser = riff::Parser::new(&source.streams);
    let chunks = parser.parse(&source.root)?;
    if parser.version < 600 {
        return Err(DecodeError::unsupported(format!(
            "CorelDRAW version {}",
            parser.version / 100
        )));
    }
    let document =
        document::Document::read(&chunks, parser.version, source.cmyk_profile.as_deref());
    let page =
        document.first_page().ok_or_else(|| DecodeError::corrupt("the drawing has no pages"))?;
    let natural = (page.width * draw::PIXELS_PER_INCH, page.height * draw::PIXELS_PER_INCH);
    let (width, height, scale) = mirante_vector::render_size(natural.0, natural.1)
        .ok_or_else(|| DecodeError::corrupt("the page has no size"))?;
    DecodeError::check_size(width, height)?;
    let mut canvas = Canvas::new(width as usize, height as usize);
    draw::Painter::new(&document, page, draw::PIXELS_PER_INCH * scale).paint(&mut canvas);
    Ok(canvas.into_image()?)
}
