#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

const CRASHED: i32 = 99;
static COUNTER: AtomicU32 = AtomicU32::new(0);

const CONFIG: &str = "[[setup]]\nname = \"out\"\nrun = \"mkdir -p out && echo made > out/file\"\ninputs = [\"deps.txt\"]\n";

fn isolated(command: &mut Command) -> &mut Command {
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env_remove("VWS_HOME")
        .env_remove("VWS_TEST_CRASH_AT")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = isolated(&mut Command::new("git")).args(args).current_dir(dir).output().unwrap();
    assert!(output.status.success(), "git {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim_end().to_string()
}

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let root = std::env::temp_dir().join(format!("vws-recovery-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let origin = root.join("origin.git");
        let repo = root.join("app");
        git(&root, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
        git(&root, &["clone", "-q", origin.to_str().unwrap(), repo.to_str().unwrap()]);
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join(".gitignore"), "out/\n").unwrap();
        fs::write(repo.join("deps.txt"), "1\n").unwrap();
        fs::write(repo.join(".vws.toml"), config).unwrap();
        for i in 0..20 {
            fs::write(repo.join(format!("src/f{i:02}.txt")), format!("{i}\n")).unwrap();
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        git(&repo, &["push", "-q", "origin", "HEAD:main"]);
        git(&repo, &["remote", "set-head", "origin", "main"]);
        let fixture = Self { home: root.join("home"), root, repo };
        fixture.ok(&["repo", "add", fixture.repo.to_str().unwrap()]);
        fixture
    }

    fn command(&self, args: &[&str], crash_at: Option<&str>) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vws"));
        isolated(&mut command).arg("--home").arg(&self.home).args(args).stdin(Stdio::null());
        if let Some(step) = crash_at {
            command.env("VWS_TEST_CRASH_AT", step);
        }
        command
    }

    fn vws(&self, args: &[&str], crash_at: Option<&str>) -> Output {
        self.command(args, crash_at).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.vws(args, None);
        assert!(output.status.success(), "vws {args:?}: {}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        serde_json::from_str(&self.ok(&all)).unwrap()
    }

    fn crash(&self, args: &[&str], step: &str) {
        let output = self.vws(args, Some(step));
        assert_eq!(output.status.code(), Some(CRASHED), "{step}: {}", String::from_utf8_lossy(&output.stderr));
    }

    fn workspace_path(&self, branch: &str) -> PathBuf {
        self.root.join("workspaces").join(branch.replace('/', "-"))
    }

    fn create(&self, branch: &str) -> PathBuf {
        let path = self.workspace_path(branch);
        self.ok(&["create", self.repo.to_str().unwrap(), branch, "--path", path.to_str().unwrap()]);
        path
    }

    fn running_operations(&self) -> Vec<Value> {
        let report = self.json(&["recover", "--list"]);
        report["operations"].as_array().unwrap().iter().filter(|o| o["status"] == "running").cloned().collect()
    }

    fn lock_files(&self) -> Vec<String> {
        fs::read_dir(self.home.join("locks")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|name| name.starts_with("operation-")).collect()
    }

    fn trash_entries(&self) -> usize {
        fs::read_dir(self.home.join("trash.noindex")).unwrap().count()
    }

    fn template_folders(&self) -> usize {
        fs::read_dir(self.home.join("templates.noindex")).unwrap().map(|repo| fs::read_dir(repo.unwrap().path()).unwrap().count()).sum()
    }

    fn assert_clean(&self, step: &str, gone_branch: Option<&str>, gone_path: Option<&Path>) {
        if let Some(path) = gone_path {
            assert!(!path.exists(), "{step}: {} is left over", path.display());
        }
        if let Some(branch) = gone_branch {
            assert_eq!(git(&self.repo, &["branch", "--list", branch]), "", "{step}: branch {branch} is left over");
            let listed = self.json(&["list"]);
            assert!(listed.as_array().unwrap().iter().all(|w| w["branch"] != branch), "{step}: record for {branch} is left over");
        }
        let worktrees = git(&self.repo, &["worktree", "list", "--porcelain"]);
        let expected = 1 + self.json(&["list"]).as_array().unwrap().len();
        assert_eq!(worktrees.lines().filter(|l| l.starts_with("worktree ")).count(), expected, "{step}: {worktrees}");
        assert!(self.running_operations().is_empty(), "{step}: operations still running");
        assert!(self.lock_files().is_empty(), "{step}: lock files left: {:?}", self.lock_files());
        assert_eq!(self.template_folders(), self.json(&["template", "list"]).as_array().unwrap().len(), "{step}: template folders without records");
    }

    fn wait_for_empty_trash(&self) {
        let started = Instant::now();
        while self.trash_entries() > 0 && started.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(self.trash_entries(), 0, "the trash is not emptied");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn single(report: &Value) -> &Value {
    let entries = report.as_array().unwrap();
    assert_eq!(entries.len(), 1, "{report}");
    &entries[0]
}

#[test]
fn an_interrupted_create_is_rolled_back_after_every_step() {
    let fixture = Fixture::new(CONFIG);
    fixture.ok(&["template", "build", fixture.repo.to_str().unwrap()]);
    let repo = fixture.repo.to_str().unwrap();
    for step in ["started", "worktree_added", "cloned", "index_written", "branch_created"] {
        let branch = format!("crash/{step}");
        let path = fixture.workspace_path(&branch);
        fixture.crash(&["create", repo, &branch, "--path", path.to_str().unwrap()], &format!("create:{step}"));
        assert_eq!(fixture.running_operations().len(), 0, "{step}: listing recovers before it reports");
        fixture.assert_clean(step, Some(&branch), Some(&path));
    }

    for step in ["worktree_added", "branch_created"] {
        let branch = format!("explicit/{step}");
        let path = fixture.workspace_path(&branch);
        fixture.crash(&["create", repo, &branch, "--path", path.to_str().unwrap()], &format!("create:{step}"));
        let output = fixture.command(&["--json", "recover"], None).output().unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let entry = single(&report);
        assert_eq!((entry["kind"].as_str(), entry["outcome"].as_str(), entry["step"].as_str()), (Some("create"), Some("rolled_back"), Some(step)), "{report}");
        fixture.assert_clean(step, Some(&branch), Some(&path));
    }

    let source = fixture.create("fork/source");
    fs::write(source.join("draft.txt"), "uncommitted\n").unwrap();
    for step in ["worktree_added", "cloned", "index_written", "branch_created"] {
        let branch = format!("fork/{step}");
        let path = fixture.workspace_path(&branch);
        fixture.crash(&["fork", source.to_str().unwrap(), &branch, "--path", path.to_str().unwrap()], &format!("create:{step}"));
        let report = fixture.json(&["recover"]);
        assert_eq!(single(&report)["outcome"], "rolled_back", "fork {step}: {report}");
        fixture.assert_clean(step, Some(&branch), Some(&path));
    }
    assert_eq!(fs::read_to_string(source.join("draft.txt")).unwrap(), "uncommitted\n");

    let detached = fixture.workspace_path("crash/detached");
    fixture.crash(&["create", repo, "--detach", "--name", "crash-detached", "--path", detached.to_str().unwrap()], "create:checked_out");
    let report = fixture.json(&["recover"]);
    assert_eq!(single(&report)["outcome"], "rolled_back", "{report}");
    fixture.assert_clean("detached", None, Some(&detached));

    let path = fixture.workspace_path("crash/recorded");
    fixture.crash(&["create", repo, "crash/recorded", "--path", path.to_str().unwrap()], "create:recorded");
    assert!(fixture.json(&["recover"]).as_array().unwrap().is_empty());
    assert_eq!(git(&path, &["status", "--porcelain"]), "");
    assert_eq!(fs::read_to_string(path.join("out/file")).unwrap(), "made\n");
    fixture.assert_clean("recorded", None, None);
}

#[test]
fn an_interrupted_remove_is_completed_after_every_step() {
    let fixture = Fixture::new(CONFIG);
    for step in ["started", "moved_to_trash", "pruned", "branch_deleted", "recorded"] {
        let branch = format!("remove/{step}");
        let path = fixture.create(&branch);
        fixture.crash(&["remove", path.to_str().unwrap(), "--force", "--delete-branch"], &format!("remove:{step}"));
        let output = fixture.command(&["--json", "recover"], None).output().unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        if step == "recorded" {
            assert!(report.as_array().unwrap().is_empty(), "{report}");
        } else {
            let entry = single(&report);
            assert_eq!((entry["kind"].as_str(), entry["outcome"].as_str()), (Some("remove"), Some("recovered")), "{report}");
        }
        fixture.wait_for_empty_trash();
        fixture.assert_clean(step, Some(&branch), Some(&path));
    }
}

#[test]
fn a_remove_that_was_not_forced_is_abandoned_when_the_workspace_changed_meanwhile() {
    let fixture = Fixture::new(CONFIG);
    let path = fixture.create("keep/me");
    fixture.crash(&["remove", path.to_str().unwrap()], "remove:started");
    fs::write(path.join("notes.txt"), "work in progress\n").unwrap();
    let report = fixture.json(&["recover"]);
    assert_eq!(single(&report)["outcome"], "abandoned");
    assert_eq!(fs::read_to_string(path.join("notes.txt")).unwrap(), "work in progress\n");
    assert_eq!(fixture.json(&["list"]).as_array().unwrap().len(), 1);
    fixture.assert_clean("abandoned", None, None);
    fs::remove_file(path.join("notes.txt")).unwrap();
    fixture.ok(&["remove", path.to_str().unwrap(), "--delete-branch"]);
    fixture.assert_clean("removed", Some("keep/me"), Some(&path));
}

#[test]
fn an_interrupted_template_build_leaves_no_folder_behind() {
    let fixture = Fixture::new(CONFIG);
    for step in ["started", "checked_out", "set_up", "settled"] {
        fixture.crash(&["template", "build", fixture.repo.to_str().unwrap()], &format!("template:{step}"));
        let report = fixture.json(&["recover"]);
        assert_eq!(single(&report)["outcome"], "rolled_back", "{step}: {report}");
        fixture.assert_clean(step, None, None);
        assert_eq!(fixture.template_folders(), 0, "{step}");
    }
    fixture.crash(&["template", "build", fixture.repo.to_str().unwrap()], "template:recorded");
    assert!(fixture.json(&["recover"]).as_array().unwrap().is_empty());
    assert_eq!(fixture.template_folders(), 1);
    fixture.assert_clean("recorded", None, None);

    git(&fixture.repo, &["commit", "-q", "--allow-empty", "-m", "newer"]);
    git(&fixture.repo, &["push", "-q", "origin", "HEAD:main"]);
    git(&fixture.repo, &["fetch", "-q", "origin"]);
    for step in ["cloned", "checked_out", "set_up"] {
        fixture.crash(&["template", "refresh", fixture.repo.to_str().unwrap()], &format!("template:{step}"));
        let report = fixture.json(&["recover"]);
        assert_eq!(single(&report)["outcome"], "rolled_back", "refresh {step}: {report}");
        assert_eq!(fixture.template_folders(), 1, "refresh {step}");
        fixture.assert_clean(step, None, None);
    }
    let refreshed = fixture.json(&["template", "refresh", fixture.repo.to_str().unwrap()]);
    assert_eq!(refreshed["mode"], "incremental", "{refreshed}");
    fixture.assert_clean("refreshed", None, None);
}

#[test]
fn any_command_recovers_before_it_runs() {
    let fixture = Fixture::new(CONFIG);
    fixture.ok(&["template", "build", fixture.repo.to_str().unwrap()]);
    let path = fixture.workspace_path("auto/recover");
    fixture.crash(&["create", fixture.repo.to_str().unwrap(), "auto/recover", "--path", path.to_str().unwrap()], "create:cloned");
    assert!(path.exists());
    let output = fixture.vws(&["list"], None);
    assert!(output.status.success());
    let notice = String::from_utf8_lossy(&output.stderr);
    assert!(notice.contains("recovered an interrupted operation: create") && notice.contains("rolled_back"), "{notice}");
    fixture.assert_clean("list", Some("auto/recover"), Some(&path));
}

#[test]
fn an_operation_that_is_still_running_is_left_alone() {
    let fixture = Fixture::new("[[setup]]\nname = \"slow\"\nrun = \"sleep 3 && mkdir -p out\"\n");
    let mut build = fixture.command(&["template", "build", fixture.repo.to_str().unwrap()], None).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let started = Instant::now();
    while fixture.lock_files().is_empty() && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fixture.lock_files().len(), 1, "the build never started");
    while fixture.running_operations().is_empty() && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fixture.running_operations().len(), 1, "the build never recorded its operation");
    let report = fixture.json(&["recover"]);
    assert!(report.as_array().unwrap().is_empty(), "{report}");
    assert_eq!(fixture.running_operations().len(), 1);
    assert!(build.wait().unwrap().success());
    assert_eq!(fixture.json(&["template", "list"]).as_array().unwrap().len(), 1);
    fixture.assert_clean("finished", None, None);
}
