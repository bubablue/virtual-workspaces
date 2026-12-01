mod error;
mod read;
mod stat;
mod write;

use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

pub use error::IndexError;
pub use stat::StatData;

pub const FLAG_ASSUME_VALID: u16 = 0x8000;
pub const FLAG_EXTENDED: u16 = 0x4000;
pub const FLAG_STAGE_MASK: u16 = 0x3000;
pub const FLAG_NAME_MASK: u16 = 0x0fff;
pub const EXTENDED_SKIP_WORKTREE: u16 = 0x4000;
pub const EXTENDED_INTENT_TO_ADD: u16 = 0x2000;

pub const MODE_FILE: u32 = 0o100644;
pub const MODE_EXECUTABLE: u32 = 0o100755;
pub const MODE_SYMLINK: u32 = 0o120000;
pub const MODE_GITLINK: u32 = 0o160000;

pub const SIGNATURE_CACHE_TREE: [u8; 4] = *b"TREE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashKind {
    Sha1,
    Sha256,
}

impl HashKind {
    pub fn from_object_format(name: &str) -> Option<Self> {
        match name.trim() {
            "sha1" => Some(Self::Sha1),
            "sha256" => Some(Self::Sha256),
            _ => None,
        }
    }

    pub fn oid_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        }
    }

    pub fn digest(self, data: &[u8]) -> Vec<u8> {
        use sha1::Digest;
        match self {
            Self::Sha1 => sha1::Sha1::digest(data).to_vec(),
            Self::Sha256 => sha2::Sha256::digest(data).to_vec(),
        }
    }

    pub fn blob_id(self, content: &[u8]) -> Vec<u8> {
        let mut data = format!("blob {}\0", content.len()).into_bytes();
        data.extend_from_slice(content);
        self.digest(&data)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub stat: StatData,
    pub mode: u32,
    pub oid: Vec<u8>,
    pub flags: u16,
    pub extended_flags: u16,
    pub path: Vec<u8>,
}

impl Entry {
    pub fn stage(&self) -> u8 {
        ((self.flags & FLAG_STAGE_MASK) >> 12) as u8
    }

    pub fn assume_valid(&self) -> bool {
        self.flags & FLAG_ASSUME_VALID != 0
    }

    pub fn skip_worktree(&self) -> bool {
        self.extended_flags & EXTENDED_SKIP_WORKTREE != 0
    }

    pub fn intent_to_add(&self) -> bool {
        self.extended_flags & EXTENDED_INTENT_TO_ADD != 0
    }

    pub fn is_gitlink(&self) -> bool {
        self.mode & 0o170000 == MODE_GITLINK
    }

    pub fn is_symlink(&self) -> bool {
        self.mode & 0o170000 == MODE_SYMLINK
    }

    pub fn oid_hex(&self) -> String {
        hex(&self.oid)
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extension {
    pub signature: [u8; 4],
    pub data: Vec<u8>,
}

impl Extension {
    pub fn is_optional(&self) -> bool {
        self.signature[0].is_ascii_uppercase()
    }

    pub fn name(&self) -> String {
        String::from_utf8_lossy(&self.signature).into_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    pub version: u32,
    pub hash: HashKind,
    pub entries: Vec<Entry>,
    pub extensions: Vec<Extension>,
}

impl Index {
    pub fn parse(bytes: &[u8], hash: HashKind) -> Result<Self, IndexError> {
        read::parse(bytes, hash)
    }

    pub fn read(path: &Path, hash: HashKind) -> Result<Self, IndexError> {
        let bytes = fs::read(path).map_err(|cause| IndexError::Io { path: path.to_path_buf(), cause })?;
        Self::parse(&bytes, hash)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        write::serialize(self)
    }

    pub fn retain_portable_extensions(&mut self) -> Result<Vec<String>, IndexError> {
        let mut dropped = Vec::new();
        let mut kept = Vec::new();
        for extension in self.extensions.drain(..) {
            if extension.signature == SIGNATURE_CACHE_TREE {
                kept.push(extension);
            } else if extension.is_optional() {
                dropped.push(extension.name());
            } else {
                return Err(IndexError::RequiredExtension(extension.name()));
            }
        }
        self.extensions = kept;
        Ok(dropped)
    }

    pub fn write_locked(&self, path: &Path) -> Result<(), IndexError> {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "index".into());
        let lock = path.with_file_name(format!("{name}.lock"));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
            .map_err(|cause| if cause.kind() == io::ErrorKind::AlreadyExists { IndexError::Locked(lock.clone()) } else { IndexError::Io { path: lock.clone(), cause } })?;
        let outcome = file.write_all(&self.to_bytes()).and_then(|_| file.flush()).and_then(|_| fs::rename(&lock, path));
        if let Err(cause) = outcome {
            let _ = fs::remove_file(&lock);
            return Err(IndexError::Io { path: path.to_path_buf(), cause });
        }
        Ok(())
    }
}
