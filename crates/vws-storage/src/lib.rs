mod error;
mod walk;

#[cfg(target_os = "macos")]
mod apfs;
#[cfg(target_os = "macos")]
use apfs as sys;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as sys;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod unsupported;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
use unsupported as sys;

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub use error::StorageError;
pub use walk::{default_threads, walk};

#[derive(Debug, Clone)]
pub struct FilesystemInfo {
    pub name: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct Volume {
    pub device: u64,
    pub filesystem: FilesystemInfo,
}

#[derive(Debug, Clone)]
pub struct Probe {
    pub volume: Volume,
    pub clone_supported: bool,
    pub clone_error: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub private_bytes: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TreeClone {
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
}

fn clone_error(source: &Path, destination: &Path, cause: io::Error) -> StorageError {
    if cause.kind() == io::ErrorKind::Unsupported && cfg!(not(any(target_os = "macos", target_os = "linux"))) {
        StorageError::UnsupportedPlatform
    } else if sys::is_cross_device(&cause) {
        StorageError::CrossVolume { from: source.to_path_buf(), to: destination.to_path_buf() }
    } else if sys::is_clone_unsupported(&cause) {
        StorageError::CloneUnsupported { path: destination.to_path_buf(), cause }
    } else {
        StorageError::io(destination, cause)
    }
}

pub fn clone_path(source: &Path, destination: &Path) -> Result<(), StorageError> {
    sys::clone(source, destination).map_err(|cause| clone_error(source, destination, cause))
}

pub fn clone_tree(source: &Path, destination: &Path, threads: usize) -> Result<TreeClone, StorageError> {
    let root = fs::symlink_metadata(source).map_err(|cause| StorageError::io(source, cause))?;
    if !root.is_dir() {
        return Err(StorageError::UnsupportedFileType { path: source.to_path_buf() });
    }
    fs::create_dir(destination).map_err(|cause| StorageError::io(destination, cause))?;
    fs::set_permissions(destination, fs::Permissions::from_mode(root.mode() & 0o7777)).map_err(|cause| StorageError::io(destination, cause))?;
    let files = AtomicU64::new(0);
    let directories = AtomicU64::new(1);
    let symlinks = AtomicU64::new(0);
    walk(source, threads, |relative, metadata| {
        let from = source.join(relative);
        let to = destination.join(relative);
        let kind = metadata.file_type();
        if kind.is_dir() {
            fs::create_dir(&to).map_err(|cause| StorageError::io(&to, cause))?;
            fs::set_permissions(&to, fs::Permissions::from_mode(metadata.mode() & 0o7777)).map_err(|cause| StorageError::io(&to, cause))?;
            directories.fetch_add(1, Ordering::Relaxed);
            Ok(true)
        } else if kind.is_file() || kind.is_symlink() {
            clone_path(&from, &to)?;
            if kind.is_file() { &files } else { &symlinks }.fetch_add(1, Ordering::Relaxed);
            Ok(false)
        } else {
            Err(StorageError::UnsupportedFileType { path: from })
        }
    })?;
    Ok(TreeClone { files: files.into_inner(), directories: directories.into_inner(), symlinks: symlinks.into_inner() })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SplitClone {
    pub units: usize,
    pub directories_created: usize,
}

pub fn clone_split(source: &Path, destination: &Path, entries: &[PathBuf], threads: usize, target_units: usize) -> Result<SplitClone, StorageError> {
    let mut units: Vec<PathBuf> = entries.to_vec();
    let mut directories_created = 0;
    for _ in 0..3 {
        if units.len() >= target_units {
            break;
        }
        let mut expanded = Vec::with_capacity(units.len() * 8);
        let mut changed = false;
        for unit in units {
            let from = source.join(&unit);
            let metadata = fs::symlink_metadata(&from).map_err(|cause| StorageError::io(&from, cause))?;
            if !metadata.file_type().is_dir() {
                expanded.push(unit);
                continue;
            }
            let to = destination.join(&unit);
            fs::create_dir(&to).map_err(|cause| StorageError::io(&to, cause))?;
            fs::set_permissions(&to, fs::Permissions::from_mode(metadata.mode() & 0o7777)).map_err(|cause| StorageError::io(&to, cause))?;
            directories_created += 1;
            changed = true;
            let mut children = Vec::new();
            for child in fs::read_dir(&from).map_err(|cause| StorageError::io(&from, cause))? {
                children.push(unit.join(child.map_err(|cause| StorageError::io(&from, cause))?.file_name()));
            }
            children.sort();
            expanded.extend(children);
        }
        units = expanded;
        if !changed {
            break;
        }
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failure = std::sync::Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(|| {
                loop {
                    let position = next.fetch_add(1, Ordering::Relaxed);
                    let Some(unit) = units.get(position) else { return };
                    if let Err(error) = clone_path(&source.join(unit), &destination.join(unit)) {
                        failure.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert(error);
                        next.store(usize::MAX / 2, Ordering::Relaxed);
                        return;
                    }
                }
            });
        }
    });
    match failure.into_inner().unwrap_or_else(|p| p.into_inner()) {
        Some(error) => Err(error),
        None => Ok(SplitClone { units: units.len(), directories_created }),
    }
}

pub fn volume(path: &Path) -> Result<Volume, StorageError> {
    let metadata = fs::metadata(path).map_err(|cause| StorageError::io(path, cause))?;
    let filesystem = sys::filesystem(path).map_err(|cause| StorageError::io(path, cause))?;
    Ok(Volume { device: metadata.dev(), filesystem })
}

pub fn case_sensitive(path: &Path) -> Result<bool, StorageError> {
    sys::case_sensitive(path).map_err(|cause| StorageError::io(path, cause))
}

pub fn ensure_same_volume(first: &Path, second: &Path) -> Result<(), StorageError> {
    let a = fs::metadata(first).map_err(|cause| StorageError::io(first, cause))?.dev();
    let b = fs::metadata(second).map_err(|cause| StorageError::io(second, cause))?.dev();
    if a == b { Ok(()) } else { Err(StorageError::CrossVolume { from: first.to_path_buf(), to: second.to_path_buf() }) }
}

pub fn probe(directory: &Path) -> Result<Probe, StorageError> {
    let volume = volume(directory)?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
    let original = directory.join(format!(".vws-probe-{}-{stamp}", process::id()));
    let copy = directory.join(format!(".vws-probe-{}-{stamp}-clone", process::id()));
    fs::write(&original, b"vws clone probe").map_err(|cause| StorageError::io(&original, cause))?;
    let outcome = clone_path(&original, &copy);
    let _ = fs::remove_file(&copy);
    let _ = fs::remove_file(&original);
    Ok(Probe { volume, clone_supported: outcome.is_ok(), clone_error: outcome.err().map(|error| error.to_string()) })
}

pub fn private_size(path: &Path) -> Result<u64, StorageError> {
    sys::private_size(path).map_err(|cause| StorageError::io(path, cause))
}

pub fn measure(root: &Path, threads: usize) -> Result<Usage, StorageError> {
    let files = AtomicU64::new(0);
    let directories = AtomicU64::new(0);
    let symlinks = AtomicU64::new(0);
    let logical = AtomicU64::new(0);
    let allocated = AtomicU64::new(0);
    let private = AtomicU64::new(0);
    walk(root, threads, |relative, metadata| {
        let kind = metadata.file_type();
        if kind.is_dir() {
            directories.fetch_add(1, Ordering::Relaxed);
            return Ok(true);
        }
        if kind.is_symlink() {
            symlinks.fetch_add(1, Ordering::Relaxed);
        } else if kind.is_file() {
            files.fetch_add(1, Ordering::Relaxed);
            logical.fetch_add(metadata.len(), Ordering::Relaxed);
            allocated.fetch_add(metadata.blocks() * 512, Ordering::Relaxed);
            private.fetch_add(private_size(&root.join(relative))?, Ordering::Relaxed);
        }
        Ok(false)
    })?;
    Ok(Usage {
        files: files.into_inner(),
        directories: directories.into_inner(),
        symlinks: symlinks.into_inner(),
        logical_bytes: logical.into_inner(),
        allocated_bytes: allocated.into_inner(),
        private_bytes: private.into_inner(),
    })
}

pub fn exists(path: &Path) -> Result<bool, StorageError> {
    walk::not_found_is_none(fs::symlink_metadata(path)).map(|found| found.is_some()).map_err(|cause| StorageError::io(path, cause))
}

pub fn top_level_entries(root: &Path) -> Result<Vec<PathBuf>, StorageError> {
    let mut names = Vec::new();
    for entry in fs::read_dir(root).map_err(|cause| StorageError::io(root, cause))? {
        let entry = entry.map_err(|cause| StorageError::io(root, cause))?;
        names.push(PathBuf::from(entry.file_name()));
    }
    names.sort();
    Ok(names)
}
