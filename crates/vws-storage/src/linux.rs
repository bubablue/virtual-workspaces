use std::ffi::{CString, c_int, c_ulong};
use std::fs::{self, File, FileTimes, Metadata, OpenOptions, Permissions};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::Path;

use crate::FilesystemInfo;

const FICLONE: c_ulong = 0x4004_9409;
const FS_IOC_FIEMAP: c_ulong = 0xC020_660B;
const FS_IOC_GETFLAGS: c_ulong = 0x8008_6601;
const FS_CASEFOLD_FL: u32 = 0x4000_0000;
const FIEMAP_FLAG_SYNC: u32 = 0x0001;
const FIEMAP_EXTENT_LAST: u32 = 0x0001;
const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x0200;
const FIEMAP_EXTENT_SHARED: u32 = 0x2000;
const EXTENTS_PER_CALL: usize = 64;

const FILESYSTEMS: [(u32, &str); 12] = [
    (0x9123_683E, "btrfs"),
    (0x5846_5342, "xfs"),
    (0x0000_EF53, "ext4"),
    (0x0102_1994, "tmpfs"),
    (0x794C_7630, "overlay"),
    (0xF2F5_2010, "f2fs"),
    (0x2FC1_2FC1, "zfs"),
    (0xCA45_1A4E, "bcachefs"),
    (0x0000_6969, "nfs"),
    (0x6573_5546, "fuse"),
    (0x0000_4D44, "vfat"),
    (0x5346_544E, "ntfs"),
];

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FiemapExtent {
    logical: u64,
    physical: u64,
    length: u64,
    reserved64: [u64; 2],
    flags: u32,
    reserved: [u32; 3],
}

#[repr(C)]
struct Fiemap {
    start: u64,
    length: u64,
    flags: u32,
    mapped_extents: u32,
    extent_count: u32,
    reserved: u32,
    extents: [FiemapExtent; EXTENTS_PER_CALL],
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

fn unsupported_type() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "not a regular file, directory or symlink")
}

pub fn clone(source: &Path, destination: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    let kind = metadata.file_type();
    if kind.is_file() {
        clone_file(source, destination, &metadata)
    } else if kind.is_symlink() {
        symlink(fs::read_link(source)?, destination)
    } else if kind.is_dir() {
        clone_directory(source, destination, &metadata)
    } else {
        Err(unsupported_type())
    }
}

fn clone_file(source: &Path, destination: &Path, metadata: &Metadata) -> io::Result<()> {
    let input = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(source)?;
    let output = OpenOptions::new().write(true).create_new(true).mode(metadata.mode() & 0o7777).open(destination)?;
    let cloned = unsafe { libc::ioctl(output.as_raw_fd(), FICLONE as _, input.as_raw_fd()) };
    let finished = if cloned == 0 { finish_file(&output, metadata) } else { Err(io::Error::last_os_error()) };
    if finished.is_err() {
        drop(output);
        let _ = fs::remove_file(destination);
    }
    finished
}

fn finish_file(output: &File, metadata: &Metadata) -> io::Result<()> {
    output.set_permissions(Permissions::from_mode(metadata.mode() & 0o7777))?;
    output.set_times(FileTimes::new().set_accessed(metadata.accessed()?).set_modified(metadata.modified()?))
}

fn clone_directory(source: &Path, destination: &Path, metadata: &Metadata) -> io::Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let child = entry.metadata()?;
        let kind = child.file_type();
        if kind.is_file() {
            clone_file(&from, &to, &child)?;
        } else if kind.is_symlink() {
            symlink(fs::read_link(&from)?, &to)?;
        } else if kind.is_dir() {
            clone_directory(&from, &to, &child)?;
        } else {
            return Err(unsupported_type());
        }
    }
    fs::set_permissions(destination, Permissions::from_mode(metadata.mode() & 0o7777))
}

pub fn is_clone_unsupported(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(code) if code == libc::EOPNOTSUPP || code == libc::ENOTTY || code == libc::EINVAL || code == libc::ENOSYS)
}

pub fn is_cross_device(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EXDEV)
}

pub fn private_size(path: &Path) -> io::Result<u64> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)?;
    let mut private = 0u64;
    let mut start = 0u64;
    loop {
        let mut map = Fiemap {
            start,
            length: u64::MAX - start,
            flags: FIEMAP_FLAG_SYNC,
            mapped_extents: 0,
            extent_count: EXTENTS_PER_CALL as u32,
            reserved: 0,
            extents: [FiemapExtent::default(); EXTENTS_PER_CALL],
        };
        let result = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, &mut map as *mut Fiemap) };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        let mapped = &map.extents[..(map.mapped_extents as usize).min(EXTENTS_PER_CALL)];
        for extent in mapped {
            if extent.flags & (FIEMAP_EXTENT_SHARED | FIEMAP_EXTENT_DATA_INLINE) == 0 {
                private += extent.length;
            }
        }
        match mapped.last() {
            Some(last) if last.flags & FIEMAP_EXTENT_LAST == 0 && mapped.len() == EXTENTS_PER_CALL => start = last.logical + last.length,
            _ => return Ok(private),
        }
    }
}

pub fn filesystem(path: &Path) -> io::Result<FilesystemInfo> {
    let path = c_path(path)?;
    let mut stats = MaybeUninit::<libc::statfs>::uninit();
    let result = unsafe { libc::statfs(path.as_ptr(), stats.as_mut_ptr()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    let magic = (stats.f_type as u64 & 0xFFFF_FFFF) as u32;
    let name = FILESYSTEMS.iter().find(|(known, _)| *known == magic).map(|(_, name)| name.to_string()).unwrap_or_else(|| format!("0x{magic:x}"));
    let block = stats.f_bsize as u64;
    Ok(FilesystemInfo { name, free_bytes: stats.f_bavail.saturating_mul(block), total_bytes: stats.f_blocks.saturating_mul(block) })
}

pub fn case_sensitive(path: &Path) -> io::Result<bool> {
    let file = File::open(path)?;
    let mut flags: c_int = 0;
    let result = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_GETFLAGS as _, &mut flags as *mut c_int) };
    if result != 0 {
        return Ok(true);
    }
    Ok(flags as u32 & FS_CASEFOLD_FL == 0)
}
