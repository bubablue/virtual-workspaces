#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use vws_storage::{StorageError, clone_path, clone_tree, measure, private_size, probe};

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("vws-storage-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pattern(size: usize) -> Vec<u8> {
    (0..size).map(|i| (i * 31 % 251) as u8).collect()
}

#[test]
fn probe_reports_a_copy_on_write_filesystem_with_clone_support() {
    let scratch = Scratch::new();
    let result = probe(&scratch.0).unwrap();
    let expected: &[&str] = if cfg!(target_os = "macos") { &["apfs"] } else { &["btrfs", "xfs"] };
    assert!(expected.contains(&result.volume.filesystem.name.as_str()), "{}", result.volume.filesystem.name);
    assert!(result.clone_supported, "{:?}", result.clone_error);
}

#[test]
fn cloned_file_shares_blocks_until_written() {
    let scratch = Scratch::new();
    let original = scratch.0.join("original.bin");
    let copy = scratch.0.join("copy.bin");
    let data = pattern(4 << 20);
    fs::write(&original, &data).unwrap();
    clone_path(&original, &copy).unwrap();

    assert_eq!(fs::read(&copy).unwrap(), data);
    assert_eq!(private_size(&copy).unwrap(), 0);
    assert_eq!(private_size(&original).unwrap(), 0);

    let mut file = fs::OpenOptions::new().write(true).open(&copy).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(&[0xAB; 4096]).unwrap();
    file.sync_all().unwrap();
    drop(file);

    assert_eq!(fs::read(&original).unwrap(), data);
    assert_eq!(&fs::read(&copy).unwrap()[..4096], &[0xAB; 4096]);
    let changed = private_size(&copy).unwrap();
    assert!(changed > 0 && changed < 1 << 20, "private size after one-block write was {changed}");
}

#[test]
fn clone_preserves_modification_time_and_mode() {
    let scratch = Scratch::new();
    let original = scratch.0.join("script.sh");
    fs::write(&original, b"#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(&original, fs::Permissions::from_mode(0o755)).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let copy = scratch.0.join("script-copy.sh");
    clone_path(&original, &copy).unwrap();
    let a = fs::symlink_metadata(&original).unwrap();
    let b = fs::symlink_metadata(&copy).unwrap();
    assert_eq!((a.mtime(), a.mtime_nsec()), (b.mtime(), b.mtime_nsec()));
    assert_eq!(a.mode() & 0o777, b.mode() & 0o777);
    assert_ne!(a.ino(), b.ino());
}

#[test]
fn existing_destination_is_an_error_not_an_overwrite() {
    let scratch = Scratch::new();
    let original = scratch.0.join("a");
    let copy = scratch.0.join("b");
    fs::write(&original, b"a").unwrap();
    fs::write(&copy, b"b").unwrap();
    let error = clone_path(&original, &copy).unwrap_err();
    assert!(matches!(error, StorageError::Io { .. }), "{error}");
    assert_eq!(fs::read(&copy).unwrap(), b"b");
}

fn sample_tree(root: &std::path::Path) {
    fs::create_dir_all(root.join("src/nested")).unwrap();
    fs::write(root.join("README.md"), b"readme").unwrap();
    fs::write(root.join("src/nested/file with spaces.txt"), pattern(70_000)).unwrap();
    fs::write(root.join("src/run.sh"), b"#!/bin/sh\n").unwrap();
    fs::set_permissions(root.join("src/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("src/run.sh", root.join("current")).unwrap();
    symlink("/absolute/target", root.join("src/abs")).unwrap();
}

fn assert_same_tree(a: &std::path::Path, b: &std::path::Path) {
    for relative in ["README.md", "src/nested/file with spaces.txt", "src/run.sh"] {
        assert_eq!(fs::read(a.join(relative)).unwrap(), fs::read(b.join(relative)).unwrap(), "{relative}");
    }
    assert_eq!(fs::read_link(b.join("current")).unwrap(), PathBuf::from("src/run.sh"));
    assert_eq!(fs::read_link(b.join("src/abs")).unwrap(), PathBuf::from("/absolute/target"));
    assert_eq!(fs::symlink_metadata(b.join("src/run.sh")).unwrap().mode() & 0o777, 0o755);
}

#[test]
fn directory_clone_and_per_file_clone_produce_the_same_tree() {
    let scratch = Scratch::new();
    let source = scratch.0.join("source");
    sample_tree(&source);

    let native = scratch.0.join("native");
    clone_path(&source, &native).unwrap();
    assert_same_tree(&source, &native);

    let per_file = scratch.0.join("per-file");
    let stats = clone_tree(&source, &per_file, 4).unwrap();
    assert_same_tree(&source, &per_file);
    assert_eq!((stats.files, stats.symlinks, stats.directories), (3, 2, 3));

    fs::write(native.join("README.md"), b"changed").unwrap();
    assert_eq!(fs::read(source.join("README.md")).unwrap(), b"readme");
    assert_eq!(fs::read(per_file.join("README.md")).unwrap(), b"readme");
}

#[test]
fn measure_counts_shared_blocks_as_not_private() {
    let scratch = Scratch::new();
    let source = scratch.0.join("source");
    sample_tree(&source);
    fs::write(source.join("big.bin"), pattern(2 << 20)).unwrap();
    let copy = scratch.0.join("copy");
    clone_path(&source, &copy).unwrap();
    let usage = measure(&copy, 4).unwrap();
    assert_eq!(usage.files, 4);
    assert_eq!(usage.symlinks, 2);
    assert!(usage.logical_bytes > 2 << 20);
    assert_eq!(usage.private_bytes, 0);
}
