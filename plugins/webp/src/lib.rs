//! Module: mirante_format_webp
//! Purpose: Registers the WebP plugin (read only).
//! Created: 2026-12-07
//! Architecture: The RIFF container lives in container.rs, lossy VP8 in
//! vp8/, lossless VP8L in lossless/, the ALPH chunk in alpha.rs.

mod alpha;
mod container;
mod lossless;
mod vp8;
mod yuv;

pub use container::decode;

use mirante_core::{DecodeError, Decoder, FormatInfo, Image, Magic, PluginRegistry};

pub static FORMAT: FormatInfo = FormatInfo {
    id: "webp",
    name: "WebP",
    extensions: &["webp"],
    mime_types: &["image/webp"],
    magic: &[Magic::at(8, b"WEBP")],
};

pub fn register(registry: &mut PluginRegistry) {
    registry.add_decoder(Plugin);
}

struct Plugin;

impl Decoder for Plugin {
    fn info(&self) -> &'static FormatInfo {
        &FORMAT
    }

    fn sniff(&self, header: &[u8]) -> bool {
        header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WEBP")
    }

    fn decode(&self, bytes: &[u8]) -> Result<Image, DecodeError> {
        decode(bytes)
    }
}
