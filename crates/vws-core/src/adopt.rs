use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use vws_git::Git;
use vws_index::{HashKind, Index, StatData};

use crate::support::{parallel_map, wait_until_after};
use crate::{Error, Result};

pub(crate) struct Adoption {
    pub index: Index,
    pub adopted: usize,
    pub smudged: usize,
    pub dropped_extensions: Vec<String>,
}

fn relative(path: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(path))
}

fn index_mtime(path: &Path) -> Result<(u32, u32)> {
    let metadata = fs::metadata(path).map_err(Error::io(format!("reading {}", path.display())))?;
    Ok((metadata.mtime() as u32, metadata.mtime_nsec() as u32))
}

fn same_kind(a: &Metadata, b: &Metadata) -> bool {
    a.file_type().is_symlink() == b.file_type().is_symlink() && a.file_type().is_file() == b.file_type().is_file() && (a.mode() & 0o111 != 0) == (b.mode() & 0o111 != 0)
}

pub(crate) fn reject_unsupported_entries(index: &Index) -> Result<()> {
    if index.entries.iter().any(|entry| entry.skip_worktree()) {
        return Err(Error::Unsupported("sparse checkouts are not supported yet".into()));
    }
    if let Some(entry) = index.entries.iter().find(|entry| entry.stage() != 0) {
        return Err(Error::Dirty(format!("{} has unresolved conflicts", String::from_utf8_lossy(&entry.path))));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Missing {
    Refuse,
    Smudge,
}

pub(crate) fn adopt(template_index: &Path, template_tree: &Path, hash: HashKind, workspace: &Path, missing: Missing) -> Result<Adoption> {
    let mut index = Index::read(template_index, hash)?;
    reject_unsupported_entries(&index)?;
    let dropped_extensions = index.retain_portable_extensions()?;
    let written = index_mtime(template_index)?;
    let stats = parallel_map(&index.entries, |entry| {
        let path = relative(&entry.path);
        let target = workspace.join(path);
        let cloned = match fs::symlink_metadata(&target) {
            Ok(cloned) => cloned,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && missing == Missing::Smudge => return Ok((StatData::default(), true)),
            Err(error) => return Err(Error::Io { context: format!("{} is missing from the workspace", target.display()), cause: error }),
        };
        let trusted = match fs::symlink_metadata(template_tree.join(path)) {
            Ok(original) => {
                entry.stat.matches(&StatData::from_metadata(&original))
                    && !entry.stat.is_racy(written)
                    && !entry.assume_valid()
                    && original.len() == cloned.len()
                    && same_kind(&original, &cloned)
            }
            Err(_) => false,
        };
        Ok(if trusted { (StatData::from_metadata(&cloned), false) } else { (StatData::default(), true) })
    })?;
    let mut smudged = 0;
    for (entry, (stat, was_smudged)) in index.entries.iter_mut().zip(stats) {
        entry.stat = stat;
        smudged += usize::from(was_smudged);
    }
    let adopted = index.entries.len() - smudged;
    Ok(Adoption { index, adopted, smudged, dropped_extensions })
}

pub(crate) fn write_after_files(index: &Index, path: &Path) -> Result<()> {
    let newest = index.entries.iter().map(|entry| entry.stat.mtime_s).max().unwrap_or(0);
    wait_until_after(newest);
    index.write_locked(path)?;
    Ok(())
}

pub(crate) fn settle(git: &Git, tree: &Path, index_path: &Path, hash: HashKind) -> Result<usize> {
    let mut index = Index::read(index_path, hash)?;
    reject_unsupported_entries(&index)?;
    index.retain_portable_extensions()?;
    let written = index_mtime(index_path)?;
    let current = parallel_map(&index.entries, |entry| {
        let target = tree.join(relative(&entry.path));
        let metadata = fs::symlink_metadata(&target).map_err(Error::io(format!("{} is missing from the template", target.display())))?;
        let stat = StatData::from_metadata(&metadata);
        let verified = entry.stat.matches(&stat) && !entry.stat.is_racy(written);
        Ok((stat, verified, metadata.file_type().is_symlink()))
    })?;
    let mut files = Vec::new();
    for (position, (entry, (_, verified, is_symlink))) in index.entries.iter().zip(&current).enumerate() {
        if *verified {
            continue;
        }
        if entry.is_gitlink() {
            if !tree.join(relative(&entry.path)).is_dir() {
                return Err(Error::Dirty(format!("submodule folder {} is missing from the template", String::from_utf8_lossy(&entry.path))));
            }
            continue;
        }
        if *is_symlink {
            let target = fs::read_link(tree.join(relative(&entry.path))).map_err(Error::io("reading a template symlink"))?;
            if hash.blob_id(target.as_os_str().as_bytes()) != entry.oid {
                return Err(Error::Dirty(format!(
                    "template symlink {} does not match its commit; setup steps must not change tracked files",
                    String::from_utf8_lossy(&entry.path)
                )));
            }
        } else {
            if entry.path.contains(&b'\n') {
                return Err(Error::Unsupported(format!("path with a newline: {}", String::from_utf8_lossy(&entry.path))));
            }
            files.push(position);
        }
    }
    if !files.is_empty() {
        let mut input = Vec::new();
        for position in &files {
            input.extend_from_slice(&index.entries[*position].path);
            input.push(b'\n');
        }
        let output = git.run_with_input(["hash-object", "--stdin-paths"], Some(&input))?;
        let hashes: Vec<&[u8]> = output.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()).collect();
        if hashes.len() != files.len() {
            return Err(Error::State("git hash-object returned an unexpected number of hashes".into()));
        }
        for (position, hex) in files.iter().zip(hashes) {
            let entry = &index.entries[*position];
            if hex != entry.oid_hex().as_bytes() {
                return Err(Error::Dirty(format!("template file {} does not match its commit; setup steps must not change tracked files", String::from_utf8_lossy(&entry.path))));
            }
        }
    }
    let rehashed = index.entries.iter().zip(&current).filter(|(_, (_, verified, _))| !verified).count();
    for (entry, (stat, _, _)) in index.entries.iter_mut().zip(current) {
        entry.stat = stat;
    }
    write_after_files(&index, index_path)?;
    Ok(rehashed)
}
