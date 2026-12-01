use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::{Error, Result};
use vws_store::{Fixup, FixupKind};

pub(crate) fn scan(tree: &Path, included: &[String], max_text_bytes: u64) -> Result<Vec<Fixup>> {
    let needle = tree.as_os_str().as_bytes().to_vec();
    let found = Mutex::new(Vec::new());
    let check = |relative: &Path, metadata: &fs::Metadata| -> Result<()> {
        let absolute = tree.join(relative);
        let kind = metadata.file_type();
        if kind.is_symlink() {
            let target = fs::read_link(&absolute).map_err(Error::io(format!("reading {}", absolute.display())))?;
            if target.is_absolute() && target.as_os_str().as_bytes().starts_with(&needle) {
                found.lock().unwrap_or_else(|p| p.into_inner()).push(Fixup { kind: FixupKind::Symlink, path: relative.to_path_buf() });
            }
        } else if kind.is_file() && metadata.len() <= max_text_bytes && metadata.len() >= needle.len() as u64 {
            let mut content = Vec::with_capacity(metadata.len() as usize);
            fs::File::open(&absolute).and_then(|mut file| file.read_to_end(&mut content)).map_err(Error::io(format!("reading {}", absolute.display())))?;
            if contains(&content, &needle) {
                let kind = if content.contains(&0) { FixupKind::Binary } else { FixupKind::Text };
                found.lock().unwrap_or_else(|p| p.into_inner()).push(Fixup { kind, path: relative.to_path_buf() });
            }
        }
        Ok(())
    };
    for entry in included {
        let relative = PathBuf::from(entry.trim_end_matches('/'));
        let absolute = tree.join(&relative);
        let metadata = match fs::symlink_metadata(&absolute) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.is_dir() {
            let failure = Mutex::new(None);
            vws_storage::walk(&absolute, vws_storage::default_threads(), |inner, metadata| {
                if let Err(error) = check(&relative.join(inner), metadata) {
                    failure.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert(error);
                }
                Ok(metadata.is_dir())
            })?;
            if let Some(error) = failure.into_inner().unwrap_or_else(|p| p.into_inner()) {
                return Err(error);
            }
        } else {
            check(&relative, &metadata)?;
        }
    }
    let mut fixups = found.into_inner().unwrap_or_else(|p| p.into_inner());
    fixups.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(fixups)
}

pub(crate) fn apply(tree: &Path, fixups: &[Fixup], workspace: &Path) -> Result<usize> {
    let needle = tree.as_os_str().as_bytes();
    let replacement = workspace.as_os_str().as_bytes();
    let mut applied = 0;
    for fixup in fixups {
        let target = workspace.join(&fixup.path);
        match fixup.kind {
            FixupKind::Symlink => {
                let link = fs::read_link(&target).map_err(Error::io(format!("reading {}", target.display())))?;
                let bytes = link.as_os_str().as_bytes();
                if let Some(rest) = bytes.strip_prefix(needle) {
                    let mut rewritten = replacement.to_vec();
                    rewritten.extend_from_slice(rest);
                    fs::remove_file(&target).map_err(Error::io(format!("replacing {}", target.display())))?;
                    symlink(std::ffi::OsStr::from_bytes(&rewritten), &target).map_err(Error::io(format!("linking {}", target.display())))?;
                    applied += 1;
                }
            }
            FixupKind::Text => {
                let content = fs::read(&target).map_err(Error::io(format!("reading {}", target.display())))?;
                let rewritten = replace_all(&content, needle, replacement);
                if rewritten != content {
                    let permissions = fs::metadata(&target).map_err(Error::io(format!("reading {}", target.display())))?.permissions();
                    fs::remove_file(&target).map_err(Error::io(format!("replacing {}", target.display())))?;
                    fs::write(&target, &rewritten).map_err(Error::io(format!("writing {}", target.display())))?;
                    fs::set_permissions(&target, permissions).map_err(Error::io(format!("writing {}", target.display())))?;
                    applied += 1;
                }
            }
            FixupKind::Binary => {}
        }
    }
    Ok(applied)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    find(haystack, needle, 0).is_some()
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let first = *needle.first()?;
    let mut position = from;
    while position + needle.len() <= haystack.len() {
        let offset = haystack[position..=haystack.len() - needle.len()].iter().position(|byte| *byte == first)?;
        let start = position + offset;
        if &haystack[start..start + needle.len()] == needle {
            return Some(start);
        }
        position = start + 1;
    }
    None
}

fn replace_all(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(haystack.len());
    let mut position = 0;
    while let Some(start) = find(haystack, needle, position) {
        out.extend_from_slice(&haystack[position..start]);
        out.extend_from_slice(replacement);
        position = start + needle.len();
    }
    out.extend_from_slice(&haystack[position..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_every_occurrence() {
        assert_eq!(replace_all(b"/a/tree/x:/a/tree/y", b"/a/tree", b"/ws"), b"/ws/x:/ws/y");
        assert_eq!(replace_all(b"nothing", b"/a/tree", b"/ws"), b"nothing");
        assert!(contains(b"xx/a/treeyy", b"/a/tree"));
        assert!(!contains(b"/a/tre", b"/a/tree"));
    }
}
