use std::fmt;
use std::io;
use std::path::PathBuf;

#[derive(Debug)]
pub enum IndexError {
    Io { path: PathBuf, cause: io::Error },
    Truncated { offset: usize },
    BadSignature,
    UnsupportedVersion(u32),
    ChecksumMismatch,
    BadPath { offset: usize },
    RequiredExtension(String),
    Locked(PathBuf),
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, cause } => write!(f, "{}: {cause}", path.display()),
            Self::Truncated { offset } => write!(f, "the index file ends early at byte {offset}"),
            Self::BadSignature => write!(f, "the file is not a Git index"),
            Self::UnsupportedVersion(version) => write!(f, "index version {version} is not supported"),
            Self::ChecksumMismatch => write!(f, "the index checksum does not match its contents"),
            Self::BadPath { offset } => write!(f, "the index has an invalid path at byte {offset}"),
            Self::RequiredExtension(name) => write!(f, "the index uses the {name} extension, which is not supported yet (split or sparse index)"),
            Self::Locked(path) => write!(f, "{} exists; another Git process may be writing this index", path.display()),
        }
    }
}

impl std::error::Error for IndexError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { cause, .. } => Some(cause),
            _ => None,
        }
    }
}
