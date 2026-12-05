use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use vws_git::Git;

use vws_store::{ConfigSource, Operation, RepoConfig, RepoRecord, State, Store, TemplateRecord, WorkspaceRecord};

use crate::config::{CONFIG_FILE, Config};
use crate::home::Home;
use crate::recovery::{RecoveredOperation, recover_all, remove_tree};
use crate::setup::{Stage, StepReason};
use crate::support::{Lock, Timer, now_seconds};
use crate::template::{TemplateOptions, TemplateReport};
use crate::workspace::{Context, CreateReport, CreateRequest, ForkReport, ForkRequest, RemoveOptions, RemoveReport};
use crate::{Error, Result, config, repo, setup, template, workspace};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceView {
    #[serde(flatten)]
    pub record: WorkspaceRecord,
    pub repo: String,
    pub exists: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupChange {
    pub step: String,
    pub reason: StepReason,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct DiskUsage {
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub private_bytes: u64,
}

impl From<vws_storage::Usage> for DiskUsage {
    fn from(usage: vws_storage::Usage) -> Self {
        Self {
            files: usage.files,
            directories: usage.directories,
            symlinks: usage.symlinks,
            logical_bytes: usage.logical_bytes,
            allocated_bytes: usage.allocated_bytes,
            private_bytes: usage.private_bytes,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectReport {
    pub workspace: WorkspaceRecord,
    pub repo: String,
    pub exists: bool,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub changed_paths: Option<usize>,
    pub usage: Option<DiskUsage>,
    pub usage_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GcReport {
    pub templates_removed: Vec<String>,
    pub workspaces_forgotten: Vec<String>,
    pub trash_entries_removed: usize,
    pub operations_pruned: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoConfigView {
    pub repo: String,
    pub source: ConfigSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub config: Config,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateView {
    #[serde(flatten)]
    pub template: TemplateRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<DiskUsage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
}

fn backup_exclusion(directory: &Path) -> Option<Option<bool>> {
    if !Path::new("/usr/bin/tmutil").exists() {
        return None;
    }
    let mut command = std::process::Command::new("/usr/bin/tmutil");
    command.arg("isexcluded").arg(directory);
    let captured = vws_git::process::run(command, None, std::time::Duration::from_secs(2)).ok();
    Some(captured.map(|captured| String::from_utf8_lossy(&captured.stdout).contains("[Excluded]")))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoRemoval {
    pub repo: RepoRecord,
    pub templates_removed: usize,
    pub gc_auto_restored: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceReport {
    pub repo: String,
    pub outcome: String,
    pub ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

const MAINTENANCE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeReport {
    pub path: PathBuf,
    pub filesystem: String,
    pub device: u64,
    pub free_bytes: u64,
    pub total_bytes: u64,
    pub clone_supported: bool,
    pub clone_error: Option<String>,
    pub same_volume_as_templates: bool,
}

#[derive(Debug, Clone)]
pub struct Engine {
    home: Home,
    store: Store,
    recovered: std::sync::Arc<std::sync::Mutex<Vec<RecoveredOperation>>>,
}

const OPERATION_RETENTION_SECS: u64 = 7 * 24 * 60 * 60;

impl Engine {
    pub fn open(home: Option<PathBuf>) -> Result<Self> {
        let home = Home::resolve(home)?;
        let store = Store::open(home.state_db())?;
        let recovered = std::sync::Arc::new(std::sync::Mutex::new(recover_all(&home, &store)?));
        Ok(Self { store, home, recovered })
    }

    pub fn recovered_at_open(&self) -> Vec<RecoveredOperation> {
        self.recovered.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    pub fn recover(&self) -> Result<Vec<RecoveredOperation>> {
        let mut recovered = std::mem::take(&mut *self.recovered.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
        recovered.extend(recover_all(&self.home, &self.store)?);
        Ok(recovered)
    }

    pub fn operations(&self, limit: usize) -> Result<Vec<Operation>> {
        Ok(self.store.operations(limit)?)
    }

    fn context(&self) -> Context<'_> {
        Context { home: &self.home, store: &self.store }
    }

    pub fn home(&self) -> &Path {
        self.home.root()
    }

    pub fn state(&self) -> Result<State> {
        Ok(self.store.snapshot()?)
    }

    pub fn add_repo(&self, path: &Path, base: Option<&str>) -> Result<RepoRecord> {
        let record = repo::inspect(path, base)?;
        vws_storage::ensure_same_volume(&record.root, &self.home.templates()).map_err(|_| {
            Error::Unsupported(format!(
                "{} is on a different volume than {}; pass --home on the same volume so files can be shared",
                record.root.display(),
                self.home.root().display()
            ))
        })?;
        Ok(self.store.upsert_repo(&record)?)
    }

    pub fn repos(&self) -> Result<Vec<RepoRecord>> {
        Ok(self.store.repos()?)
    }

    pub fn repo(&self, selector: &str) -> Result<RepoRecord> {
        if let Some(found) = self.store.repo(selector)? {
            return Ok(found);
        }
        let path = Path::new(selector);
        if path.exists() {
            let located = repo::locate(path)?;
            if let Some(found) = self.store.repo_by_common_dir(&located.common_dir)? {
                return Ok(found);
            }
        }
        Err(Error::NotFound(format!("{selector} is not a registered repository; run vws repo add")))
    }

    fn running_for(&self, repo: &RepoRecord) -> Result<usize> {
        Ok(self.store.running_operations()?.iter().filter(|operation| operation.detail.get("repo_id").and_then(|id| id.as_str()) == Some(repo.id.as_str())).count())
    }

    pub fn manage_maintenance(&self, selector: &str) -> Result<RepoRecord> {
        let repo = self.repo_or_register(selector)?;
        if repo.manages_maintenance {
            return Ok(repo);
        }
        let git = Git::new(&repo.root);
        let _lock = Lock::acquire(&self.home.repo_lock(&repo.id))?;
        let (current, _) = git.capture(["config", "--local", "--get", "gc.auto"], None)?;
        let before = match current.code {
            Some(0) => Some(String::from_utf8_lossy(&current.stdout).trim().to_string()),
            Some(1) => None,
            _ => return Err(Error::State(format!("reading gc.auto in {}: {}", repo.root.display(), current.stderr_tail(500)))),
        };
        vws_git::retry_on_contention(|| git.run(["config", "--local", "gc.auto", "0"]))?;
        self.store.set_maintenance(&repo.id, true, before.as_deref())?;
        self.repo(&repo.id)
    }

    pub fn remove_repo(&self, selector: &str) -> Result<RepoRemoval> {
        let repo = self.repo(selector)?;
        let workspaces = self.store.workspaces(Some(&repo.id))?.len();
        if workspaces > 0 {
            return Err(Error::Conflict(format!("{} still has {workspaces} workspace(s); remove them first", repo.name)));
        }
        let _template_lock = Lock::acquire(&self.home.template_lock(&repo.id))?;
        let _repo_lock = Lock::acquire(&self.home.repo_lock(&repo.id))?;
        if self.running_for(&repo)? > 0 {
            return Err(Error::Conflict(format!("an operation on {} is still running", repo.name)));
        }
        let mut gc_auto_restored = false;
        if repo.manages_maintenance && repo.root.exists() {
            let git = Git::new(&repo.root);
            match &repo.gc_auto_before {
                Some(value) => {
                    vws_git::retry_on_contention(|| git.run(["config", "--local", "gc.auto", value]))?;
                }
                None => {
                    let (unset, _) = git.capture(["config", "--local", "--unset", "gc.auto"], None)?;
                    if !matches!(unset.code, Some(0) | Some(5)) {
                        return Err(Error::State(format!("restoring gc.auto in {}: {}", repo.root.display(), unset.stderr_tail(500))));
                    }
                }
            }
            gc_auto_restored = true;
        }
        let templates = self.store.templates(Some(&repo.id))?;
        for template in &templates {
            if template.directory.starts_with(self.home.templates()) {
                remove_tree(&template.directory)?;
            }
        }
        remove_tree(&self.home.templates().join(&repo.id))?;
        self.store.remove_repo(&repo.id)?;
        Ok(RepoRemoval { repo, templates_removed: templates.len(), gc_auto_restored })
    }

    pub fn maintenance(&self, selector: Option<&str>) -> Result<Vec<MaintenanceReport>> {
        let repos = match selector {
            Some(selector) => vec![self.repo(selector)?],
            None => self.store.repos()?.into_iter().filter(|repo| repo.manages_maintenance).collect(),
        };
        let mut reports = Vec::new();
        for repo in repos {
            let started = Instant::now();
            let _lock = Lock::acquire(&self.home.repo_lock(&repo.id))?;
            let running = self.running_for(&repo)?;
            let (outcome, detail) = if running > 0 {
                ("busy".to_string(), Some(format!("{running} operation(s) in flight")))
            } else {
                match Git::new(&repo.root).timeout(MAINTENANCE_TIMEOUT).run(["maintenance", "run"]) {
                    Ok(_) => ("ran".to_string(), None),
                    Err(error) => ("failed".to_string(), Some(error.to_string())),
                }
            };
            reports.push(MaintenanceReport { repo: repo.name, outcome, ms: started.elapsed().as_millis() as u64, detail });
        }
        Ok(reports)
    }

    pub fn repo_or_register(&self, selector: &str) -> Result<RepoRecord> {
        match self.repo(selector) {
            Err(Error::NotFound(_)) if Path::new(selector).exists() => self.add_repo(Path::new(selector), None),
            other => other,
        }
    }

    fn local_config(&self, repo: &RepoRecord) -> Result<Option<String>> {
        Ok(self.store.repo_config(&repo.id)?.map(|config| config.content))
    }

    pub fn repo_config(&self, selector: &str) -> Result<RepoConfigView> {
        let (repo, local) = match self.repo(selector) {
            Ok(repo) => {
                let local = self.local_config(&repo)?;
                (repo, local)
            }
            Err(Error::NotFound(_)) if Path::new(selector).exists() => (repo::inspect(Path::new(selector), None)?, None),
            Err(error) => return Err(error),
        };
        let git = Git::new(&repo.root);
        let commit = match local {
            Some(_) => None,
            None => Some(repo::resolve_base(&git, &repo.base)?.1),
        };
        let effective = config::effective(&git, commit.as_deref().unwrap_or_default(), local.as_deref())?;
        let file = (effective.source == ConfigSource::Committed).then(|| CONFIG_FILE.to_string());
        Ok(RepoConfigView { repo: repo.name, source: effective.source, commit, file, config: effective.config, text: effective.text })
    }

    pub fn set_repo_config(&self, selector: &str, text: &str) -> Result<RepoConfigView> {
        let repo = self.repo_or_register(selector)?;
        Config::parse(text, "the local config")?;
        self.store.set_repo_config(&repo.id, &RepoConfig { content: text.to_string(), updated_at: now_seconds() })?;
        self.repo_config(&repo.id)
    }

    pub fn clear_repo_config(&self, selector: &str) -> Result<RepoConfigView> {
        let repo = self.repo(selector)?;
        self.store.clear_repo_config(&repo.id)?;
        self.repo_config(&repo.id)
    }

    pub fn build_template(&self, selector: &str, options: TemplateOptions) -> Result<TemplateReport> {
        let repo = self.repo_or_register(selector)?;
        self.build_template_for(&repo, &options)
    }

    fn build_template_for(&self, repo: &RepoRecord, options: &TemplateOptions) -> Result<TemplateReport> {
        let local = self.local_config(repo)?;
        template::build(&self.home, &self.store, repo, options, local.as_deref())
    }

    pub fn refresh_template(&self, selector: &str, options: TemplateOptions) -> Result<TemplateReport> {
        let repo = self.repo_or_register(selector)?;
        let base = options.base.clone().unwrap_or_else(|| repo.base.clone());
        let previous = self.store.current_template(&repo.id, &base)?;
        let local = self.local_config(&repo)?;
        template::refresh(&self.home, &self.store, &repo, &options, local.as_deref(), previous)
    }

    fn template_is_behind(&self, repo: &RepoRecord, template: &TemplateRecord, limit: u32) -> Result<bool> {
        let git = Git::new(&repo.root);
        let (_, tip) = repo::resolve_base(&git, &template.base)?;
        if tip == template.commit {
            return Ok(false);
        }
        let ahead: u64 = git.text(["rev-list", "--count", &format!("{}..{tip}", template.commit)])?.parse().unwrap_or(u64::MAX);
        if ahead >= u64::from(limit) {
            return Ok(true);
        }
        Ok(self.setup_change(repo, template, &tip)?.is_some())
    }

    fn setup_change(&self, repo: &RepoRecord, template: &TemplateRecord, tip: &str) -> Result<Option<SetupChange>> {
        let git = Git::new(&repo.root);
        let local = self.local_config(repo)?;
        let effective = config::effective(&git, tip, local.as_deref())?;
        let hash = template::hash_of(repo)?;
        for step in &effective.config.setup {
            let Some(built) = template.setup.iter().find(|built| built.name == step.name) else {
                return Ok(Some(SetupChange { step: step.name.clone(), reason: StepReason::New }));
            };
            if built.status == vws_store::TemplateStepStatus::Skipped {
                continue;
            }
            let current = setup::fingerprint(&git, hash, tip, step, &template.tree, Stage::Template)?;
            if let Some(reason) = setup::difference(&built.fingerprint, &current) {
                return Ok(Some(SetupChange { step: step.name.clone(), reason }));
            }
        }
        Ok(None)
    }

    pub fn current_template(&self, repo: &RepoRecord) -> Result<Option<TemplateRecord>> {
        Ok(self.store.current_template(&repo.id, &repo.base)?.filter(|template| template.tree.is_dir() && template.index.is_file()))
    }

    pub fn template_watch_key(&self, repo: &RepoRecord) -> Result<Option<String>> {
        let Some(template) = self.current_template(repo)? else { return Ok(None) };
        let (_, tip) = repo::resolve_base(&Git::new(&repo.root), &template.base)?;
        let config = self.store.repo_config(&repo.id)?.map(|config| config.updated_at).unwrap_or_default();
        Ok(Some(format!("{} {tip} {config}", template.id)))
    }

    pub fn template_setup_change(&self, repo: &RepoRecord) -> Result<Option<SetupChange>> {
        let Some(template) = self.current_template(repo)? else { return Ok(None) };
        let git = Git::new(&repo.root);
        if git.resolve_commit(&template.commit)?.is_none() {
            return Ok(None);
        }
        let (_, tip) = repo::resolve_base(&git, &template.base)?;
        self.setup_change(repo, &template, &tip)
    }

    pub fn fetch_base(&self, repo: &RepoRecord, timeout: Duration) -> Result<bool> {
        let git = Git::new(&repo.root);
        if !repo::has_origin(&git)? {
            return Ok(false);
        }
        template::fetch_base(&git, &repo.base, timeout, &["--no-write-fetch-head"])?;
        Ok(true)
    }

    pub fn templates(&self, selector: Option<&str>) -> Result<Vec<TemplateRecord>> {
        let repo_id = selector.map(|s| self.repo(s)).transpose()?.map(|r| r.id);
        Ok(self.store.templates(repo_id.as_deref())?)
    }

    pub fn template_views(&self, selector: Option<&str>, usage: bool) -> Result<Vec<TemplateView>> {
        let threads = vws_storage::default_threads();
        self.templates(selector)?
            .into_iter()
            .map(|template| {
                let usage = if usage && template.tree.is_dir() { Some(vws_storage::measure(&template.tree, threads)?.into()) } else { None };
                Ok(TemplateView { template, usage })
            })
            .collect()
    }

    pub fn doctor(&self) -> Result<DoctorReport> {
        let mut checks = Vec::new();
        let mut check = |name: &str, status: CheckStatus, detail: String| checks.push(DoctorCheck { name: name.to_string(), status, detail });
        match Git::new(self.home.root()).text(["--version"]) {
            Ok(text) => {
                let version: Vec<u32> = text.trim_start_matches("git version ").split(|c: char| !c.is_ascii_digit()).take(2).filter_map(|part| part.parse().ok()).collect();
                let status = match version.as_slice() {
                    [major, minor] if (*major, *minor) >= (2, 46) => CheckStatus::Ok,
                    [major, minor] if (*major, *minor) >= (2, 31) => CheckStatus::Warn,
                    _ => CheckStatus::Fail,
                };
                check(
                    "git",
                    status,
                    format!("{text}; vws needs 2.31, 2.36 for --run-hooks, and 2.46 so that a git fetch in another worktree doesn't fail while a workspace is being created"),
                );
            }
            Err(error) => check("git", CheckStatus::Fail, error.to_string()),
        }
        match vws_storage::probe(self.home.root()) {
            Ok(probe) if probe.clone_supported => check("filesystem", CheckStatus::Ok, format!("{} supports copy-on-write clones", probe.volume.filesystem.name)),
            Ok(probe) => check("filesystem", CheckStatus::Fail, format!("{} can't clone files: {}", probe.volume.filesystem.name, probe.clone_error.unwrap_or_default())),
            Err(error) => check("filesystem", CheckStatus::Fail, error.to_string()),
        }
        let excluded = backup_exclusion(&self.home.templates());
        check(
            "backups",
            if matches!(excluded, None | Some(Some(true))) { CheckStatus::Ok } else { CheckStatus::Warn },
            match excluded {
                None => "Time Machine is not on this system".into(),
                Some(Some(true)) => "templates are excluded from Time Machine".into(),
                Some(Some(false)) => format!("{} is not excluded from Time Machine", self.home.templates().display()),
                Some(None) => "tmutil did not answer within 2 s".into(),
            },
        );
        for repo in self.store.repos()? {
            let name = format!("repo {}", repo.name);
            if !repo.root.is_dir() {
                check(&name, CheckStatus::Fail, format!("{} is missing; vws repo remove {} unregisters it", repo.root.display(), repo.id));
                continue;
            }
            if vws_storage::ensure_same_volume(&repo.root, &self.home.templates()).is_err() {
                check(&name, CheckStatus::Fail, format!("{} is on a different volume than {}", repo.root.display(), self.home.root().display()));
                continue;
            }
            match self.store.current_template(&repo.id, &repo.base)? {
                Some(template) if template.tree.is_dir() && Git::new(&repo.root).resolve_commit(&template.commit)?.is_some() => {
                    check(&name, CheckStatus::Ok, format!("template {} for {} at {}", template.id, template.base, &template.commit[..template.commit.len().min(10)]))
                }
                Some(template) => check(&name, CheckStatus::Warn, format!("template {} is unusable (folder or commit missing); the next create rebuilds it", template.id)),
                None => check(&name, CheckStatus::Warn, format!("no template for {} yet; the first create builds one", repo.base)),
            }
        }
        let missing = self.store.workspaces(None)?.into_iter().filter(|w| !w.path.exists()).count();
        check(
            "workspaces",
            if missing == 0 { CheckStatus::Ok } else { CheckStatus::Warn },
            if missing == 0 { "every recorded workspace exists".into() } else { format!("{missing} recorded workspace(s) are missing; vws gc forgets them") },
        );
        let trash = fs::read_dir(self.home.trash()).map(|entries| entries.count()).unwrap_or(0);
        check(
            "trash",
            if trash == 0 { CheckStatus::Ok } else { CheckStatus::Warn },
            if trash == 0 { "empty".into() } else { format!("{trash} removed workspace(s) still being deleted; vws gc finishes them") },
        );
        let running = self.store.running_operations()?;
        check(
            "operations",
            if running.is_empty() { CheckStatus::Ok } else { CheckStatus::Warn },
            if running.is_empty() {
                "none in flight".into()
            } else {
                format!("{} in flight or not recovered: {}", running.len(), running.iter().map(|o| format!("{} {}", o.kind, o.subject_id)).collect::<Vec<_>>().join(", "))
            },
        );
        Ok(DoctorReport { checks })
    }

    pub fn create_workspace(&self, request: CreateRequest) -> Result<CreateReport> {
        let mut timer = Timer::start();
        let repo = self.repo_or_register(&request.repo)?;
        let base = request.base.clone().unwrap_or_else(|| repo.base.clone());
        let existing = self.store.current_template(&repo.id, &base)?;
        let options = TemplateOptions { base: Some(base.clone()), fetch: false, setup: request.setup };
        let (template, built, refreshed) = match existing {
            Some(template) if template.tree.is_dir() && template.index.is_file() && Git::new(&repo.root).resolve_commit(&template.commit)?.is_some() => {
                match request.refresh_after {
                    Some(limit) if self.template_is_behind(&repo, &template, limit)? => {
                        let local = self.local_config(&repo)?;
                        let report = template::refresh(&self.home, &self.store, &repo, &options, local.as_deref(), Some(template))?;
                        (report.template, false, true)
                    }
                    _ => (template, false, false),
                }
            }
            _ if request.build_template => (self.build_template_for(&repo, &options)?.template, true, false),
            _ => return Err(Error::NotFound(format!("{} has no template for {base}; run vws template build", repo.name))),
        };
        timer.mark("template");
        let local = self.local_config(&repo)?;
        let mut report = workspace::create(self.context(), &repo, &template, &request, local.as_deref(), timer)?;
        report.template_built = built;
        report.template_refreshed = refreshed;
        Ok(report)
    }

    pub fn workspaces(&self, selector: Option<&str>) -> Result<Vec<WorkspaceView>> {
        let repo_id = selector.map(|s| self.repo(s)).transpose()?.map(|r| r.id);
        let repos = self.store.repos()?;
        Ok(self
            .store
            .workspaces(repo_id.as_deref())?
            .into_iter()
            .map(|w| WorkspaceView { repo: repos.iter().find(|r| r.id == w.repo_id).map(|r| r.name.clone()).unwrap_or_default(), exists: w.path.exists(), record: w })
            .collect())
    }

    pub fn workspace(&self, selector: &str) -> Result<(WorkspaceRecord, RepoRecord)> {
        let mut paths = vec![PathBuf::from(selector)];
        paths.extend(Path::new(selector).canonicalize().ok());
        let mut matches = self.store.find_workspaces(selector, &paths)?;
        let record = match matches.len() {
            1 => matches.remove(0),
            0 => return Err(Error::NotFound(format!("no workspace matches {selector}"))),
            count => return Err(Error::Conflict(format!("{selector} matches {count} workspaces; use the id or path"))),
        };
        let repo = self.store.repo(&record.repo_id)?.ok_or_else(|| Error::State(format!("workspace {} belongs to an unknown repository", record.id)))?;
        Ok((record, repo))
    }

    pub fn inspect_workspace(&self, selector: &str, measure: bool) -> Result<InspectReport> {
        let (record, repo) = self.workspace(selector)?;
        let exists = record.path.exists();
        let (mut head, mut branch, mut changed_paths, mut usage, mut usage_ms) = (None, None, None, None, None);
        if exists {
            let git = Git::new(&record.path);
            head = git.text(["rev-parse", "HEAD"]).ok();
            branch = git.text(["symbolic-ref", "--quiet", "--short", "HEAD"]).ok();
            changed_paths = git.run(["status", "--porcelain", "-z", "--untracked-files=normal"]).ok().map(|out| out.split(|b| *b == 0).filter(|s| !s.is_empty()).count());
            if measure {
                let started = Instant::now();
                usage = Some(vws_storage::measure(&record.path, vws_storage::default_threads())?.into());
                usage_ms = Some(started.elapsed().as_millis() as u64);
            }
        }
        Ok(InspectReport { workspace: record, repo: repo.name, exists, head, branch, changed_paths, usage, usage_ms })
    }

    pub fn fork_workspace(&self, selector: &str, request: ForkRequest) -> Result<ForkReport> {
        let timer = Timer::start();
        let (source, repo) = self.workspace(selector)?;
        workspace::fork(self.context(), &repo, &source, &request, timer)
    }

    pub fn remove_workspace(&self, selector: &str, options: RemoveOptions) -> Result<RemoveReport> {
        let (record, repo) = self.workspace(selector)?;
        workspace::remove(self.context(), &repo, &record, &options)
    }

    pub fn gc(&self) -> Result<GcReport> {
        let stale_templates: Vec<TemplateRecord> = self.store.old_templates()?;
        for template in &stale_templates {
            let _lock = Lock::acquire(&self.home.template_lock(&template.repo_id))?;
            if template.directory.starts_with(self.home.templates()) {
                remove_tree(&template.directory)?;
            }
        }
        let missing: Vec<WorkspaceRecord> = self.store.workspaces(None)?.into_iter().filter(|w| !w.path.exists()).collect();
        for repo in self.store.repos()?.iter().filter(|r| missing.iter().any(|w| w.repo_id == r.id)) {
            let _lock = Lock::acquire(&self.home.repo_lock(&repo.id))?;
            vws_git::retry_on_contention(|| Git::new(&repo.root).run(["worktree", "prune"]))?;
        }
        let mut trash_entries_removed = 0;
        for entry in fs::read_dir(self.home.trash()).map_err(Error::io("reading the trash folder"))? {
            let entry = entry.map_err(Error::io("reading the trash folder"))?;
            remove_tree(&entry.path())?;
            trash_entries_removed += 1;
        }
        let removed: Vec<String> = stale_templates.iter().map(|t| t.id.clone()).collect();
        let forgotten: Vec<String> = missing.iter().map(|w| w.id.clone()).collect();
        self.store.forget(&removed, &forgotten)?;
        let operations_pruned = self.store.prune_operations(now_seconds().saturating_sub(OPERATION_RETENTION_SECS))?;
        Ok(GcReport { templates_removed: removed, workspaces_forgotten: forgotten, trash_entries_removed, operations_pruned })
    }

    pub fn measure(&self, path: &Path) -> Result<DiskUsage> {
        measure(path)
    }

    pub(crate) fn trash_folder(&self) -> PathBuf {
        self.home.trash()
    }

    pub fn probe(&self, path: &Path) -> Result<ProbeReport> {
        probe(path, self.home.root())
    }
}

pub fn measure(path: &Path) -> Result<DiskUsage> {
    Ok(vws_storage::measure(path, vws_storage::default_threads())?.into())
}

pub fn probe(path: &Path, home: &Path) -> Result<ProbeReport> {
    let path = path.canonicalize().map_err(Error::io(format!("resolving {}", path.display())))?;
    let probe = vws_storage::probe(&path)?;
    let templates = home.join(crate::home::TEMPLATES);
    let existing = templates.ancestors().find(|ancestor| ancestor.exists()).unwrap_or(Path::new("/"));
    let same_volume_as_templates = vws_storage::ensure_same_volume(&path, existing).is_ok();
    Ok(ProbeReport {
        path,
        filesystem: probe.volume.filesystem.name,
        device: probe.volume.device,
        free_bytes: probe.volume.filesystem.free_bytes,
        total_bytes: probe.volume.filesystem.total_bytes,
        clone_supported: probe.clone_supported,
        clone_error: probe.clone_error,
        same_volume_as_templates,
    })
}
