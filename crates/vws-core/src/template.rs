use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use vws_git::Git;
use vws_index::{HashKind, Index};
use vws_store::{Fingerprint, Fixup, FixupKind, RepoRecord, Store, TemplateRecord, TemplateStep, TemplateStepStatus};

const BINARY_EXAMPLES: usize = 10;

use crate::adopt::{Missing, adopt, reject_unsupported_entries, settle};
use crate::home::Home;
use crate::journal::{Journal, RECORDED, TEMPLATE};
use crate::recovery::{ROLLED_BACK, TemplateDetail, remove_tree};
use crate::setup::Stage;
use crate::support::{Lock, Phase, Timer, new_id, now_seconds};
use crate::{Error, Result, config, fixups, repo, setup};

#[derive(Debug, Clone)]
pub struct TemplateOptions {
    pub base: Option<String>,
    pub fetch: bool,
    pub setup: bool,
}

impl Default for TemplateOptions {
    fn default() -> Self {
        Self { base: None, fetch: false, setup: true }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BuildMode {
    Full,
    Incremental,
    Current,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateReport {
    pub template: TemplateRecord,
    pub mode: BuildMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub rehashed: usize,
    pub binary_fixup_examples: Vec<PathBuf>,
    pub phases: Vec<Phase>,
    pub total_ms: u64,
}

enum Attempt {
    Fallback(String),
    Failed(Error),
}

impl<E: Into<Error>> From<E> for Attempt {
    fn from(error: E) -> Self {
        Self::Failed(error.into())
    }
}

trait Fallback<T> {
    fn or_fall_back(self, phase: &str) -> std::result::Result<T, Attempt>;
}

impl<T, E: Into<Error>> Fallback<T> for std::result::Result<T, E> {
    fn or_fall_back(self, phase: &str) -> std::result::Result<T, Attempt> {
        self.map_err(|error| Attempt::Fallback(format!("{phase}: {}", error.into())))
    }
}

pub(crate) fn hash_of(repo: &RepoRecord) -> Result<HashKind> {
    HashKind::from_object_format(&repo.object_format).ok_or_else(|| Error::Unsupported(format!("object format {} is not supported", repo.object_format)))
}

pub(crate) fn template_git(repo: &RepoRecord, tree: &Path, index: &Path) -> Git {
    Git::new(tree).env("GIT_DIR", &repo.common_dir).env("GIT_WORK_TREE", tree).env("GIT_INDEX_FILE", index).for_engine()
}

struct Draft {
    id: String,
    base: String,
    base_ref: String,
    commit: String,
    directory: PathBuf,
    tree: PathBuf,
    index: PathBuf,
}

struct Target {
    base: String,
    base_ref: String,
    commit: String,
}

pub(crate) fn fetch_base(git: &Git, base: &str, timeout: Duration, extra: &[&str]) -> Result<()> {
    let mut fetcher = git.clone().timeout(timeout);
    for (key, value) in crate::support::request_environment().unwrap_or_default() {
        fetcher = fetcher.env(key, value);
    }
    let refspec = format!("+refs/heads/{base}:refs/remotes/origin/{base}");
    let mut args = vec!["fetch", "--quiet"];
    args.extend_from_slice(extra);
    args.extend(["origin", refspec.as_str()]);
    vws_git::retry_when(|| fetcher.run(&args), |error| error.is_lock_contention() || error.is_fetch_race())?;
    Ok(())
}

fn resolve_target(home: &Home, repo: &RepoRecord, options: &TemplateOptions, timer: &mut Timer) -> Result<Target> {
    let git = Git::new(&repo.root);
    let base = options.base.clone().unwrap_or_else(|| repo.base.clone());
    if options.fetch && repo::has_origin(&git)? {
        let _guard = Lock::acquire(&home.repo_lock(&repo.id))?;
        fetch_base(&git, &base, Duration::from_secs(900), &[])?;
        timer.mark("fetch");
    }
    let (base_ref, commit) = repo::resolve_base(&git, &base)?;
    Ok(Target { base, base_ref, commit })
}

fn start_draft(home: &Home, store: &Store, repo: &RepoRecord, target: &Target) -> Result<(Draft, Journal)> {
    let id = new_id();
    let directory = home.templates().join(&repo.id).join(&id);
    let journal = Journal::begin(home, store, TEMPLATE, &id, &TemplateDetail { repo_id: repo.id.clone(), directory: directory.clone() })?;
    let draft = Draft {
        tree: directory.join("tree"),
        index: directory.join("index"),
        id,
        base: target.base.clone(),
        base_ref: target.base_ref.clone(),
        commit: target.commit.clone(),
        directory,
    };
    if let Err(error) = fs::create_dir_all(&draft.tree) {
        let _ = store.finish_operation(journal.id, ROLLED_BACK, now_seconds());
        return Err(Error::Io { context: format!("creating {}", draft.tree.display()), cause: error });
    }
    Ok((draft, journal))
}

fn abandon(store: &Store, draft: &Draft, journal: &Journal) {
    if remove_tree(&draft.directory).is_ok() {
        let _ = store.finish_operation(journal.id, ROLLED_BACK, now_seconds());
    }
}

fn record(store: &Store, journal: &Journal, template: &TemplateRecord) -> Result<()> {
    store.add_template_and_finish(template, Some((journal.id, RECORDED, now_seconds())))?;
    journal.committed(RECORDED);
    Ok(())
}

pub(crate) fn build(home: &Home, store: &Store, repo: &RepoRecord, options: &TemplateOptions, local_config: Option<&str>) -> Result<TemplateReport> {
    let _lock = Lock::acquire(&home.template_lock(&repo.id))?;
    let mut timer = Timer::start();
    let target = resolve_target(home, repo, options, &mut timer)?;
    build_locked(home, store, repo, &target, options, local_config, timer, None)
}

#[allow(clippy::too_many_arguments)]
fn build_locked(
    home: &Home,
    store: &Store,
    repo: &RepoRecord,
    target: &Target,
    options: &TemplateOptions,
    local_config: Option<&str>,
    mut timer: Timer,
    reason: Option<(String, String)>,
) -> Result<TemplateReport> {
    let git = Git::new(&repo.root);
    let (draft, journal) = start_draft(home, store, repo, target)?;
    match populate(repo, &git, &draft, options, local_config, &journal, &mut timer).and_then(|built| record(store, &journal, &built.0).map(|_| built)) {
        Ok((template, rehashed, binary_fixup_examples)) => {
            let (previous, reason) = reason.map(|(previous, reason)| (Some(previous), Some(reason))).unwrap_or((None, None));
            Ok(TemplateReport { template, mode: BuildMode::Full, previous, reason, rehashed, binary_fixup_examples, total_ms: timer.total_ms(), phases: timer.phases })
        }
        Err(error) => {
            abandon(store, &draft, &journal);
            Err(error)
        }
    }
}

pub(crate) fn refresh(
    home: &Home,
    store: &Store,
    repo: &RepoRecord,
    options: &TemplateOptions,
    local_config: Option<&str>,
    previous: Option<TemplateRecord>,
) -> Result<TemplateReport> {
    let _lock = Lock::acquire(&home.template_lock(&repo.id))?;
    let mut timer = Timer::start();
    let target = resolve_target(home, repo, options, &mut timer)?;
    let Some(previous) = previous.filter(|previous| previous.tree.is_dir() && previous.index.is_file()) else {
        return build_locked(home, store, repo, &target, options, local_config, timer, None);
    };
    let fallback = |reason: String, timer: Timer| build_locked(home, store, repo, &target, options, local_config, timer, Some((previous.id.clone(), reason)));
    if previous.binary_fixups > 0 {
        return fallback(format!("{} binary files in the previous template name its path", previous.binary_fixups), timer);
    }
    let git = Git::new(&repo.root);
    if git.resolve_commit(&previous.commit)?.is_none() {
        return fallback("the previous template's commit no longer exists".into(), timer);
    }
    if previous.commit == target.commit && options.setup && unchanged_setup(repo, &git, &previous, local_config)? {
        return Ok(TemplateReport {
            template: previous,
            mode: BuildMode::Current,
            previous: None,
            reason: None,
            rehashed: 0,
            binary_fixup_examples: Vec::new(),
            total_ms: timer.total_ms(),
            phases: timer.phases,
        });
    }
    let (draft, journal) = start_draft(home, store, repo, &target)?;
    match populate_from(repo, &git, &draft, &previous, options, local_config, &journal, &mut timer) {
        Ok(template) => {
            if let Err(error) = record(store, &journal, &template.0) {
                abandon(store, &draft, &journal);
                return Err(error);
            }
            Ok(TemplateReport {
                template: template.0,
                mode: BuildMode::Incremental,
                previous: Some(previous.id.clone()),
                reason: None,
                rehashed: template.1,
                binary_fixup_examples: Vec::new(),
                total_ms: timer.total_ms(),
                phases: timer.phases,
            })
        }
        Err(Attempt::Failed(error)) => {
            abandon(store, &draft, &journal);
            Err(error)
        }
        Err(Attempt::Fallback(reason)) => {
            abandon(store, &draft, &journal);
            drop(journal);
            fallback(reason, timer)
        }
    }
}

fn unchanged_setup(repo: &RepoRecord, git: &Git, previous: &TemplateRecord, local_config: Option<&str>) -> Result<bool> {
    let hash = hash_of(repo)?;
    let effective = config::effective(git, &previous.commit, local_config)?;
    if effective.config.setup.len() != previous.setup.len() {
        return Ok(false);
    }
    for (step, built) in effective.config.setup.iter().zip(&previous.setup) {
        if step.name != built.name || built.status == TemplateStepStatus::Skipped {
            return Ok(false);
        }
        let current = setup::fingerprint(git, hash, &previous.commit, step, &previous.tree, Stage::Template)?;
        if setup::difference(&built.fingerprint, &current).is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn populate_from(
    repo: &RepoRecord,
    git: &Git,
    draft: &Draft,
    previous: &TemplateRecord,
    options: &TemplateOptions,
    local_config: Option<&str>,
    journal: &Journal,
    timer: &mut Timer,
) -> std::result::Result<(TemplateRecord, usize), Attempt> {
    let hash = hash_of(repo)?;
    let template = template_git(repo, &draft.tree, &draft.index);
    let entries = vws_storage::top_level_entries(&previous.tree).or_fall_back("listing the previous template")?;
    let threads = vws_storage::default_threads();
    vws_storage::clone_split(&previous.tree, &draft.tree, &entries, threads, threads * 16).or_fall_back("cloning the previous template")?;
    fixups::apply(&previous.tree, &previous.fixups, &draft.tree).or_fall_back("rewriting the previous template's path")?;
    let adoption = adopt(&previous.index, &previous.tree, hash, &draft.tree, Missing::Refuse).or_fall_back("adopting the previous index")?;
    adoption.index.write_locked(&draft.index).map_err(Error::from).or_fall_back("writing the index")?;
    journal.step("cloned")?;
    timer.mark("clone");

    if previous.commit != draft.commit {
        repo::refuse_case_collisions(git, &draft.commit, &draft.tree)?;
        template.run(["read-tree", "-m", "-u", &previous.commit, &draft.commit]).or_fall_back("updating to the new commit")?;
    }
    reject_unsupported_entries(&Index::read(&draft.index, hash)?)?;
    journal.step("checked_out")?;
    timer.mark("checkout");

    let effective = config::effective(git, &draft.commit, local_config)?;
    let mut steps = Vec::with_capacity(effective.config.setup.len());
    for step in &effective.config.setup {
        if !options.setup {
            steps.push(TemplateStep { name: step.name.clone(), status: TemplateStepStatus::Skipped, ms: 0, fingerprint: Fingerprint::default() });
            continue;
        }
        let fingerprint = setup::fingerprint(git, hash, &draft.commit, step, &draft.tree, Stage::Template)?;
        let built = previous.setup.iter().find(|built| built.name == step.name && built.status != TemplateStepStatus::Skipped);
        let reusable = built.is_some_and(|built| setup::difference(&built.fingerprint, &fingerprint).is_none());
        if reusable {
            steps.push(TemplateStep { name: step.name.clone(), status: TemplateStepStatus::Reused, ms: 0, fingerprint });
        } else {
            let ms = setup::run(step, &draft.tree, Stage::Template)?;
            steps.push(TemplateStep { name: step.name.clone(), status: TemplateStepStatus::Ran, ms, fingerprint });
        }
    }
    journal.step("set_up")?;
    timer.mark("setup");

    let outputs = setup::settle_outputs(&template, &draft.tree, &effective.config.outputs, &effective.config.caches).or_fall_back("settling outputs")?;
    timer.mark("outputs");

    let nothing_ran = steps.iter().all(|step| step.status != TemplateStepStatus::Ran);
    let fixups = if nothing_ran && outputs == previous.outputs {
        previous.fixups.clone()
    } else {
        let (binary, fixups): (Vec<Fixup>, Vec<Fixup>) =
            fixups::scan(&draft.tree, &outputs, effective.config.fixups.max_text_bytes)?.into_iter().partition(|fixup| fixup.kind == FixupKind::Binary);
        if !binary.is_empty() {
            return Err(Attempt::Fallback(format!("{} binary files now name the template path", binary.len())));
        }
        fixups
    };
    timer.mark("scan");

    let rehashed = settle(&template, &draft.tree, &draft.index, hash).or_fall_back("verifying the index")?;
    let entries = Index::read(&draft.index, hash)?.entries.len();
    journal.step("settled")?;
    timer.mark("settle");

    let record = TemplateRecord {
        id: draft.id.clone(),
        repo_id: repo.id.clone(),
        base: draft.base.clone(),
        base_ref: draft.base_ref.clone(),
        commit: draft.commit.clone(),
        directory: draft.directory.clone(),
        tree: draft.tree.clone(),
        index: draft.index.clone(),
        config_source: effective.source,
        setup: steps,
        outputs,
        fixups,
        binary_fixups: 0,
        entries,
        built_at: now_seconds(),
        build_ms: timer.total_ms(),
        current: true,
    };
    Ok((record, rehashed))
}

fn populate(
    repo: &RepoRecord,
    git: &Git,
    draft: &Draft,
    options: &TemplateOptions,
    local_config: Option<&str>,
    journal: &Journal,
    timer: &mut Timer,
) -> Result<(TemplateRecord, usize, Vec<PathBuf>)> {
    let hash = hash_of(repo)?;
    let template = template_git(repo, &draft.tree, &draft.index);
    repo::refuse_case_collisions(git, &draft.commit, &draft.tree)?;
    template.run(["read-tree", "-u", "--reset", &draft.commit])?;
    let toplevel = template.path(["rev-parse", "--show-toplevel"])?;
    if toplevel.canonicalize().ok().as_deref() != Some(draft.tree.as_path()) {
        return Err(Error::State(format!("the template work tree resolved to {}, not {}", toplevel.display(), draft.tree.display())));
    }
    reject_unsupported_entries(&Index::read(&draft.index, hash)?)?;
    journal.step("checked_out")?;
    timer.mark("checkout");

    let effective = config::effective(git, &draft.commit, local_config)?;
    let mut steps = Vec::with_capacity(effective.config.setup.len());
    for step in &effective.config.setup {
        if !options.setup {
            steps.push(TemplateStep { name: step.name.clone(), status: TemplateStepStatus::Skipped, ms: 0, fingerprint: Fingerprint::default() });
            continue;
        }
        let fingerprint = setup::fingerprint(git, hash, &draft.commit, step, &draft.tree, Stage::Template)?;
        let ms = setup::run(step, &draft.tree, Stage::Template)?;
        steps.push(TemplateStep { name: step.name.clone(), status: TemplateStepStatus::Ran, ms, fingerprint });
    }
    journal.step("set_up")?;
    timer.mark("setup");

    let outputs = setup::settle_outputs(&template, &draft.tree, &effective.config.outputs, &effective.config.caches)?;
    timer.mark("outputs");

    let (binary, fixups): (Vec<Fixup>, Vec<Fixup>) =
        fixups::scan(&draft.tree, &outputs, effective.config.fixups.max_text_bytes)?.into_iter().partition(|fixup| fixup.kind == FixupKind::Binary);
    let binary_fixup_examples: Vec<PathBuf> = binary.iter().take(BINARY_EXAMPLES).map(|fixup| fixup.path.clone()).collect();
    timer.mark("scan");

    let rehashed = settle(&template, &draft.tree, &draft.index, hash)?;
    let entries = Index::read(&draft.index, hash)?.entries.len();
    journal.step("settled")?;
    timer.mark("settle");

    let record = TemplateRecord {
        id: draft.id.clone(),
        repo_id: repo.id.clone(),
        base: draft.base.clone(),
        base_ref: draft.base_ref.clone(),
        commit: draft.commit.clone(),
        directory: draft.directory.clone(),
        tree: draft.tree.clone(),
        index: draft.index.clone(),
        config_source: effective.source,
        setup: steps,
        outputs,
        fixups,
        binary_fixups: binary.len(),
        entries,
        built_at: now_seconds(),
        build_ms: timer.total_ms(),
        current: true,
    };
    Ok((record, rehashed, binary_fixup_examples))
}
