pub mod process;

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub use process::Captured;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug)]
pub enum GitError {
    Spawn(std::io::Error),
    Timeout { command: String, after: Duration },
    Failed { command: String, code: Option<i32>, stderr: String },
}

impl GitError {
    pub fn stderr(&self) -> &str {
        match self {
            Self::Failed { stderr, .. } => stderr,
            _ => "",
        }
    }

    pub fn is_lock_contention(&self) -> bool {
        let stderr = self.stderr();
        let names_a_lock = stderr.contains(".lock") || stderr.contains("could not lock config file");
        names_a_lock && (stderr.contains("File exists") || stderr.contains("Unable to create") || stderr.contains("unable to lock"))
    }

    pub fn is_fetch_race(&self) -> bool {
        let stderr = self.stderr();
        stderr.contains("did not send all necessary objects")
            || (stderr.contains("bad object") && stderr.contains("worktrees/"))
            || (stderr.contains("cannot lock ref 'refs/remotes/") && stderr.contains("but expected"))
    }
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(cause) => write!(f, "could not run git: {cause}"),
            Self::Timeout { command, after } => write!(f, "{command} did not finish within {}s", after.as_secs()),
            Self::Failed { command, code, stderr } => {
                let code = code.map(|c| c.to_string()).unwrap_or_else(|| "signal".into());
                write!(f, "{command} failed ({code}): {}", stderr.trim())
            }
        }
    }
}

impl std::error::Error for GitError {}

#[derive(Debug, Clone)]
pub struct Git {
    directory: PathBuf,
    env: Vec<(OsString, OsString)>,
    config: Vec<String>,
    timeout: Duration,
}

impl Git {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self { directory: directory.into(), env: Vec::new(), config: Vec::new(), timeout: DEFAULT_TIMEOUT }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn config(mut self, setting: impl Into<String>) -> Self {
        self.config.push(setting.into());
        self
    }

    pub fn without_hooks(self) -> Self {
        self.config("core.hooksPath=/dev/null")
    }

    pub fn for_engine(self) -> Self {
        self.without_hooks().config("core.splitIndex=false")
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn command<I, S>(&self, args: I) -> (Command, String)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = Command::new("git");
        command.current_dir(&self.directory).env("GIT_TERMINAL_PROMPT", "0").env("LC_ALL", "C");
        for (key, value) in &self.env {
            command.env(key, value);
        }
        for setting in &self.config {
            command.arg("-c").arg(setting);
        }
        let mut shown = String::from("git");
        for arg in args {
            shown.push(' ');
            shown.push_str(&arg.as_ref().to_string_lossy());
            command.arg(arg);
        }
        (command, shown)
    }

    pub fn capture<I, S>(&self, args: I, input: Option<&[u8]>) -> Result<(Captured, String), GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (command, shown) = self.command(args);
        match process::run(command, input, self.timeout) {
            Ok(captured) => Ok((captured, shown)),
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => Err(GitError::Timeout { command: shown, after: self.timeout }),
            Err(error) => Err(GitError::Spawn(error)),
        }
    }

    pub fn run<I, S>(&self, args: I) -> Result<Vec<u8>, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.run_with_input(args, None)
    }

    pub fn run_with_input<I, S>(&self, args: I, input: Option<&[u8]>) -> Result<Vec<u8>, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (captured, shown) = self.capture(args, input)?;
        if captured.success() {
            Ok(captured.stdout)
        } else {
            Err(GitError::Failed { command: shown, code: captured.code, stderr: String::from_utf8_lossy(&captured.stderr).into_owned() })
        }
    }

    pub fn text<I, S>(&self, args: I) -> Result<String, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(String::from_utf8_lossy(&self.run(args)?).trim_end_matches(['\n', '\r']).to_string())
    }

    pub fn succeeds<I, S>(&self, args: I) -> Result<bool, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(self.capture(args, None)?.0.success())
    }

    pub fn path<I, S>(&self, args: I) -> Result<PathBuf, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(PathBuf::from(self.text(args)?))
    }

    pub fn resolve_commit(&self, revision: &str) -> Result<Option<String>, GitError> {
        let (captured, _) = self.capture(["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{revision}^{{commit}}")], None)?;
        Ok(captured.success().then(|| String::from_utf8_lossy(&captured.stdout).trim().to_string()))
    }

    pub fn branch_exists(&self, name: &str) -> Result<bool, GitError> {
        self.succeeds(["show-ref", "--verify", "--quiet", &format!("refs/heads/{name}")])
    }

    pub fn is_valid_branch_name(&self, name: &str) -> Result<bool, GitError> {
        self.succeeds(["check-ref-format", "--branch", name])
    }
}

pub fn retry_on_contention<T>(attempt: impl FnMut() -> Result<T, GitError>) -> Result<T, GitError> {
    retry_when(attempt, GitError::is_lock_contention)
}

pub fn retry_when<T>(mut attempt: impl FnMut() -> Result<T, GitError>, mut retryable: impl FnMut(&GitError) -> bool) -> Result<T, GitError> {
    let mut delay = Duration::from_millis(100);
    let mut retries_left = 3;
    loop {
        match attempt() {
            Err(error) if retries_left > 0 && retryable(&error) => {
                std::thread::sleep(delay);
                delay *= 2;
                retries_left -= 1;
            }
            outcome => return outcome,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub bare: bool,
    pub detached: bool,
    pub locked: bool,
    pub prunable: bool,
}

pub fn parse_worktree_list(porcelain: &[u8]) -> Vec<Worktree> {
    let mut worktrees = Vec::new();
    let mut current: Option<Worktree> = None;
    for field in porcelain.split(|byte| *byte == 0) {
        if field.is_empty() {
            if let Some(worktree) = current.take() {
                worktrees.push(worktree);
            }
            continue;
        }
        let text = String::from_utf8_lossy(field);
        let (key, value) = text.split_once(' ').unwrap_or((&text, ""));
        if key == "worktree" {
            if let Some(worktree) = current.take() {
                worktrees.push(worktree);
            }
            current = Some(Worktree { path: PathBuf::from(value), head: None, branch: None, bare: false, detached: false, locked: false, prunable: false });
            continue;
        }
        if let Some(worktree) = current.as_mut() {
            match key {
                "HEAD" => worktree.head = Some(value.to_string()),
                "branch" => worktree.branch = Some(value.trim_start_matches("refs/heads/").to_string()),
                "bare" => worktree.bare = true,
                "detached" => worktree.detached = true,
                "locked" => worktree.locked = true,
                "prunable" => worktree.prunable = true,
                _ => {}
            }
        }
    }
    if let Some(worktree) = current {
        worktrees.push(worktree);
    }
    worktrees
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(stderr: &str) -> GitError {
        GitError::Failed { command: "git".into(), code: Some(1), stderr: stderr.into() }
    }

    #[test]
    fn lock_contention_is_recognised_from_what_git_prints() {
        assert!(failed("error: could not lock config file /r/.git/config: File exists").is_lock_contention());
        assert!(failed("fatal: Unable to create '/r/.git/index.lock': File exists.").is_lock_contention());
        assert!(failed("error: cannot lock ref 'refs/heads/x': Unable to create '/r/.git/refs/heads/x.lock': File exists.").is_lock_contention());
        assert!(failed("error: Unable to create '/r/.git/packed-refs.lock': File exists.").is_lock_contention());
        assert!(!failed("fatal: a branch named 'x' already exists").is_lock_contention());
        assert!(!failed("error: cannot lock ref 'refs/remotes/origin/x': is at 1 but expected 2").is_lock_contention());
    }

    #[test]
    fn fetch_races_with_other_worktrees_are_recognised() {
        assert!(failed("error: /r/origin.git did not send all necessary objects").is_fetch_race());
        assert!(failed("fatal: bad object worktrees/feature-x/HEAD").is_fetch_race());
        assert!(failed("error: cannot lock ref 'refs/remotes/origin/main': is at 1 but expected 2").is_fetch_race());
        assert!(!failed("fatal: couldn't find remote ref refs/heads/nope").is_fetch_race());
        assert!(!failed("fatal: bad object HEAD").is_fetch_race());
    }

    #[test]
    fn retries_stop_after_success_or_a_different_error() {
        let mut calls = 0;
        let outcome: Result<u32, GitError> = retry_on_contention(|| {
            calls += 1;
            if calls < 3 { Err(failed("fatal: Unable to create '/r/.git/index.lock': File exists.")) } else { Ok(calls) }
        });
        assert_eq!(outcome.unwrap(), 3);
        let mut calls = 0;
        let outcome: Result<u32, GitError> = retry_on_contention(|| {
            calls += 1;
            Err(failed("fatal: not a git repository"))
        });
        assert!(outcome.is_err());
        assert_eq!(calls, 1);
        let mut calls = 0;
        let outcome: Result<u32, GitError> = retry_on_contention(|| {
            calls += 1;
            Err(failed("fatal: Unable to create '/r/.git/index.lock': File exists."))
        });
        assert!(outcome.is_err());
        assert_eq!(calls, 4);
    }
}
