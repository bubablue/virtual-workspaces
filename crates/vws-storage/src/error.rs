use std::fmt;
use std::io;
use std::path::PathBuf;

#[derive(Debug)]
pub enum StorageError {
    CloneUnsupported { path: PathBuf, cause: io::Error },
    CrossVolume { from: PathBuf, to: PathBuf },
    UnsupportedFileType { path: PathBuf },
    UnsupportedPlatform,
    Io { path: PathBuf, cause: io::Error },
}

impl StorageError {
    pub(crate) fn io(path: impl Into<PathBuf>, cause: io::Error) -> Self {
        Self::Io { path: path.into(), cause }
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CloneUnsupported { path, cause } => write!(f, "copy-on-write cloning is not available for {}: {cause}", path.display()),
            Self::CrossVolume { from, to } => write!(f, "{} and {} are on different volumes, so they cannot share blocks", from.display(), to.display()),
            Self::UnsupportedFileType { path } => write!(f, "{} is not a regular file, directory or symlink", path.display()),
            Self::UnsupportedPlatform => write!(f, "copy-on-write cloning is only implemented for macOS APFS and Linux btrfs or XFS"),
            Self::Io { path, cause } => write!(f, "{}: {cause}", path.display()),
        }
    }
}

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CloneUnsupported { cause, .. } | Self::Io { cause, .. } => Some(cause),
            _ => None,
        }
    }
}
