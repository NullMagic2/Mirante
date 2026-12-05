//! Module: mirante_codec::zip
//! Purpose: Reads members of ZIP archives (stored or DEFLATE), as used by
//! CorelDRAW X4 and newer.
//! Created: 2026-12-05
//! Architecture: The central directory is the index; each member is read
//! through its local header. ZIP64 and encryption are reported unsupported.

use crate::inflate::inflate;
use crate::reader::{ByteReader, Endian};
use mirante_core::DecodeError;

const LOCAL_SIGNATURE: u32 = 0x0403_4B50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4B50;
const END_SIGNATURE: u32 = 0x0605_4B50;
const END_RECORD_SIZE: usize = 22;
/// The end record may be followed by a comment of up to 65535 bytes.
const MAX_COMMENT: usize = 0xFFFF;
const METHOD_STORED: u16 = 0;
const METHOD_DEFLATE: u16 = 8;
const FLAG_ENCRYPTED: u16 = 0x0001;
/// Size fields with this value mean the real size is in a ZIP64 record.
const ZIP64_MARKER: u32 = 0xFFFF_FFFF;

#[derive(Clone, Debug)]
pub struct Member {
    pub name: String,
    method: u16,
    flags: u16,
    compressed: usize,
    size: usize,
    local_offset: usize,
}

pub struct Archive<'a> {
    data: &'a [u8],
    members: Vec<Member>,
}

impl<'a> Archive<'a> {
    pub fn open(data: &'a [u8]) -> Result<Self, DecodeError> {
        let search_start = data.len().saturating_sub(END_RECORD_SIZE + MAX_COMMENT);
        let end = (search_start..=data.len().saturating_sub(END_RECORD_SIZE))
            .rev()
            .find(|&at| data[at..at + 4] == END_SIGNATURE.to_le_bytes())
            .ok_or_else(|| DecodeError::corrupt("ZIP archive has no end record"))?;
        let mut end_record = ByteReader::new(data, Endian::Little).at(end + 10)?;
        let count = usize::from(end_record.u16()?);
        let _directory_size = end_record.u32()?;
        let directory = end_record.u32()?;
        if directory == ZIP64_MARKER {
            return Err(DecodeError::unsupported("ZIP64 archive"));
        }
        let mut reader = ByteReader::new(data, Endian::Little).at(directory as usize)?;
        let mut members = Vec::with_capacity(count.min(data.len() / 46));
        for _ in 0..count {
            if reader.u32()? != CENTRAL_SIGNATURE {
                return Err(DecodeError::corrupt("damaged ZIP directory"));
            }
            reader.skip(4)?;
            let flags = reader.u16()?;
            let method = reader.u16()?;
            reader.skip(8)?;
            let compressed = reader.u32()?;
            let size = reader.u32()?;
            let name_length = usize::from(reader.u16()?);
            let extra_length = usize::from(reader.u16()?);
            let comment_length = usize::from(reader.u16()?);
            reader.skip(8)?;
            let local_offset = reader.u32()?;
            let name = String::from_utf8_lossy(reader.bytes(name_length)?).into_owned();
            reader.skip(extra_length + comment_length)?;
            if [compressed, size, local_offset].contains(&ZIP64_MARKER) {
                return Err(DecodeError::unsupported("ZIP64 archive"));
            }
            members.push(Member {
                name,
                method,
                flags,
                compressed: compressed as usize,
                size: size as usize,
                local_offset: local_offset as usize,
            });
        }
        Ok(Self { data, members })
    }

    pub fn members(&self) -> &[Member] {
        &self.members
    }

    pub fn find(&self, name: &str) -> Option<&Member> {
        self.members.iter().find(|m| m.name == name)
    }

    /// The uncompressed bytes of a member; larger than `limit` is an error.
    pub fn read(&self, member: &Member, limit: usize) -> Result<Vec<u8>, DecodeError> {
        if member.flags & FLAG_ENCRYPTED != 0 {
            return Err(DecodeError::unsupported("encrypted ZIP member"));
        }
        if member.size > limit {
            return Err(DecodeError::unsupported("ZIP member too large"));
        }
        let mut local = ByteReader::new(self.data, Endian::Little).at(member.local_offset)?;
        if local.u32()? != LOCAL_SIGNATURE {
            return Err(DecodeError::corrupt("damaged ZIP member header"));
        }
        local.skip(22)?;
        let name_length = usize::from(local.u16()?);
        let extra_length = usize::from(local.u16()?);
        local.skip(name_length + extra_length)?;
        let stored = local.bytes(member.compressed)?;
        match member.method {
            METHOD_STORED => Ok(stored.to_vec()),
            METHOD_DEFLATE => inflate(stored, limit),
            _ => Err(DecodeError::unsupported("ZIP compression method")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-member archive holding "hi" stored without compression.
    fn stored_archive() -> Vec<u8> {
        let mut zip = Vec::new();
        zip.extend(LOCAL_SIGNATURE.to_le_bytes());
        zip.extend([20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        zip.extend([0; 4]);
        zip.extend(2_u32.to_le_bytes());
        zip.extend(2_u32.to_le_bytes());
        zip.extend(1_u16.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(b"a");
        zip.extend(b"hi");
        let directory = zip.len() as u32;
        zip.extend(CENTRAL_SIGNATURE.to_le_bytes());
        zip.extend([20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        zip.extend([0; 4]);
        zip.extend(2_u32.to_le_bytes());
        zip.extend(2_u32.to_le_bytes());
        zip.extend(1_u16.to_le_bytes());
        zip.extend([0; 8]);
        zip.extend([0; 4]);
        zip.extend(0_u32.to_le_bytes());
        zip.extend(b"a");
        let size = zip.len() as u32 - directory;
        zip.extend(END_SIGNATURE.to_le_bytes());
        zip.extend([0, 0, 0, 0, 1, 0, 1, 0]);
        zip.extend(size.to_le_bytes());
        zip.extend(directory.to_le_bytes());
        zip.extend([0, 0]);
        zip
    }

    #[test]
    fn reads_a_stored_member() {
        let data = stored_archive();
        let archive = Archive::open(&data).unwrap();
        let member = archive.find("a").unwrap();
        assert_eq!(archive.read(member, 10).unwrap(), b"hi");
    }
}
