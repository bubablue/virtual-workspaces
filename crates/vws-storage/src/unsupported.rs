use std::io;
use std::path::Path;

use crate::FilesystemInfo;

fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "copy-on-write cloning is only implemented for macOS APFS and Linux btrfs or XFS")
}

pub fn clone(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(unsupported())
}

pub fn is_clone_unsupported(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported
}

pub fn is_cross_device(_error: &io::Error) -> bool {
    false
}

pub fn private_size(_path: &Path) -> io::Result<u64> {
    Err(unsupported())
}

pub fn filesystem(_path: &Path) -> io::Result<FilesystemInfo> {
    Err(unsupported())
}

pub fn case_sensitive(_path: &Path) -> io::Result<bool> {
    Ok(true)
}
