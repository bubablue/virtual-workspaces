use crate::{Entry, Extension, FLAG_ASSUME_VALID, FLAG_EXTENDED, FLAG_NAME_MASK, FLAG_STAGE_MASK, HashKind, Index, IndexError, StatData};

const STRUCTURAL_EXTENSIONS: [[u8; 4]; 2] = [*b"link", *b"sdir"];

struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], IndexError> {
        let end = self.offset.checked_add(count).filter(|end| *end <= self.bytes.len()).ok_or(IndexError::Truncated { offset: self.offset })?;
        let slice = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn u16(&mut self) -> Result<u16, IndexError> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, IndexError> {
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn until_nul(&mut self) -> Result<&'a [u8], IndexError> {
        let rest = &self.bytes[self.offset..];
        let length = rest.iter().position(|byte| *byte == 0).ok_or(IndexError::BadPath { offset: self.offset })?;
        let slice = &rest[..length];
        self.offset += length + 1;
        Ok(slice)
    }

    fn varint(&mut self) -> Result<usize, IndexError> {
        let mut byte = self.take(1)?[0];
        let mut value = (byte & 0x7f) as u64;
        while byte & 0x80 != 0 {
            value = value.checked_add(1).ok_or(IndexError::BadPath { offset: self.offset })?;
            if value >> 57 != 0 {
                return Err(IndexError::BadPath { offset: self.offset });
            }
            byte = self.take(1)?[0];
            value = (value << 7) + (byte & 0x7f) as u64;
        }
        usize::try_from(value).map_err(|_| IndexError::BadPath { offset: self.offset })
    }
}

pub(crate) fn parse(bytes: &[u8], hash: HashKind) -> Result<Index, IndexError> {
    let hash_len = hash.oid_len();
    if bytes.len() < 12 + hash_len {
        return Err(IndexError::Truncated { offset: bytes.len() });
    }
    let (body, trailer) = bytes.split_at(bytes.len() - hash_len);
    if trailer.iter().any(|byte| *byte != 0) && hash.digest(body) != trailer {
        return Err(IndexError::ChecksumMismatch);
    }
    let mut cursor = Cursor { bytes: body, offset: 0 };
    if cursor.take(4)? != b"DIRC" {
        return Err(IndexError::BadSignature);
    }
    let version = cursor.u32()?;
    if !(2..=4).contains(&version) {
        return Err(IndexError::UnsupportedVersion(version));
    }
    let count = cursor.u32()? as usize;
    let mut entries = Vec::with_capacity(count.min(1 << 20));
    let mut previous: Vec<u8> = Vec::new();
    let mut first_unnamed = None;
    for _ in 0..count {
        let start = cursor.offset;
        let stat = StatData {
            ctime_s: cursor.u32()?,
            ctime_ns: cursor.u32()?,
            mtime_s: cursor.u32()?,
            mtime_ns: cursor.u32()?,
            dev: cursor.u32()?,
            ino: cursor.u32()?,
            uid: 0,
            gid: 0,
            size: 0,
        };
        let mode = cursor.u32()?;
        let uid = cursor.u32()?;
        let gid = cursor.u32()?;
        let size = cursor.u32()?;
        let stat = StatData { uid, gid, size, ..stat };
        let oid = cursor.take(hash_len)?.to_vec();
        let flags = cursor.u16()?;
        let extended_flags = if version >= 3 && flags & FLAG_EXTENDED != 0 { cursor.u16()? } else { 0 };
        let path = if version == 4 {
            let strip = cursor.varint()?;
            if strip > previous.len() {
                return Err(IndexError::BadPath { offset: cursor.offset });
            }
            let suffix = cursor.until_nul()?;
            let mut path = previous[..previous.len() - strip].to_vec();
            path.extend_from_slice(suffix);
            path
        } else {
            let declared = (flags & FLAG_NAME_MASK) as usize;
            let path = if declared < FLAG_NAME_MASK as usize {
                let path = cursor.take(declared)?.to_vec();
                if cursor.take(1)? != [0] {
                    return Err(IndexError::BadPath { offset: cursor.offset });
                }
                path
            } else {
                cursor.until_nul()?.to_vec()
            };
            let fixed = 40 + hash_len + if extended_flags != 0 || flags & FLAG_EXTENDED != 0 { 4 } else { 2 };
            let padded = (fixed + path.len() + 8) & !7;
            cursor.offset = start + padded;
            if cursor.offset > body.len() {
                return Err(IndexError::Truncated { offset: start });
            }
            path
        };
        if path.is_empty() {
            first_unnamed.get_or_insert(start);
        }
        previous.clone_from(&path);
        entries.push(Entry { stat, mode, oid, flags: flags & (FLAG_ASSUME_VALID | FLAG_STAGE_MASK), extended_flags, path });
    }
    let mut extensions = Vec::new();
    while cursor.offset + 8 <= body.len() {
        let signature: [u8; 4] = cursor.take(4)?.try_into().map_err(|_| IndexError::Truncated { offset: cursor.offset })?;
        let size = cursor.u32()? as usize;
        let data = cursor.take(size)?.to_vec();
        extensions.push(Extension { signature, data });
    }
    if cursor.offset != body.len() {
        return Err(IndexError::Truncated { offset: cursor.offset });
    }
    if let Some(structural) = extensions.iter().find(|extension| STRUCTURAL_EXTENSIONS.contains(&extension.signature)) {
        return Err(IndexError::RequiredExtension(structural.name()));
    }
    if let Some(offset) = first_unnamed {
        return Err(IndexError::BadPath { offset });
    }
    Ok(Index { version, hash, entries, extensions })
}
