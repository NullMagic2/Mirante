//! Module: mirante_format_cdr::riff
//! Purpose: Reads CorelDRAW's RIFF chunk tree, including zlib-compressed
//! `cmpr` lists and X6-style records whose data lives in separate streams.
//! Created: 2026-12-05
//! Architecture: Ported from libcdr's CDRParser::parseRecord (MPL-2.0).
//! Inside `cmpr`, chunk lengths are indices into a table of block lengths.
//! Version 16+ records of length 16 point into content/data/* files.

use mirante_codec::inflate::zlib_decompress;
use mirante_core::DecodeError;

/// Largest decompressed `cmpr` list accepted.
const MAX_INFLATED: usize = 512 << 20;
/// Lists nested deeper than this are treated as damaged.
const MAX_DEPTH: u32 = 64;
/// X6+ records of exactly this length are references into a data stream.
const REDIRECT_LENGTH: u32 = 0x10;
/// A redirect to this stream number means "the data follows here".
const INLINE_STREAM: u32 = 0xFFFF_FFFF;

#[derive(Clone, Debug, PartialEq)]
pub enum Chunk {
    List { kind: [u8; 4], children: Vec<Chunk> },
    Record { id: [u8; 4], data: Vec<u8> },
}

/// CorelDRAW's version, ×100 (CorelDRAW X4 is 1400).
pub fn version_from_letter(letter: u8) -> u32 {
    match letter {
        b' ' => 300,
        b'1'..=b'9' => 100 * u32::from(letter - b'0'),
        b'A'..=b'Z' => 100 * u32::from(letter - b'7'),
        _ => 0,
    }
}

pub struct Parser<'a> {
    streams: &'a [Vec<u8>],
    pub version: u32,
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn damaged() -> DecodeError {
    DecodeError::corrupt("damaged CorelDRAW chunk")
}

impl<'a> Parser<'a> {
    pub fn new(streams: &'a [Vec<u8>]) -> Self {
        Self { streams, version: 0 }
    }

    /// Parses every chunk in `data`.
    pub fn parse(&mut self, data: &[u8]) -> Result<Vec<Chunk>, DecodeError> {
        self.list(data, &[], 0)
    }

    fn list(&mut self, data: &[u8], blocks: &[u32], depth: u32) -> Result<Vec<Chunk>, DecodeError> {
        if depth > MAX_DEPTH {
            return Err(DecodeError::unsupported("CorelDRAW chunks nested too deeply"));
        }
        let mut chunks = Vec::new();
        let mut at = 0;
        loop {
            // Chunks may be separated by zero padding.
            while data.get(at) == Some(&0) {
                at += 1;
            }
            if at + 8 > data.len() {
                break;
            }
            let id: [u8; 4] = data[at..at + 4].try_into().map_err(|_| damaged())?;
            let mut length = u32_at(data, at + 4).ok_or_else(damaged)?;
            if let Some(&real) = blocks.get(length as usize) {
                length = real;
            }
            let start = at + 8;
            let end = start
                .checked_add(length as usize)
                .filter(|&e| e <= data.len())
                .unwrap_or(data.len());
            if &id == b"RIFF" || &id == b"LIST" {
                let kind: [u8; 4] = data
                    .get(start..start + 4)
                    .ok_or_else(damaged)?
                    .try_into()
                    .map_err(|_| damaged())?;
                if &kind[..3] == b"CDR" || &kind[..3] == b"cdr" {
                    self.version = version_from_letter(kind[3]);
                }
                if &kind == b"stlt" && self.version >= 700 {
                    let body = self.record_data(&data[start + 4..end])?;
                    chunks.push(Chunk::Record { id: kind, data: body });
                } else if &kind == b"cmpr" {
                    chunks.extend(self.compressed(&data[start + 4..end], depth)?);
                } else {
                    let children = self.list(&data[start + 4..end], blocks, depth + 1)?;
                    chunks.push(Chunk::List { kind, children });
                }
            } else {
                let body = self.record_data(&data[start..end])?;
                if &id == b"vrsn" && body.len() >= 2 {
                    self.version = u32::from(u16::from_le_bytes([body[0], body[1]]));
                }
                chunks.push(Chunk::Record { id, data: body });
            }
            at = end;
        }
        Ok(chunks)
    }

    /// A `cmpr` list: two zlib streams, the chunks and their block-length table.
    fn compressed(&mut self, body: &[u8], depth: u32) -> Result<Vec<Chunk>, DecodeError> {
        let size = u32_at(body, 0).ok_or_else(damaged)? as usize;
        if body.get(16..20) != Some(b"CPng") {
            return Err(DecodeError::unsupported("unknown CorelDRAW compression"));
        }
        let chunks_start: usize = 24;
        let blocks_start =
            chunks_start.checked_add(size).filter(|&s| s <= body.len()).ok_or_else(damaged)?;
        let chunks = zlib_decompress(&body[chunks_start..blocks_start], MAX_INFLATED)?;
        let table = zlib_decompress(&body[blocks_start..], MAX_INFLATED)?;
        let blocks: Vec<u32> =
            table.chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        self.list(&chunks, &blocks, depth + 1)
    }

    /// The record's bytes, following an X6 redirect into a data stream.
    fn record_data(&self, body: &[u8]) -> Result<Vec<u8>, DecodeError> {
        if self.version < 1600 || body.len() != REDIRECT_LENGTH as usize {
            return Ok(body.to_vec());
        }
        let stream = u32_at(body, 0).ok_or_else(damaged)?;
        let length = u32_at(body, 4).ok_or_else(damaged)? as usize;
        if stream == INLINE_STREAM {
            return Ok(body[8..].iter().copied().take(length).collect());
        }
        let offset = u32_at(body, 8).ok_or_else(damaged)? as usize;
        let source = self.streams.get(stream as usize).ok_or_else(damaged)?;
        let end = offset.saturating_add(length).min(source.len());
        Ok(source.get(offset..end).unwrap_or_default().to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend((body.len() as u32).to_le_bytes());
        out.extend(body);
        if body.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    #[test]
    fn reads_nested_lists_and_version() {
        let mut page = b"page".to_vec();
        page.extend(chunk(b"flgs", &[1, 0, 0, 0]));
        let mut riff = b"CDRD".to_vec();
        riff.extend(chunk(b"vrsn", &[0x14, 0x05]));
        riff.extend(chunk(b"odd ", &[7]));
        riff.extend(chunk(b"LIST", &page));
        let data = chunk(b"RIFF", &riff);
        let mut parser = Parser::new(&[]);
        let tree = parser.parse(&data).unwrap();
        assert_eq!(parser.version, 1300);
        let Chunk::List { children, .. } = &tree[0] else { panic!("RIFF list expected") };
        assert_eq!(children.len(), 3);
        assert!(matches!(&children[2], Chunk::List { kind, .. } if kind == b"page"));
    }
}
