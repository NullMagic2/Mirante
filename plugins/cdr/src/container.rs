//! Module: mirante_format_cdr::container
//! Purpose: Finds the RIFF data in a CorelDRAW file: the file itself up to
//! X3, or members of a ZIP package from X4 on.
//! Created: 2026-12-05
//! Architecture: X6 and later split records into content/data/* files listed
//! in content/dataFileList.dat; they are returned in that order, since
//! records refer to them by index.

use mirante_codec::zip::Archive;
use mirante_core::DecodeError;

/// Largest package member read, uncompressed.
const MAX_MEMBER: usize = 512 << 20;

pub struct Source {
    pub root: Vec<u8>,
    pub streams: Vec<Vec<u8>>,
    /// The package's CMYK colour profile, if CorelDRAW saved one.
    pub cmyk_profile: Option<Vec<u8>>,
}

pub fn open(bytes: &[u8]) -> Result<Source, DecodeError> {
    if bytes.starts_with(b"RIFF") {
        return Ok(Source { root: bytes.to_vec(), streams: Vec::new(), cmyk_profile: None });
    }
    if !bytes.starts_with(b"PK") {
        return Err(DecodeError::unsupported("not a CorelDRAW document"));
    }
    let archive = Archive::open(bytes)?;
    let read =
        |name: &str| archive.find(name).map(|member| archive.read(member, MAX_MEMBER)).transpose();
    let root = match read("content/riffData.cdr")? {
        Some(root) => root,
        None => read("content/root.dat")?
            .ok_or_else(|| DecodeError::unsupported("no CorelDRAW drawing in the package"))?,
    };
    let mut streams = Vec::new();
    if let Some(list) = read("content/dataFileList.dat")? {
        for name in
            String::from_utf8_lossy(&list).split('\n').map(str::trim).filter(|n| !n.is_empty())
        {
            streams.push(read(&format!("content/data/{name}"))?.unwrap_or_default());
        }
    }
    let profile = archive
        .members()
        .iter()
        .find(|m| m.name.starts_with("color/profiles/cmyk/") && !m.name.ends_with('/'));
    let cmyk_profile = profile.map(|m| archive.read(m, MAX_MEMBER)).transpose()?;
    Ok(Source { root, streams, cmyk_profile })
}
