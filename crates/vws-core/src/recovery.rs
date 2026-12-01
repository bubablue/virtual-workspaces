use std::fs::{self, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use vws_git::{Git, retry_on_contention};
use vws_store::{Operation, Store};

use crate::home::Home;
use crate::journal::{CREATE, LOCK_PREFIX, RECORDED, REMOVE, STAGING_PREFIX, TEMPLATE, lock_path, open_lock};
use crate::support::{Lock, now_seconds};
use crate::{Error, Result, workspace};

pub(crate) const ROLLED_BACK: &str = "rolled_back";
pub(crate) const RECOVERED: &str = "recovered";
pub(crate) const ABANDONED: &str = "abandoned";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CreateDetail {
    pub repo_id: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub start_commit: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RemoveDetail {
    pub repo_id: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub trash: PathBuf,
    pub delete_branch: bool,
    pub force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TemplateDetail {
    pub repo_id: String,
    pub directory: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveredOperation {
    pub id: i64,
    pub kind: String,
    pub subject_id: String,
    pub step: Option<String>,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn detail<T: DeserializeOwned>(operation: &Operation) -> Result<T> {
    serde_json::from_value(operation.detail.clone()).map_err(|error| Error::State(format!("operation {} has an unreadable detail: {error}", operation.id)))
}

pub(crate) fn remove_tree(path: &Path) -> Result<()> {
    for _ in 0..5 {
        let outcome = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
            Ok(_) => fs::remove_file(path),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => Err(error),
        };
        match outcome {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(Error::Io { context: format!("deleting {}", path.display()), cause: error }),
        }
    }
    if fs::symlink_metadata(path).is_ok() { Err(Error::State(format!("{} kept reappearing while it was deleted", path.display()))) } else { Ok(()) }
}

fn repo_git(store: &Store, repo_id: &str) -> Result<(vws_store::RepoRecord, Git)> {
    let repo = store.repo(repo_id)?.ok_or_else(|| Error::State(format!("repository {repo_id} is no longer registered")))?;
    let git = Git::new(&repo.root);
    Ok((repo, git))
}

pub(crate) fn undo_create(home: &Home, store: &Store, operation: &Operation, others: &[Operation]) -> Result<&'static str> {
    let detail: CreateDetail = detail(operation)?;
    if store.workspace(&operation.subject_id)?.is_some() {
        store.finish_operation(operation.id, "done", now_seconds())?;
        return Ok("done");
    }
    let (repo, git) = repo_git(store, &detail.repo_id)?;
    let recorded = store.workspaces(Some(&repo.id))?;
    let pending: Vec<CreateDetail> = others.iter().filter(|other| other.kind == CREATE && other.id != operation.id).filter_map(|other| self::detail(other).ok()).collect();
    let path_claimed = recorded.iter().any(|w| w.path == detail.path) || pending.iter().any(|other| other.path == detail.path);
    let branch_claimed =
        recorded.iter().any(|w| w.branch.is_some() && w.branch == detail.branch) || pending.iter().any(|other| other.branch.is_some() && other.branch == detail.branch);
    if !path_claimed && vws_storage::exists(&detail.path)? {
        let trash = home.trash().join(format!("{}-undone-{}", operation.subject_id, crate::support::new_id()));
        crate::trash::move_then_delete(&detail.path, &trash)?;
    }
    let _lock = Lock::acquire(&home.repo_lock(&repo.id))?;
    retry_on_contention(|| git.run(["worktree", "prune"]))?;
    let may_have_branch = matches!(operation.step.as_deref(), Some("index_written" | "branch_created" | RECORDED));
    if let Some(branch) = detail.branch.as_deref().filter(|_| may_have_branch && !branch_claimed)
        && git.branch_exists(branch)?
        && git.resolve_commit(&format!("refs/heads/{branch}"))?.as_deref() == Some(detail.start_commit.as_str())
    {
        retry_on_contention(|| git.run(["branch", "-D", branch]))?;
    }
    store.finish_operation(operation.id, ROLLED_BACK, now_seconds())?;
    Ok(ROLLED_BACK)
}

pub(crate) fn complete_remove(home: &Home, store: &Store, operation: &Operation) -> Result<&'static str> {
    let detail: RemoveDetail = detail(operation)?;
    let Some(record) = store.workspace(&operation.subject_id)? else {
        crate::trash::delete(detail.trash.clone());
        store.finish_operation(operation.id, RECOVERED, now_seconds())?;
        return Ok(RECOVERED);
    };
    let (repo, git) = repo_git(store, &detail.repo_id)?;
    if vws_storage::exists(&detail.path)? {
        if !detail.force && workspace::unsaved_work(&record).is_err() {
            store.finish_operation(operation.id, ABANDONED, now_seconds())?;
            return Ok(ABANDONED);
        }
        crate::trash::move_then_delete(&detail.path, &detail.trash)?;
    } else {
        crate::trash::delete(detail.trash.clone());
    }
    let _lock = Lock::acquire(&home.repo_lock(&repo.id))?;
    retry_on_contention(|| git.run(["worktree", "prune"]))?;
    if let Some(branch) = detail.branch.as_deref().filter(|_| detail.delete_branch) {
        let flag = if detail.force { "-D" } else { "-d" };
        let _ = retry_on_contention(|| git.run(["branch", flag, branch]));
    }
    store.remove_workspace_and_finish(&record.id, operation.id, RECORDED, RECOVERED, now_seconds())?;
    Ok(RECOVERED)
}

pub(crate) fn undo_template(home: &Home, store: &Store, operation: &Operation) -> Result<&'static str> {
    let detail: TemplateDetail = detail(operation)?;
    if store.template(&operation.subject_id)?.is_some() {
        store.finish_operation(operation.id, "done", now_seconds())?;
        return Ok("done");
    }
    if detail.directory.starts_with(home.templates()) {
        remove_tree(&detail.directory)?;
    }
    store.finish_operation(operation.id, ROLLED_BACK, now_seconds())?;
    Ok(ROLLED_BACK)
}

fn sweep_lock_files(home: &Home) -> Result<()> {
    let entries = match fs::read_dir(home.locks()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::Io { context: format!("reading {}", home.locks().display()), cause: error }),
    };
    for entry in entries {
        let entry = entry.map_err(Error::io(format!("reading {}", home.locks().display())))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(LOCK_PREFIX) && !name.starts_with(STAGING_PREFIX) {
            continue;
        }
        let Ok(lock) = open_lock(&entry.path()) else { continue };
        if lock.try_lock().is_ok() {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

pub(crate) fn recover_all(home: &Home, store: &Store) -> Result<Vec<RecoveredOperation>> {
    let running = store.running_operations()?;
    if running.is_empty() {
        sweep_lock_files(home)?;
        return Ok(Vec::new());
    }
    let mut abandoned = Vec::new();
    let mut alive = Vec::new();
    for operation in running {
        let Some(path) = lock_path(home, &operation) else {
            abandoned.push((operation, None));
            continue;
        };
        let lock = open_lock(&path)?;
        match lock.try_lock() {
            Ok(()) => abandoned.push((operation, Some((path, lock)))),
            Err(TryLockError::WouldBlock) => alive.push(operation),
            Err(TryLockError::Error(error)) => return Err(Error::Io { context: format!("locking {}", path.display()), cause: error }),
        }
    }
    let mut report = Vec::new();
    for (operation, lock) in abandoned {
        let still_running = store.running_operations()?.into_iter().find(|current| current.id == operation.id);
        if let Some(operation) = still_running {
            let outcome = match operation.kind.as_str() {
                CREATE => undo_create(home, store, &operation, &alive),
                REMOVE => complete_remove(home, store, &operation),
                TEMPLATE => undo_template(home, store, &operation),
                other => Err(Error::State(format!("operation {} has an unknown kind {other}", operation.id))),
            };
            let (outcome, error) = match outcome {
                Ok(outcome) => (outcome.to_string(), None),
                Err(error) => ("failed".to_string(), Some(error.to_string())),
            };
            report.push(RecoveredOperation { id: operation.id, kind: operation.kind, subject_id: operation.subject_id, step: operation.step, outcome, error });
        }
        if let Some((path, lock)) = lock {
            let _ = fs::remove_file(&path);
            drop(lock);
        }
    }
    sweep_lock_files(home)?;
    Ok(report)
}
