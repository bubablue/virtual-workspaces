use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use vws_git::Git;
use vws_index::HashKind;
use vws_store::Fingerprint;

use crate::config::{Caches, Outputs, Step};
use crate::support::request_environment;
use crate::{Error, Result};

const GIT_LOCATION_VARIABLES: &[&str] = &["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"];
const FINGERPRINT_TIMEOUT: Duration = Duration::from_secs(120);
const LISTED_PATHS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    Template,
    Workspace,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Template => "template",
            Self::Workspace => "workspace",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepReason {
    Always,
    New,
    Definition,
    Inputs,
    Tools,
}

impl fmt::Display for StepReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Always => "always",
            Self::New => "new",
            Self::Definition => "definition",
            Self::Inputs => "inputs",
            Self::Tools => "tools",
        })
    }
}

fn shell(step: &Step, script: &str, root: &Path, stage: Stage) -> Command {
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(script).current_dir(root);
    if let Some(environment) = request_environment() {
        command.env_clear().envs(environment);
    }
    for name in GIT_LOCATION_VARIABLES {
        command.env_remove(name);
    }
    if stage == Stage::Template
        && let Some(parent) = root.parent()
    {
        command.env("GIT_CEILING_DIRECTORIES", parent);
    }
    command.envs(&step.env).env("VWS_PHASE", stage.name()).env("VWS_STEP", &step.name).env("VWS_ROOT", root);
    command
}

pub(crate) fn run(step: &Step, root: &Path, stage: Stage) -> Result<u64> {
    let started = Instant::now();
    let timeout = Duration::from_secs(step.timeout_secs);
    let captured = vws_git::process::run(shell(step, &step.run, root, stage), None, timeout).map_err(|error| {
        if error.kind() == ErrorKind::TimedOut {
            Error::Setup(format!("setup step {} did not finish within {}s in {}", step.name, step.timeout_secs, root.display()))
        } else {
            Error::Setup(format!("setup step {} could not start in {}: {error}", step.name, root.display()))
        }
    })?;
    if !captured.success() {
        let code = captured.code.map(|c| c.to_string()).unwrap_or_else(|| "signal".into());
        return Err(Error::Setup(format!("setup step {} failed ({code}) in {}: {}", step.name, root.display(), captured.stderr_tail(1500))));
    }
    Ok(started.elapsed().as_millis() as u64)
}

fn digest(material: &[u8]) -> String {
    vws_index::hex(&HashKind::Sha256.digest(material))
}

#[derive(Serialize)]
struct Definition<'a> {
    run: &'a str,
    env: &'a BTreeMap<String, String>,
    inputs: &'a Option<Vec<String>>,
    fingerprint: &'a [String],
}

fn definition(step: &Step) -> Result<String> {
    let material = serde_json::to_vec(&Definition { run: &step.run, env: &step.env, inputs: &step.inputs, fingerprint: &step.fingerprint })
        .map_err(|error| Error::State(error.to_string()))?;
    Ok(digest(&material))
}

fn inputs(git: &Git, hash: HashKind, commit: &str, patterns: Option<&[String]>) -> Result<String> {
    let material = match patterns {
        None => format!("tree {}", git.text(["rev-parse", "--verify", &format!("{commit}^{{tree}}")])?).into_bytes(),
        Some([]) => Vec::new(),
        Some(patterns) => {
            let empty_tree = vws_index::hex(&hash.digest(b"tree 0\0"));
            let mut args: Vec<String> = ["diff-tree", "-r", "-z", "--no-commit-id", "--no-renames", "--raw", "--no-abbrev"].map(String::from).to_vec();
            args.extend([empty_tree, commit.to_string(), "--".to_string()]);
            args.extend(patterns.iter().map(|pattern| format!(":(glob){pattern}")));
            git.run(&args)?
        }
    };
    Ok(digest(&material))
}

struct CachedOutput {
    at: Instant,
    stdout: Vec<u8>,
}

struct FingerprintCache {
    lifetime: Duration,
    entries: HashMap<String, CachedOutput>,
}

static FINGERPRINT_CACHE: Mutex<Option<FingerprintCache>> = Mutex::new(None);
const SHELL_SYNTAX: [char; 9] = ['|', ';', '&', '$', '`', '<', '>', '(', ')'];

pub fn enable_fingerprint_cache(lifetime: Duration) {
    *FINGERPRINT_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(FingerprintCache { lifetime, entries: HashMap::new() });
}

fn cache_key(step: &Step, command: &str) -> Option<String> {
    if command.contains(SHELL_SYNTAX) {
        return None;
    }
    let program = command.split_whitespace().next()?;
    let search_path = request_environment().and_then(|environment| environment.get("PATH").cloned()).or_else(|| std::env::var("PATH").ok())?;
    let resolved = if program.contains('/') {
        PathBuf::from(program)
    } else {
        std::env::split_paths(&search_path).map(|folder| folder.join(program)).find(|candidate| candidate.is_file())?
    };
    let resolved = resolved.canonicalize().ok()?;
    let metadata = fs::metadata(&resolved).ok()?;
    let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    let material = format!("{command}\0{:?}\0{search_path}\0{}\0{modified}\0{}", step.env, resolved.display(), metadata.len());
    Some(digest(material.as_bytes()))
}

fn cached(key: &str) -> Option<Vec<u8>> {
    let guard = FINGERPRINT_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let cache = guard.as_ref()?;
    cache.entries.get(key).filter(|entry| entry.at.elapsed() < cache.lifetime).map(|entry| entry.stdout.clone())
}

fn remember(key: String, stdout: &[u8]) {
    if let Some(cache) = FINGERPRINT_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_mut() {
        cache.entries.insert(key, CachedOutput { at: Instant::now(), stdout: stdout.to_vec() });
    }
}

fn cache_enabled() -> bool {
    FINGERPRINT_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_some()
}

fn tools(step: &Step, root: &Path, stage: Stage) -> Result<String> {
    let mut material = format!("{}-{}\0", std::env::consts::OS, std::env::consts::ARCH).into_bytes();
    for command in &step.fingerprint {
        let key = if cache_enabled() { cache_key(step, command) } else { None };
        let stdout = match key.as_deref().and_then(cached) {
            Some(stdout) => stdout,
            None => {
                let captured = vws_git::process::run(shell(step, command, root, stage), None, FINGERPRINT_TIMEOUT)
                    .map_err(|error| Error::Setup(format!("fingerprint command `{command}` of setup step {} could not run in {}: {error}", step.name, root.display())))?;
                if !captured.success() {
                    return Err(Error::Setup(format!("fingerprint command `{command}` of setup step {} failed in {}: {}", step.name, root.display(), captured.stderr_tail(500))));
                }
                if let Some(key) = key {
                    remember(key, &captured.stdout);
                }
                captured.stdout
            }
        };
        material.extend_from_slice(command.as_bytes());
        material.push(0);
        material.extend_from_slice(&stdout);
        material.push(0);
    }
    Ok(digest(&material))
}

pub(crate) fn fingerprint(git: &Git, hash: HashKind, commit: &str, step: &Step, root: &Path, stage: Stage) -> Result<Fingerprint> {
    Ok(Fingerprint { definition: definition(step)?, inputs: inputs(git, hash, commit, step.inputs.as_deref())?, tools: tools(step, root, stage)? })
}

pub(crate) fn difference(template: &Fingerprint, current: &Fingerprint) -> Option<StepReason> {
    if template.definition != current.definition {
        Some(StepReason::Definition)
    } else if template.inputs != current.inputs {
        Some(StepReason::Inputs)
    } else if template.tools != current.tools {
        Some(StepReason::Tools)
    } else {
        None
    }
}

fn listing(git: &Git, args: &[String]) -> Result<Vec<PathBuf>> {
    let output = git.run(args)?;
    Ok(output.split(|byte| *byte == 0).filter(|item| !item.is_empty()).map(|item| PathBuf::from(OsStr::from_bytes(item.strip_suffix(b"/").unwrap_or(item)))).collect())
}

fn ignored(git: &Git, patterns: Option<&[String]>) -> Result<Vec<PathBuf>> {
    let mut args: Vec<String> = ["ls-files", "-z", "--others", "--ignored", "--directory"].map(String::from).to_vec();
    match patterns {
        None => args.push("--exclude-standard".into()),
        Some(patterns) => args.extend(patterns.iter().map(|pattern| format!("--exclude={pattern}"))),
    }
    listing(git, &args)
}

pub(crate) fn untracked(git: &Git) -> Result<Vec<PathBuf>> {
    listing(git, &["ls-files", "-z", "--others", "--exclude-standard", "--directory"].map(String::from))
}

pub(crate) fn describe(paths: &[PathBuf]) -> String {
    let mut shown: Vec<String> = paths.iter().take(LISTED_PATHS).map(|path| path.display().to_string()).collect();
    if paths.len() > LISTED_PATHS {
        shown.push(format!("and {} more", paths.len() - LISTED_PATHS));
    }
    shown.join(", ")
}

fn remove(path: &Path) -> Result<()> {
    let outcome = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match outcome {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(Error::Io { context: format!("deleting {}", path.display()), cause: error }),
        _ => Ok(()),
    }
}

fn keep_only(root: &Path, entry: &Path, keep: &[PathBuf]) -> Result<()> {
    if keep.iter().any(|kept| entry.starts_with(kept)) {
        return Ok(());
    }
    let absolute = root.join(entry);
    let holds_kept = keep.iter().any(|kept| kept.starts_with(entry));
    let is_dir = fs::symlink_metadata(&absolute).map(|metadata| metadata.is_dir()).unwrap_or(false);
    if !(holds_kept && is_dir) {
        return remove(&absolute);
    }
    for child in fs::read_dir(&absolute).map_err(Error::io(format!("reading {}", absolute.display())))? {
        let child = child.map_err(Error::io(format!("reading {}", absolute.display())))?;
        keep_only(root, &entry.join(child.file_name()), keep)?;
    }
    Ok(())
}

pub(crate) fn settle_outputs(template: &Git, root: &Path, outputs: &Outputs, caches: &Caches) -> Result<Vec<String>> {
    let stray = untracked(template)?;
    if !stray.is_empty() {
        return Err(Error::Setup(format!("setup left files that are neither tracked nor ignored: {}; ignore them in .gitignore or .git/info/exclude", describe(&stray))));
    }
    if !outputs.include.is_empty() {
        let keep = ignored(template, Some(&outputs.include))?;
        for entry in ignored(template, None)? {
            keep_only(root, &entry, &keep)?;
        }
    }
    if !outputs.exclude.is_empty() {
        for entry in ignored(template, Some(&outputs.exclude))? {
            remove(&root.join(entry))?;
        }
    }
    for cache in &caches.paths {
        remove(&root.join(cache))?;
    }
    kept_outputs(template, root)
}

pub(crate) fn kept_outputs(git: &Git, root: &Path) -> Result<Vec<String>> {
    let kept = ignored(git, None)?;
    Ok(kept
        .into_iter()
        .map(|path| {
            let is_dir = fs::symlink_metadata(root.join(&path)).map(|metadata| metadata.is_dir()).unwrap_or(false);
            let text = path.to_string_lossy().into_owned();
            if is_dir { text + "/" } else { text }
        })
        .collect())
}
