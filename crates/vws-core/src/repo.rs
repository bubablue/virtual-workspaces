use std::path::{Path, PathBuf};

use vws_git::Git;

use crate::support::{now_seconds, short_hash};
use crate::{Error, Result};
use vws_store::RepoRecord;

pub(crate) struct Located {
    pub root: PathBuf,
    pub common_dir: PathBuf,
}

pub(crate) fn locate(path: &Path) -> Result<Located> {
    let path = path.canonicalize().map_err(Error::io(format!("resolving {}", path.display())))?;
    let git = Git::new(&path);
    if git.text(["rev-parse", "--is-bare-repository"])? == "true" {
        return Err(Error::Unsupported(format!("{} is a bare repository; register a checkout instead", path.display())));
    }
    let root = git.path(["rev-parse", "--show-toplevel"])?;
    let common_dir = git.path(["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let root = root.canonicalize().map_err(Error::io(format!("resolving {}", root.display())))?;
    let common_dir = common_dir.canonicalize().map_err(Error::io(format!("resolving {}", common_dir.display())))?;
    Ok(Located { root, common_dir })
}

pub(crate) fn inspect(path: &Path, base: Option<&str>) -> Result<RepoRecord> {
    let Located { root, common_dir } = locate(path)?;
    let git = Git::new(&root);
    let object_format = git.text(["rev-parse", "--show-object-format"])?;
    if vws_index::HashKind::from_object_format(&object_format).is_none() {
        return Err(Error::Unsupported(format!("object format {object_format} is not supported")));
    }
    let (sparse, _) = git.capture(["config", "--bool", "core.sparseCheckout"], None)?;
    if String::from_utf8_lossy(&sparse.stdout).trim() == "true" {
        return Err(Error::Unsupported("sparse checkouts are not supported yet".into()));
    }
    let main_root = if common_dir.file_name().is_some_and(|name| name == ".git") { common_dir.parent().map(Path::to_path_buf).unwrap_or(root.clone()) } else { root.clone() };
    let name = main_root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "repo".into());
    let base = match base {
        Some(base) => base.to_string(),
        None => default_base(&git)?,
    };
    Ok(RepoRecord {
        id: short_hash(common_dir.as_os_str().as_encoded_bytes()),
        name,
        root: main_root,
        common_dir,
        object_format,
        base,
        added_at: now_seconds(),
        manages_maintenance: false,
        gc_auto_before: None,
    })
}

fn default_base(git: &Git) -> Result<String> {
    let (remote_head, _) = git.capture(["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"], None)?;
    if remote_head.success() {
        let text = String::from_utf8_lossy(&remote_head.stdout).trim().to_string();
        return Ok(text.strip_prefix("origin/").unwrap_or(&text).to_string());
    }
    let (head, _) = git.capture(["symbolic-ref", "--quiet", "--short", "HEAD"], None)?;
    if head.success() {
        return Ok(String::from_utf8_lossy(&head.stdout).trim().to_string());
    }
    Err(Error::Invalid("could not tell the default branch; pass --base".into()))
}

pub(crate) fn resolve_base(git: &Git, base: &str) -> Result<(String, String)> {
    for candidate in [format!("refs/remotes/origin/{base}"), format!("refs/heads/{base}"), base.to_string()] {
        if let Some(commit) = git.resolve_commit(&candidate)? {
            return Ok((candidate, commit));
        }
    }
    Err(Error::NotFound(format!("{base} does not name a branch or commit")))
}

pub(crate) fn has_origin(git: &Git) -> Result<bool> {
    Ok(git.capture(["remote", "get-url", "origin"], None)?.0.success())
}

pub(crate) fn refuse_case_collisions(git: &Git, commit: &str, volume: &Path) -> Result<()> {
    if vws_storage::case_sensitive(volume).unwrap_or(false) {
        return Ok(());
    }
    let listing = git.run(["ls-tree", "-r", "-z", "--name-only", "--full-tree", commit])?;
    let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut collisions = Vec::new();
    for path in listing.split(|byte| *byte == 0).filter(|path| !path.is_empty()) {
        let text = String::from_utf8_lossy(path).into_owned();
        match seen.get(&text.to_lowercase()) {
            Some(first) => collisions.push(format!("{first} and {text}")),
            None => {
                seen.insert(text.to_lowercase(), text);
            }
        }
    }
    if collisions.is_empty() {
        return Ok(());
    }
    Err(Error::Unsupported(format!(
        "{} has paths that differ only by case, which can't coexist on this case-insensitive volume: {}",
        &commit[..commit.len().min(10)],
        collisions.join("; ")
    )))
}
