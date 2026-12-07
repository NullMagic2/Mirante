//! Module: mirante_format_webp
//! Purpose: Registers the WebP plugin, which reads WebP files and writes
//! them lossy at a chosen quality or lossless.
//! Created: 2026-12-07
//! Architecture: Reading the RIFF container lives in container.rs, writing it
//! in encode.rs; lossy VP8 in vp8/, lossless VP8L in lossless/, the ALPH
//! chunk in alpha.rs.

mod alpha;
mod container;
mod encode;
mod lossless;
mod vp8;
mod yuv;

pub use container::decode;
pub use encode::encode;

use mirante_core::{
    DecodeError, Decoder, EncodeError, Encoder, FormatInfo, Image, Magic, PluginRegistry, Quality,
};

/// The quality used when a caller does not choose one.
const DEFAULT_QUALITY: Quality = Quality::Lossy(90);

pub static FORMAT: FormatInfo = FormatInfo {
    id: "webp",
    name: "WebP",
    extensions: &["webp"],
    mime_types: &["image/webp"],
    magic: &[Magic::at(8, b"WEBP")],
};

pub fn register(registry: &mut PluginRegistry) {
    registry.add_decoder(Plugin);
    registry.add_encoder(Plugin);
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

impl Encoder for Plugin {
    fn info(&self) -> &'static FormatInfo {
        &FORMAT
    }

    fn encode(&self, image: &Image) -> Result<Vec<u8>, EncodeError> {
        encode(image, DEFAULT_QUALITY)
    }

    fn offers_quality(&self) -> bool {
        true
    }

    fn encode_with_quality(&self, image: &Image, quality: Quality) -> Result<Vec<u8>, EncodeError> {
        encode(image, quality)
    }
}
