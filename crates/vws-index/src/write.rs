use crate::{FLAG_ASSUME_VALID, FLAG_EXTENDED, FLAG_NAME_MASK, FLAG_STAGE_MASK, Index};

pub(crate) fn serialize(index: &Index) -> Vec<u8> {
    let hash_len = index.hash.oid_len();
    let extended = index.entries.iter().any(|entry| entry.extended_flags != 0);
    let version: u32 = if extended { 3 } else { 2 };
    let mut out = Vec::with_capacity(12 + index.entries.len() * (72 + hash_len));
    out.extend_from_slice(b"DIRC");
    out.extend_from_slice(&version.to_be_bytes());
    out.extend_from_slice(&(index.entries.len() as u32).to_be_bytes());
    for entry in &index.entries {
        let start = out.len();
        let stat = &entry.stat;
        for value in [stat.ctime_s, stat.ctime_ns, stat.mtime_s, stat.mtime_ns, stat.dev, stat.ino, entry.mode, stat.uid, stat.gid, stat.size] {
            out.extend_from_slice(&value.to_be_bytes());
        }
        out.extend_from_slice(&entry.oid);
        let name_length = entry.path.len().min(FLAG_NAME_MASK as usize) as u16;
        let mut flags = (entry.flags & (FLAG_ASSUME_VALID | FLAG_STAGE_MASK)) | name_length;
        if entry.extended_flags != 0 {
            flags |= FLAG_EXTENDED;
        }
        out.extend_from_slice(&flags.to_be_bytes());
        if entry.extended_flags != 0 {
            out.extend_from_slice(&entry.extended_flags.to_be_bytes());
        }
        out.extend_from_slice(&entry.path);
        let fixed = 40 + hash_len + if entry.extended_flags != 0 { 4 } else { 2 };
        let padded = (fixed + entry.path.len() + 8) & !7;
        out.resize(start + padded, 0);
    }
    for extension in &index.extensions {
        out.extend_from_slice(&extension.signature);
        out.extend_from_slice(&(extension.data.len() as u32).to_be_bytes());
        out.extend_from_slice(&extension.data);
    }
    let checksum = index.hash.digest(&out);
    out.extend_from_slice(&checksum);
    out
}
