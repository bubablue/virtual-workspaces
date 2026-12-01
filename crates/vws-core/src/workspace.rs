use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use vws_git::{Git, retry_on_contention, retry_when};
use vws_index::HashKind;

use vws_store::{Fixup, FixupKind, RepoRecord, StepStatus, Store, TemplateRecord, TemplateStepStatus, WorkspaceRecord, WorkspaceStep};

use crate::config::{Config, OnChange, Rerun};
use crate::home::Home;
use crate::journal::{CREATE, Journal, RECORDED, REMOVE};
use crate::recovery::{CreateDetail, RemoveDetail, complete_remove, undo_create};
use crate::setup::{Stage, StepReason};
use crate::support::{Lock, Phase, Timer, absolute_destination, new_id, now_seconds, slug};
use crate::{Error, Result, adopt, config, fixups, setup, template};

const SUBMODULE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);
const LISTED_PATHS: usize = 10;

#[derive(Debug, Clone)]
pub struct CreateRequest {
    pub repo: String,
    pub branch: Option<String>,
    pub name: Option<String>,
    pub from: Option<String>,
    pub path: Option<PathBuf>,
    pub base: Option<String>,
    pub setup: bool,
    pub verify: bool,
    pub build_template: bool,
    pub track: bool,
    pub run_hooks: bool,
    pub refresh_after: Option<u32>,
    pub submodules: bool,
    pub seed_caches: bool,
    pub seed_cache_from: Option<PathBuf>,
}

impl CreateRequest {
    pub fn new(repo: impl Into<String>, branch: impl Into<String>) -> Self {
        Self {
            repo: repo.into(),
            branch: Some(branch.into()),
            name: None,
            from: None,
            path: None,
            base: None,
            setup: true,
            verify: true,
            build_template: true,
            track: true,
            run_hooks: false,
            refresh_after: None,
            submodules: false,
            seed_caches: false,
            seed_cache_from: None,
        }
    }

    pub fn detached(repo: impl Into<String>, name: impl Into<String>) -> Self {
        Self { branch: None, name: Some(name.into()), ..Self::new(repo, String::new()) }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookReport {
    pub exit_code: Option<i32>,
    pub ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateReport {
    pub workspace: WorkspaceRecord,
    pub template_built: bool,
    pub template_refreshed: bool,
    pub submodules_initialized: bool,
    pub cloned_entries: usize,
    pub index_entries: usize,
    pub adopted: usize,
    pub smudged: usize,
    pub refreshed: usize,
    pub fixups_applied: usize,
    pub binary_fixups: usize,
    pub dropped_extensions: Vec<String>,
    pub setup: Vec<StepReport>,
    pub copied: Vec<String>,
    pub missing: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caches: Option<CacheReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_checkout: Option<HookReport>,
    pub phases: Vec<Phase>,
    pub total_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheReport {
    pub from: PathBuf,
    pub paths: Vec<CacheSeed>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheSeed {
    pub path: String,
    pub status: CacheStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheStatus {
    Seeded,
    Missing,
    Exists,
}

impl std::fmt::Display for CacheStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Seeded => "seeded",
            Self::Missing => "missing",
            Self::Exists => "exists",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepReport {
    pub name: String,
    pub status: StepStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<StepReason>,
    pub ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkRequest {
    pub branch: String,
    #[serde(default)]
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkReport {
    pub workspace: WorkspaceRecord,
    pub source: String,
    pub cloned_entries: usize,
    pub index_entries: usize,
    pub adopted: usize,
    pub smudged: usize,
    pub fixups_applied: usize,
    pub binary_fixups: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submodules: Vec<String>,
    pub phases: Vec<Phase>,
    pub total_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub struct RemoveOptions {
    pub force: bool,
    pub delete_branch: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoveReport {
    pub workspace: WorkspaceRecord,
    pub branch_deleted: bool,
    pub deleting_in_background: bool,
}

pub(crate) fn default_path(repo: &RepoRecord, branch: &str) -> PathBuf {
    let parent = repo.root.parent().map(Path::to_path_buf).unwrap_or_else(|| repo.root.clone());
    parent.join(format!("{}.worktrees", repo.name)).join(slug(branch))
}

#[derive(Clone, Copy)]
pub(crate) struct Context<'a> {
    pub home: &'a Home,
    pub store: &'a Store,
}

pub(crate) fn create(
    context: Context,
    repo: &RepoRecord,
    template: &TemplateRecord,
    request: &CreateRequest,
    local_config: Option<&str>,
    mut timer: Timer,
) -> Result<CreateReport> {
    let Context { home, store } = context;
    let hash = template::hash_of(repo)?;
    let git = Git::new(&repo.root);
    let from = request.from.clone().unwrap_or_else(|| template.base_ref.clone());
    let Some(start_commit) = git.resolve_commit(&from)? else {
        return Err(Error::NotFound(format!("{from} is not a commit in {}", repo.name)));
    };
    let label = match (&request.branch, &request.name) {
        (Some(branch), _) => {
            if !git.is_valid_branch_name(branch)? {
                return Err(Error::Invalid(format!("{branch} is not a valid branch name")));
            }
            if git.branch_exists(branch)? {
                return Err(Error::Conflict(format!("branch {branch} already exists in {}", repo.name)));
            }
            branch.clone()
        }
        (None, Some(name)) if !slug(name).is_empty() => name.clone(),
        (None, _) if request.path.is_some() => String::new(),
        (None, _) => return Err(Error::Invalid("a detached workspace needs a name or a path".into())),
    };
    let path = match &request.path {
        Some(path) => absolute_destination(path)?,
        None => absolute_destination(&default_path(repo, &label))?,
    };
    if vws_storage::exists(&path)? {
        return Err(Error::Conflict(format!("{} already exists", path.display())));
    }
    vws_storage::ensure_same_volume(path.parent().unwrap_or(&path), &template.tree)?;
    crate::repo::refuse_case_collisions(&git, &start_commit, path.parent().unwrap_or(&path))?;
    let cache_source = cache_source(repo, request, path.parent().unwrap_or(&path))?;
    timer.mark("preflight");

    let id = new_id();
    let detail = CreateDetail { repo_id: repo.id.clone(), path: path.clone(), branch: request.branch.clone(), start_commit: start_commit.clone() };
    let journal = Journal::begin(home, store, CREATE, &id, &detail)?;
    let plan = Plan { home, repo, template, request, local_config, hash, git, from, start_commit, path, cache_source };
    let outcome = materialize(&plan, &id, &journal, &mut timer).and_then(|report| {
        store.add_workspace_and_finish(&report.workspace, journal.id, RECORDED, now_seconds())?;
        Ok(report)
    });
    match outcome {
        Ok(mut report) => {
            journal.committed(RECORDED);
            report.total_ms = timer.total_ms();
            report.phases = timer.phases;
            Ok(report)
        }
        Err(error) => {
            if let Ok(running) = store.running_operations()
                && let Some(operation) = running.iter().find(|operation| operation.id == journal.id)
            {
                let _ = undo_create(home, store, operation, &running);
            }
            Err(error)
        }
    }
}

struct Plan<'a> {
    home: &'a Home,
    repo: &'a RepoRecord,
    template: &'a TemplateRecord,
    request: &'a CreateRequest,
    local_config: Option<&'a str>,
    hash: HashKind,
    git: Git,
    from: String,
    start_commit: String,
    path: PathBuf,
    cache_source: Option<PathBuf>,
}

fn materialize(plan: &Plan, id: &str, journal: &Journal, timer: &mut Timer) -> Result<CreateReport> {
    let Plan { home, repo, template, request, hash, git, from, start_commit, path, .. } = plan;
    let (hash, from, path) = (*hash, from.as_str(), path.as_path());
    {
        let _lock = Lock::acquire(&home.repo_lock(&repo.id))?;
        let add = [OsStr::new("worktree"), OsStr::new("add"), OsStr::new("--no-checkout"), OsStr::new("--detach"), path.as_os_str(), OsStr::new(&template.commit)];
        retry_when(|| git.clone().for_engine().run(add), |error| error.is_lock_contention() && fs::symlink_metadata(path).is_err())?;
    }
    journal.step("worktree_added")?;
    timer.mark("worktree");

    let entries = vws_storage::top_level_entries(&template.tree)?;
    let threads = vws_storage::default_threads();
    let split = vws_storage::clone_split(&template.tree, path, &entries, threads, threads * 16)?;
    timer.mark("clone");

    let fixups_applied = fixups::apply(&template.tree, &template.fixups, path)?;
    journal.step("cloned")?;
    timer.mark("fixups");

    let adoption = adopt::adopt(&template.index, &template.tree, hash, path, adopt::Missing::Refuse)?;
    let workspace = Git::new(path);
    let index_path = workspace.path(["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
    adopt::write_after_files(&adoption.index, &index_path)?;
    journal.step("index_written")?;
    timer.mark("index");

    {
        let _lock = Lock::acquire(&home.repo_lock(&repo.id))?;
        match &request.branch {
            Some(branch) => switch_to_new_branch(&workspace, git, branch, from, start_commit, request.track)?,
            None => {
                retry_on_contention(|| workspace.clone().for_engine().run(["checkout", "--quiet", "--detach", from]))?;
            }
        }
    }
    journal.step(if request.branch.is_some() { "branch_created" } else { "checked_out" })?;
    let commit = workspace.text(["rev-parse", "HEAD"])?;
    timer.mark("checkout");

    if request.submodules {
        let mut updater = workspace.clone().for_engine().timeout(SUBMODULE_TIMEOUT);
        for (key, value) in crate::support::request_environment().unwrap_or_default() {
            updater = updater.env(key, value);
        }
        updater.run(["submodule", "update", "--init", "--recursive", "--quiet"])?;
        timer.mark("submodules");
    }

    let effective = config::effective(git, &commit, plan.local_config)?;
    let (copied, missing) = copy_from_checkout(&workspace, &repo.root, path, &effective.config.copy_from_checkout.paths)?;
    timer.mark("copy");

    let caches = match &plan.cache_source {
        Some(source) => {
            let report = seed_caches(&workspace, source, path, &effective.config.caches.paths)?;
            timer.mark("caches");
            Some(report)
        }
        None => None,
    };

    let steps = run_setup(plan, &effective.config, &commit)?;
    if steps.iter().any(|step| step.status == StepStatus::Rerun) {
        let stray = setup::untracked(&workspace)?;
        if !stray.is_empty() {
            return Err(Error::Setup(format!(
                "setup left files in the workspace that are neither tracked nor ignored: {}; ignore them in .gitignore or .git/info/exclude",
                setup::describe(&stray)
            )));
        }
    }
    timer.mark("setup");

    let refreshed = if request.verify { verify(&workspace)? } else { 0 };
    timer.mark("verify");

    let post_checkout = if request.run_hooks { Some(run_post_checkout(&workspace, hash, &commit)?) } else { None };
    timer.mark("hooks");

    let name = request.name.clone().or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_else(|| id.to_string());
    let record = WorkspaceRecord {
        id: id.to_string(),
        name,
        repo_id: repo.id.clone(),
        template_id: template.id.clone(),
        path: path.to_path_buf(),
        branch: request.branch.clone(),
        from: from.to_string(),
        commit,
        created_at: now_seconds(),
        setup: steps.iter().map(|step| WorkspaceStep { name: step.name.clone(), status: step.status }).collect(),
    };
    Ok(CreateReport {
        workspace: record,
        template_built: false,
        template_refreshed: false,
        submodules_initialized: request.submodules,
        cloned_entries: split.units,
        index_entries: adoption.index.entries.len(),
        adopted: adoption.adopted,
        smudged: adoption.smudged,
        refreshed,
        fixups_applied,
        binary_fixups: template.binary_fixups,
        dropped_extensions: adoption.dropped_extensions,
        setup: steps,
        copied,
        missing,
        caches,
        post_checkout,
        phases: Vec::new(),
        total_ms: 0,
    })
}

fn switch_to_new_branch(workspace: &Git, git: &Git, branch: &str, from: &str, start_commit: &str, track: bool) -> Result<()> {
    let engine = workspace.clone().for_engine();
    let mut args = vec!["checkout", "--quiet", "-b", branch];
    if !track {
        args.push("--no-track");
    }
    args.push(from);
    retry_on_contention(|| match engine.run(&args) {
        Err(error) if error.is_lock_contention() && git.resolve_commit(&format!("refs/heads/{branch}"))?.as_deref() == Some(start_commit) => {
            retry_on_contention(|| engine.run(["checkout", "--quiet", branch]))?;
            let upstream = git.text(["rev-parse", "--symbolic-full-name", from]).unwrap_or_default();
            if track && upstream.starts_with("refs/") {
                retry_on_contention(|| git.run(["branch", "--quiet", &format!("--set-upstream-to={from}"), branch]))?;
            }
            Ok(Vec::new())
        }
        outcome => outcome,
    })?;
    Ok(())
}

fn run_post_checkout(workspace: &Git, hash: HashKind, commit: &str) -> Result<HookReport> {
    let started = std::time::Instant::now();
    let previous = "0".repeat(hash.oid_len() * 2);
    let mut hook = workspace.clone();
    for (key, value) in crate::support::request_environment().unwrap_or_default() {
        hook = hook.env(key, value);
    }
    let (captured, _) = hook.capture(["hook", "run", "--ignore-missing", "post-checkout", "--", previous.as_str(), commit, "1"], None)?;
    let output = (!captured.success()).then(|| captured.stderr_tail(1500));
    Ok(HookReport { exit_code: captured.code, ms: started.elapsed().as_millis() as u64, output })
}

fn run_setup(plan: &Plan, config: &Config, commit: &str) -> Result<Vec<StepReport>> {
    let mut reports = Vec::with_capacity(config.setup.len());
    for step in &config.setup {
        let built = plan.template.setup.iter().find(|built| built.name == step.name);
        if built.is_some_and(|built| built.status == TemplateStepStatus::Skipped) {
            reports.push(StepReport { name: step.name.clone(), status: StepStatus::Skipped, reason: None, ms: 0 });
            continue;
        }
        let reason = match built {
            None => Some(StepReason::New),
            Some(_) if step.rerun == Rerun::Always => Some(StepReason::Always),
            Some(built) => setup::difference(&built.fingerprint, &setup::fingerprint(&plan.git, plan.hash, commit, step, &plan.path, Stage::Workspace)?),
        };
        let (status, ms) = match (reason, step.on_change) {
            (None, _) => (StepStatus::Reused, 0),
            (Some(reason), OnChange::Fail) => return Err(Error::Setup(format!("setup step {} changed ({reason}) and its on_change is fail", step.name))),
            (Some(_), OnChange::Rerun) if plan.request.setup => (StepStatus::Rerun, setup::run(step, &plan.path, Stage::Workspace)?),
            (Some(_), _) => (StepStatus::Stale, 0),
        };
        reports.push(StepReport { name: step.name.clone(), status, reason, ms });
    }
    Ok(reports)
}

fn copy_from_checkout(workspace: &Git, checkout: &Path, root: &Path, paths: &[String]) -> Result<(Vec<String>, Vec<String>)> {
    if paths.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    let (captured, _) = workspace.capture(["check-ignore", "-z", "--stdin"], Some(&input))?;
    if !matches!(captured.code, Some(0) | Some(1)) {
        return Err(Error::State(format!("git check-ignore failed in {}: {}", root.display(), captured.stderr_tail(500))));
    }
    let ignored: Vec<&[u8]> = captured.stdout.split(|byte| *byte == 0).filter(|item| !item.is_empty()).collect();
    if let Some(path) = paths.iter().find(|path| !ignored.contains(&path.as_bytes())) {
        return Err(Error::Invalid(format!("copy_from_checkout lists {path}, which is not ignored in the workspace; only ignored files can be copied")));
    }
    let (mut copied, mut missing) = (Vec::new(), Vec::new());
    for path in paths {
        let source = checkout.join(path);
        if !vws_storage::exists(&source)? {
            missing.push(path.clone());
            continue;
        }
        let target = root.join(path);
        match fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(&target).map_err(Error::io(format!("replacing {}", target.display())))?,
            Ok(_) => fs::remove_file(&target).map_err(Error::io(format!("replacing {}", target.display())))?,
            Err(_) => {}
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(Error::io(format!("creating {}", parent.display())))?;
        }
        vws_storage::clone_path(&source, &target)?;
        copied.push(path.clone());
    }
    Ok((copied, missing))
}

fn cache_source(repo: &RepoRecord, request: &CreateRequest, destination: &Path) -> Result<Option<PathBuf>> {
    let requested = match (&request.seed_cache_from, request.seed_caches) {
        (Some(path), _) => path.clone(),
        (None, true) => repo.root.clone(),
        (None, false) => return Ok(None),
    };
    let folder = requested.canonicalize().map_err(|_| Error::NotFound(format!("{} does not exist, so no caches can be seeded from it", requested.display())))?;
    let (captured, _) = Git::new(&folder).capture(["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir"], None)?;
    let text = String::from_utf8_lossy(&captured.stdout).into_owned();
    let mut lines = text.lines();
    let (Some(top), Some(common), true) = (lines.next(), lines.next(), captured.success()) else {
        return Err(Error::Invalid(format!("{} is not a Git worktree, so no caches can be seeded from it", requested.display())));
    };
    let same_repository = |common: &Path| common.canonicalize().ok() == repo.common_dir.canonicalize().ok();
    if !same_repository(Path::new(common)) {
        return Err(Error::Invalid(format!("{} is a worktree of another repository; caches are seeded from a worktree of {}", requested.display(), repo.name)));
    }
    let top = PathBuf::from(top);
    vws_storage::ensure_same_volume(&top, destination)?;
    Ok(Some(top))
}

fn seed_caches(workspace: &Git, source: &Path, root: &Path, paths: &[String]) -> Result<CacheReport> {
    let mut seeds = Vec::with_capacity(paths.len());
    let mut query = Vec::new();
    for path in paths {
        let status = match fs::symlink_metadata(source.join(path)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => CacheStatus::Missing,
            Err(error) => return Err(Error::io(format!("reading {}", source.join(path).display()))(error)),
            Ok(_) if vws_storage::exists(&root.join(path))? => CacheStatus::Exists,
            Ok(metadata) => {
                query.extend_from_slice(path.as_bytes());
                if metadata.is_dir() {
                    query.push(b'/');
                }
                query.push(0);
                CacheStatus::Seeded
            }
        };
        seeds.push(CacheSeed { path: path.clone(), status });
    }
    if !query.is_empty() {
        let (captured, _) = workspace.capture(["check-ignore", "-z", "--stdin"], Some(&query))?;
        if !matches!(captured.code, Some(0) | Some(1)) {
            return Err(Error::State(format!("git check-ignore failed in {}: {}", root.display(), captured.stderr_tail(500))));
        }
        let ignored: Vec<&[u8]> = captured.stdout.split(|byte| *byte == 0).filter(|item| !item.is_empty()).map(|item| item.strip_suffix(b"/").unwrap_or(item)).collect();
        if let Some(seed) = seeds.iter().find(|seed| seed.status == CacheStatus::Seeded && !ignored.contains(&seed.path.as_bytes())) {
            return Err(Error::Invalid(format!("caches lists {}, which is not ignored in the workspace; only ignored paths can be seeded", seed.path)));
        }
    }
    for seed in seeds.iter().filter(|seed| seed.status == CacheStatus::Seeded) {
        let target = root.join(&seed.path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(Error::io(format!("creating {}", parent.display())))?;
        }
        vws_storage::clone_path(&source.join(&seed.path), &target)?;
    }
    Ok(CacheReport { from: source.to_path_buf(), paths: seeds })
}

fn verify(workspace: &Git) -> Result<usize> {
    if workspace.succeeds(["diff-files", "--quiet"])? {
        return Ok(0);
    }
    let stale = workspace.run(["diff-files", "--name-only", "-z"])?.split(|byte| *byte == 0).filter(|item| !item.is_empty()).count();
    let _ = workspace.clone().for_engine().capture(["update-index", "-q", "--refresh"], None)?;
    if workspace.succeeds(["diff-files", "--quiet"])? {
        Ok(stale)
    } else {
        let changed = workspace.text(["diff-files", "--name-only"])?;
        Err(Error::Dirty(format!("the workspace does not match its commit after cloning: {}", changed.lines().take(10).collect::<Vec<_>>().join(", "))))
    }
}

pub(crate) fn fork(context: Context, repo: &RepoRecord, source: &WorkspaceRecord, request: &ForkRequest, mut timer: Timer) -> Result<ForkReport> {
    let Context { home, store } = context;
    let hash = template::hash_of(repo)?;
    let git = Git::new(&repo.root);
    if !source.path.is_dir() {
        return Err(Error::NotFound(format!("{} is missing from {}", source.name, source.path.display())));
    }
    let head = Git::new(&source.path).text(["rev-parse", "HEAD"])?;
    if !git.is_valid_branch_name(&request.branch)? {
        return Err(Error::Invalid(format!("{} is not a valid branch name", request.branch)));
    }
    if git.branch_exists(&request.branch)? {
        return Err(Error::Conflict(format!("branch {} already exists in {}", request.branch, repo.name)));
    }
    let path = absolute_destination(request.path.as_deref().unwrap_or(&default_path(repo, &request.branch)))?;
    if vws_storage::exists(&path)? {
        return Err(Error::Conflict(format!("{} already exists", path.display())));
    }
    vws_storage::ensure_same_volume(path.parent().unwrap_or(&path), &source.path)?;
    let submodules = initialized_submodules(&source.path, hash)?;
    for submodule in &submodules {
        if let Some(nested) = initialized_submodules(&source.path.join(submodule), hash)?.first() {
            return Err(Error::Unsupported(format!(
                "{} has a submodule inside a submodule ({}); forking nested initialized submodules is not supported yet",
                source.path.display(),
                submodule.join(nested).display()
            )));
        }
    }
    timer.mark("preflight");

    let id = new_id();
    let detail = CreateDetail { repo_id: repo.id.clone(), path: path.clone(), branch: Some(request.branch.clone()), start_commit: head.clone() };
    let journal = Journal::begin(home, store, CREATE, &id, &detail)?;
    let copy = Copy { home, repo, source, request, head: &head, path: &path, id: &id, hash, submodules: &submodules };
    let outcome = replicate(&copy, &journal, &mut timer).and_then(|report| {
        store.add_workspace_and_finish(&report.workspace, journal.id, RECORDED, now_seconds())?;
        Ok(report)
    });
    match outcome {
        Ok(mut report) => {
            journal.committed(RECORDED);
            report.total_ms = timer.total_ms();
            report.phases = timer.phases;
            Ok(report)
        }
        Err(error) => {
            if let Ok(running) = store.running_operations()
                && let Some(operation) = running.iter().find(|operation| operation.id == journal.id)
            {
                let _ = undo_create(home, store, operation, &running);
            }
            Err(error)
        }
    }
}

struct Copy<'a> {
    home: &'a Home,
    repo: &'a RepoRecord,
    source: &'a WorkspaceRecord,
    request: &'a ForkRequest,
    head: &'a str,
    path: &'a Path,
    id: &'a str,
    hash: HashKind,
    submodules: &'a [PathBuf],
}

fn initialized_submodules(worktree: &Path, hash: HashKind) -> Result<Vec<PathBuf>> {
    let index_path = Git::new(worktree).path(["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
    let index = vws_index::Index::read(&index_path, hash)?;
    Ok(index
        .entries
        .iter()
        .filter(|entry| entry.is_gitlink())
        .map(|entry| PathBuf::from(OsStr::from_bytes(&entry.path)))
        .filter(|path| worktree.join(path).join(".git").exists())
        .collect())
}

fn own_submodule_repository(source: &Path, fork: &Path, submodule: &Path) -> Result<()> {
    let original = Git::new(source.join(submodule)).for_engine();
    let git_dir = original.path(["rev-parse", "--absolute-git-dir"])?;
    let head = original.text(["rev-parse", "HEAD"])?;
    let (remote, _) = original.capture(["remote", "get-url", "origin"], None)?;
    let url = remote.success().then(|| String::from_utf8_lossy(&remote.stdout).trim().to_string()).filter(|url| !url.is_empty());
    let folder = fork.join(submodule);
    let scratch = folder.join(format!(".vws-clone-{}", new_id()));
    Git::new(fork).for_engine().run([
        OsStr::new("clone"),
        OsStr::new("--quiet"),
        OsStr::new("--no-checkout"),
        OsStr::new("--origin"),
        OsStr::new("vws-source"),
        git_dir.as_os_str(),
        scratch.as_os_str(),
    ])?;
    let link = folder.join(".git");
    fs::remove_file(&link).map_err(Error::io(format!("replacing {}", link.display())))?;
    fs::rename(scratch.join(".git"), &link).map_err(Error::io(format!("moving the clone into {}", folder.display())))?;
    fs::remove_dir(&scratch).map_err(Error::io(format!("removing {}", scratch.display())))?;
    Git::new(fork).for_engine().run([OsStr::new("submodule"), OsStr::new("--quiet"), OsStr::new("absorbgitdirs"), OsStr::new("--"), submodule.as_os_str()])?;
    let module = Git::new(&folder).for_engine();
    module.run(["update-ref", "--no-deref", "HEAD", &head])?;
    module.run(["reset", "--quiet"])?;
    module.run(["remote", "remove", "vws-source"])?;
    if let Some(url) = url {
        module.run(["remote", "add", "origin", &url])?;
    }
    Ok(())
}

fn replicate(copy: &Copy, journal: &Journal, timer: &mut Timer) -> Result<ForkReport> {
    let Copy { home, repo, source, request, head, path, id, hash, submodules } = *copy;
    let git = Git::new(&repo.root);
    {
        let _lock = Lock::acquire(&home.repo_lock(&repo.id))?;
        let add = [OsStr::new("worktree"), OsStr::new("add"), OsStr::new("--no-checkout"), OsStr::new("--detach"), path.as_os_str(), OsStr::new(head)];
        retry_when(|| git.clone().for_engine().run(add), |error| error.is_lock_contention() && fs::symlink_metadata(path).is_err())?;
    }
    journal.step("worktree_added")?;
    timer.mark("worktree");

    let entries: Vec<PathBuf> = vws_storage::top_level_entries(&source.path)?.into_iter().filter(|entry| entry.as_os_str() != ".git").collect();
    let threads = vws_storage::default_threads();
    let split = vws_storage::clone_split(&source.path, path, &entries, threads, threads * 16)?;
    timer.mark("clone");

    let source_git = Git::new(&source.path);
    let limit = config::effective(&git, head, None).map(|effective| effective.config.fixups.max_text_bytes).unwrap_or(crate::config::DEFAULT_MAX_TEXT_BYTES);
    let outputs = setup::kept_outputs(&source_git, &source.path)?;
    let (binary, rewritable): (Vec<Fixup>, Vec<Fixup>) = fixups::scan(&source.path, &outputs, limit)?.into_iter().partition(|fixup| fixup.kind == FixupKind::Binary);
    let fixups_applied = fixups::apply(&source.path, &rewritable, path)?;
    journal.step("cloned")?;
    timer.mark("fixups");

    let source_index = source_git.path(["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
    let adoption = adopt::adopt(&source_index, &source.path, hash, path, adopt::Missing::Smudge)?;
    let workspace = Git::new(path);
    let index_path = workspace.path(["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
    adopt::write_after_files(&adoption.index, &index_path)?;
    journal.step("index_written")?;
    timer.mark("index");

    {
        let _lock = Lock::acquire(&home.repo_lock(&repo.id))?;
        switch_to_new_branch(&workspace, &git, &request.branch, head, head, false)?;
    }
    journal.step("branch_created")?;
    timer.mark("checkout");

    for submodule in submodules {
        own_submodule_repository(&source.path, path, submodule)?;
    }
    if !submodules.is_empty() {
        timer.mark("submodules");
    }

    let name = request.name.clone().or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_else(|| id.to_string());
    let record = WorkspaceRecord {
        id: id.to_string(),
        name,
        repo_id: repo.id.clone(),
        template_id: source.template_id.clone(),
        path: path.to_path_buf(),
        branch: Some(request.branch.clone()),
        from: head.to_string(),
        commit: head.to_string(),
        created_at: now_seconds(),
        setup: source.setup.clone(),
    };
    Ok(ForkReport {
        workspace: record,
        source: source.id.clone(),
        cloned_entries: split.units,
        index_entries: adoption.index.entries.len(),
        adopted: adoption.adopted,
        smudged: adoption.smudged,
        fixups_applied,
        binary_fixups: binary.len(),
        submodules: submodules.iter().map(|submodule| submodule.to_string_lossy().into_owned()).collect(),
        phases: Vec::new(),
        total_ms: 0,
    })
}

pub(crate) fn unsaved_work(record: &WorkspaceRecord) -> Result<()> {
    let workspace = Git::new(&record.path);
    let status = workspace.run(["status", "--porcelain", "-z", "--untracked-files=normal"])?;
    if !status.is_empty() {
        return Err(Error::Conflict(format!("{} has uncommitted changes ({}); pass --force to discard them", record.name, changed_paths(&status))));
    }
    let mut args = vec!["rev-list".to_string(), "--count".into(), "HEAD".into(), "--not".into()];
    if let Some(branch) = &record.branch {
        args.push(format!("--exclude={branch}"));
    }
    args.extend(["--branches".to_string(), "--remotes".into()]);
    let only_here = workspace.text(&args)?;
    if only_here != "0" {
        return Err(Error::Conflict(format!("{} has {only_here} commit(s) on no other branch or remote; push them or pass --force", record.name)));
    }
    Ok(())
}

fn changed_paths(status: &[u8]) -> String {
    let mut shown = Vec::new();
    let mut records = status.split(|byte| *byte == 0).filter(|record| record.len() > 3);
    while let Some(record) = records.next() {
        let (code, path) = record.split_at(3);
        shown.push(format!("{} {}", String::from_utf8_lossy(code).trim(), String::from_utf8_lossy(path)));
        if matches!(code[0], b'R' | b'C') {
            records.next();
        }
    }
    let total = shown.len();
    shown.truncate(LISTED_PATHS);
    if total > LISTED_PATHS {
        shown.push(format!("and {} more", total - LISTED_PATHS));
    }
    shown.join(", ")
}

pub(crate) fn remove(context: Context, repo: &RepoRecord, record: &WorkspaceRecord, options: &RemoveOptions) -> Result<RemoveReport> {
    let Context { home, store } = context;
    let exists = record.path.exists();
    let context = Context { home, store };
    if exists && !options.force {
        unsaved_work(record)?;
    }
    let trash = home.trash().join(format!("{}-{}", record.id, new_id()));
    let detail = RemoveDetail {
        repo_id: repo.id.clone(),
        path: record.path.clone(),
        branch: record.branch.clone(),
        trash: trash.clone(),
        delete_branch: options.delete_branch,
        force: options.force,
    };
    let journal = Journal::begin(home, store, REMOVE, &record.id, &detail)?;
    match dismantle(&context, repo, record, options, exists.then_some(trash), &journal) {
        Ok(report) => {
            journal.committed(RECORDED);
            Ok(report)
        }
        Err(error) => {
            if let Ok(running) = store.running_operations()
                && let Some(operation) = running.iter().find(|operation| operation.id == journal.id)
            {
                let _ = complete_remove(home, store, operation);
            }
            Err(error)
        }
    }
}

fn dismantle(context: &Context, repo: &RepoRecord, record: &WorkspaceRecord, options: &RemoveOptions, trash: Option<PathBuf>, journal: &Journal) -> Result<RemoveReport> {
    let Context { home, store } = *context;
    let git = Git::new(&repo.root);
    let mut deleting_in_background = false;
    if let Some(trash) = trash {
        match fs::rename(&record.path, &trash) {
            Ok(()) => {
                journal.step("moved_to_trash")?;
                crate::trash::delete(trash);
                deleting_in_background = true;
            }
            Err(_) => {
                fs::remove_dir_all(&record.path).map_err(Error::io(format!("deleting {}", record.path.display())))?;
                journal.step("moved_to_trash")?;
            }
        }
    }
    let mut branch_deleted = false;
    {
        let _lock = Lock::acquire(&home.repo_lock(&repo.id))?;
        retry_on_contention(|| git.run(["worktree", "prune"]))?;
        journal.step("pruned")?;
        if options.delete_branch {
            let flag = if options.force { "-D" } else { "-d" };
            if let Some(branch) = &record.branch {
                branch_deleted = retry_on_contention(|| git.run(["branch", flag, branch])).is_ok();
            }
            journal.step("branch_deleted")?;
        }
    }
    store.remove_workspace_and_finish(&record.id, journal.id, RECORDED, "done", now_seconds())?;
    Ok(RemoveReport { workspace: record.clone(), branch_deleted, deleting_in_background })
}
