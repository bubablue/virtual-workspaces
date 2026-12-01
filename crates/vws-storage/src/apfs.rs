use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::FilesystemInfo;

const CLONE_NOFOLLOW: u32 = 0x0001;
const CLONE_NOOWNERCOPY: u32 = 0x0002;
const ATTR_BIT_MAP_COUNT: u16 = 5;
const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
const FSOPT_NOFOLLOW: u32 = 0x0000_0001;
const FSOPT_ATTR_CMN_EXTENDED: u32 = 0x0000_0020;

#[repr(C)]
struct AttrList {
    bitmapcount: u16,
    reserved: u16,
    commonattr: u32,
    volattr: u32,
    dirattr: u32,
    fileattr: u32,
    forkattr: u32,
}

unsafe extern "C" {
    fn clonefile(src: *const c_char, dst: *const c_char, flags: u32) -> c_int;
    fn getattrlist(path: *const c_char, attr_list: *mut c_void, attr_buf: *mut c_void, attr_buf_size: usize, options: u32) -> c_int;
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

pub fn clone(source: &Path, destination: &Path) -> io::Result<()> {
    let source = c_path(source)?;
    let destination = c_path(destination)?;
    let result = unsafe { clonefile(source.as_ptr(), destination.as_ptr(), CLONE_NOFOLLOW | CLONE_NOOWNERCOPY) };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

pub fn is_clone_unsupported(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(code) if code == libc::ENOTSUP || code == libc::EOPNOTSUPP)
}

pub fn is_cross_device(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EXDEV)
}

pub fn private_size(path: &Path) -> io::Result<u64> {
    let path = c_path(path)?;
    let mut request =
        AttrList { bitmapcount: ATTR_BIT_MAP_COUNT, reserved: 0, commonattr: ATTR_CMN_RETURNED_ATTRS, volattr: 0, dirattr: 0, fileattr: 0, forkattr: ATTR_CMNEXT_PRIVATESIZE };
    let mut buffer = [0u8; 64];
    let result = unsafe { getattrlist(path.as_ptr(), (&mut request as *mut AttrList).cast(), buffer.as_mut_ptr().cast(), buffer.len(), FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let length = u32::from_ne_bytes(buffer[0..4].try_into().unwrap_or_default()) as usize;
    let returned_fork = u32::from_ne_bytes(buffer[20..24].try_into().unwrap_or_default());
    if returned_fork & ATTR_CMNEXT_PRIVATESIZE == 0 || length < 32 {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "the filesystem did not report a private size"));
    }
    let size = i64::from_ne_bytes(buffer[24..32].try_into().unwrap_or_default());
    Ok(size.max(0) as u64)
}

pub fn filesystem(path: &Path) -> io::Result<FilesystemInfo> {
    let path = c_path(path)?;
    let mut stats = MaybeUninit::<libc::statfs>::uninit();
    let result = unsafe { libc::statfs(path.as_ptr(), stats.as_mut_ptr()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    let name = unsafe { CStr::from_ptr(stats.f_fstypename.as_ptr()) }.to_string_lossy().into_owned();
    let block = stats.f_bsize as u64;
    Ok(FilesystemInfo { name, free_bytes: stats.f_bavail.saturating_mul(block), total_bytes: stats.f_blocks.saturating_mul(block) })
}

pub fn case_sensitive(path: &Path) -> io::Result<bool> {
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the path contains a NUL byte"))?;
    let value = unsafe { libc::pathconf(c_path.as_ptr(), libc::_PC_CASE_SENSITIVE) };
    if value < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(value == 1)
}
