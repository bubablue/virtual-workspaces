#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use vws_core::service::Client;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn isolated(command: &mut Command) -> &mut Command {
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env_remove("VWS_HOME")
        .env_remove("VWS_TEST_TOKEN")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = isolated(&mut Command::new("git")).args(args).current_dir(dir).output().unwrap();
    assert!(output.status.success(), "git {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim_end().to_string()
}

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    daemon: Option<Child>,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("vws-d-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        Self { home: root.join("home"), root, daemon: None }
    }

    fn repo(&self, name: &str, config: &str) -> PathBuf {
        let origin = self.root.join(format!("{name}.git"));
        let repo = self.root.join(name);
        git(&self.root, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
        git(&self.root, &["clone", "-q", origin.to_str().unwrap(), repo.to_str().unwrap()]);
        fs::write(repo.join(".gitignore"), "out/\n").unwrap();
        fs::write(repo.join(".vws.toml"), config).unwrap();
        fs::write(repo.join("README.md"), format!("{name}\n")).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        git(&repo, &["push", "-q", "origin", "HEAD:main"]);
        git(&repo, &["remote", "set-head", "origin", "main"]);
        repo
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vws"));
        isolated(&mut command).arg("--home").arg(&self.home).args(args).stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let output = self.run(&all);
        assert!(output.status.success(), "vws {args:?}: {}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn socket(&self) -> PathBuf {
        self.home.join("vws.sock")
    }

    fn start_daemon(&mut self) {
        self.start_daemon_with(&[]);
    }

    fn start_daemon_with(&mut self, options: &[&str]) {
        fs::create_dir_all(&self.home).unwrap();
        let mut args = vec!["daemon"];
        args.extend_from_slice(options);
        let child = self.command(&args).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
        self.daemon = Some(child);
        let started = Instant::now();
        while Client::connect(&self.socket()).is_err() {
            assert!(started.elapsed() < Duration::from_secs(20), "the daemon never started listening");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop_daemon(&mut self) -> String {
        let output = self.run(&["daemon", "--stop"]);
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let mut child = self.daemon.take().unwrap();
        assert!(child.wait().unwrap().success());
        let mut log = String::new();
        child.stderr.take().unwrap().read_to_string(&mut log).unwrap();
        assert!(!self.socket().exists(), "the socket is left behind");
        log
    }

    fn client(&self) -> Client {
        Client::connect(&self.socket()).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

const QUICK: &str = "[[setup]]\nname = \"out\"\nrun = \"mkdir -p out && echo made > out/file\"\ninputs = []\n";
const SLOW: &str = "[[setup]]\nname = \"slow\"\nrun = \"sleep 2 && mkdir -p out\"\ninputs = []\nrerun = \"always\"\n";

#[test]
fn the_cli_goes_through_a_running_daemon_and_runs_alone_without_one() {
    let mut fixture = Fixture::new();
    let repo = fixture.repo("app", QUICK);
    fixture.start_daemon();
    let a = fixture.root.join("ws-a");
    let created = fixture.json(&["create", repo.to_str().unwrap(), "feature/a", "--path", a.to_str().unwrap()]);
    assert_eq!(created["setup"][0]["status"], "reused");
    assert_eq!(created["template_built"], true);
    assert_eq!(fixture.json(&["list"]).as_array().unwrap().len(), 1);
    let log = fixture.stop_daemon();
    assert!(log.contains("vws daemon: create ok") && log.contains("vws daemon: list ok"), "{log}");

    let b = fixture.root.join("ws-b");
    let alone = fixture.json(&["create", repo.to_str().unwrap(), "feature/b", "--path", b.to_str().unwrap()]);
    assert_eq!(alone["template_built"], false);
    fs::write(fixture.socket(), "not a socket").unwrap();
    assert_eq!(fixture.json(&["list"]).as_array().unwrap().len(), 2);
    fs::remove_file(fixture.socket()).unwrap();

    fixture.start_daemon();
    let second = fixture.command(&["daemon"]).stderr(Stdio::piped()).output().unwrap();
    assert!(!second.status.success() && String::from_utf8_lossy(&second.stderr).contains("already listening"), "{}", String::from_utf8_lossy(&second.stderr));
    let removed = fixture.json(&["remove", "feature/a", "--force"]);
    assert_eq!(removed["workspace"]["branch"], "feature/a");
    assert!(fixture.stop_daemon().contains("vws daemon: remove ok"));
}

#[test]
fn a_request_streams_phase_events_and_then_its_result() {
    let mut fixture = Fixture::new();
    let repo = fixture.repo("app", QUICK);
    fixture.start_daemon();
    let mut client = fixture.client();
    let mut phases = Vec::new();
    let path = fixture.root.join("ws-events");
    let params = json!({ "repo": repo, "branch": "feature/events", "path": path });
    let result = client.call("create", params, None, |phase| phases.push(phase.name.clone())).unwrap();
    assert_eq!(result["workspace"]["branch"], "feature/events");
    for expected in ["checkout", "setup", "settle", "worktree", "clone", "index", "verify"] {
        assert!(phases.iter().any(|name| name == expected), "{expected} missing from {phases:?}");
    }
    let error = client.call("inspect", json!({ "workspace": "no-such-workspace" }), None, |_| {}).unwrap_err();
    assert_eq!(error.exit_code(), 3, "{error}");
    let unknown = client.call("explode", Value::Null, None, |_| {}).unwrap_err();
    assert_eq!(unknown.exit_code(), 2, "{unknown}");
    fixture.stop_daemon();
}

fn timed_create(socket: &Path, repo: &Path, branch: &str, path: PathBuf) -> (Instant, Instant) {
    let mut client = Client::connect(socket).unwrap();
    let started = Instant::now();
    let result = client.call("create", json!({ "repo": repo, "branch": branch, "path": path }), None, |_| {});
    assert!(result.is_ok(), "{branch}: {result:?}");
    (started, Instant::now())
}

#[test]
fn one_repository_runs_one_request_at_a_time_and_different_repositories_run_in_parallel() {
    let mut fixture = Fixture::new();
    let first = fixture.repo("first", SLOW);
    let second = fixture.repo("second", SLOW);
    fixture.start_daemon();
    fixture.json(&["template", "build", first.to_str().unwrap()]);
    fixture.json(&["template", "build", second.to_str().unwrap()]);
    let socket = fixture.socket();
    let root = fixture.root.clone();

    let same: Vec<(Instant, Instant)> = std::thread::scope(|scope| {
        let a = scope.spawn(|| timed_create(&socket, &first, "same/a", root.join("same-a")));
        let b = scope.spawn(|| timed_create(&socket, &first, "same/b", root.join("same-b")));
        vec![a.join().unwrap(), b.join().unwrap()]
    });
    let (earlier, later) = if same[0].1 <= same[1].1 { (same[0], same[1]) } else { (same[1], same[0]) };
    assert!(later.1.duration_since(earlier.1) >= Duration::from_millis(1800), "the second create on one repository overlapped the first");

    let different: Vec<(Instant, Instant)> = std::thread::scope(|scope| {
        let a = scope.spawn(|| timed_create(&socket, &first, "different/a", root.join("different-a")));
        let b = scope.spawn(|| timed_create(&socket, &second, "different/b", root.join("different-b")));
        vec![a.join().unwrap(), b.join().unwrap()]
    });
    let start = different.iter().map(|span| span.0).min().unwrap();
    let end = different.iter().map(|span| span.1).max().unwrap();
    assert!(end.duration_since(start) < Duration::from_millis(3500), "creates on two repositories did not overlap: {:?}", end.duration_since(start));
    fixture.stop_daemon();
}

#[test]
fn setup_steps_run_with_the_callers_environment_and_cached_fingerprints() {
    let mut fixture = Fixture::new();
    let counter = fixture.root.join("tool-runs");
    let tool = fixture.root.join("tool");
    fs::write(&tool, format!("#!/bin/sh\necho run >> '{}'\necho tool 1.0\n", counter.display())).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    let config = format!(
        "[[setup]]\nname = \"token\"\nrun = \"mkdir -p out && echo \\\"$VWS_TEST_TOKEN\\\" > out/token\"\ninputs = []\nrerun = \"always\"\n\n[[setup]]\nname = \"probe\"\nrun = \"mkdir -p out\"\ninputs = []\nfingerprint = [\"{} --version\"]\n",
        tool.display()
    );
    let repo = fixture.repo("app", &config);
    fixture.start_daemon();
    let mut runs = Vec::new();
    for (number, token) in ["first-secret", "second-secret"].iter().enumerate() {
        let path = fixture.root.join(format!("ws-{number}"));
        let output = fixture
            .command(&["--json", "create", repo.to_str().unwrap(), &format!("feature/{number}"), "--path", path.to_str().unwrap()])
            .env("VWS_TEST_TOKEN", token)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(fs::read_to_string(path.join("out/token")).unwrap(), format!("{token}\n"));
        runs.push(fs::read_to_string(&counter).unwrap().lines().count());
    }
    assert_eq!(runs, [1, 1], "the daemon ran the fingerprint command again instead of using its cache");
    assert!(fixture.stop_daemon().contains("vws daemon: create ok"));

    let path = fixture.root.join("ws-local");
    let output = fixture.command(&["create", repo.to_str().unwrap(), "feature/local", "--path", path.to_str().unwrap()]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(fs::read_to_string(&counter).unwrap().lines().count(), 2);
}

#[test]
fn the_daemon_deletes_removed_workspaces_and_trash_left_from_before() {
    let mut fixture = Fixture::new();
    let repo = fixture.repo("app", QUICK);
    let trash = fixture.home.join("trash.noindex");
    fs::create_dir_all(trash.join("leftover/nested")).unwrap();
    fs::write(trash.join("leftover/nested/file"), "x\n").unwrap();
    fixture.start_daemon();
    let path = fixture.root.join("ws");
    fixture.json(&["create", repo.to_str().unwrap(), "feature/x", "--path", path.to_str().unwrap()]);
    fixture.json(&["remove", "feature/x", "--force"]);
    assert!(!path.exists());
    let started = Instant::now();
    while fs::read_dir(&trash).unwrap().count() > 0 {
        assert!(started.elapsed() < Duration::from_secs(20), "the trash is not emptied");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(300));
    let log = fixture.stop_daemon();
    assert_eq!(log.matches("vws daemon: deleted").count(), 2, "{log}");
    assert!(log.contains("leftover"), "{log}");
}

fn loose_objects(repo: &Path) -> u64 {
    git(repo, &["count-objects", "-v"]).lines().find_map(|line| line.strip_prefix("count: ")).unwrap().parse().unwrap()
}

#[test]
fn the_daemon_runs_maintenance_once_on_an_idle_managed_repository() {
    let mut fixture = Fixture::new();
    let repo = fixture.repo("app", QUICK);
    fixture.json(&["repo", "add", repo.to_str().unwrap(), "--manage-maintenance"]);
    assert!(loose_objects(&repo) > 0);
    fixture.start_daemon_with(&["--idle-maintenance-after", "2"]);
    let busy = Instant::now();
    let mut previous = loose_objects(&repo);
    while busy.elapsed() < Duration::from_secs(5) {
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "agent activity"]);
        let now = loose_objects(&repo);
        assert!(now > previous, "maintenance ran while the repository was busy");
        previous = now;
        std::thread::sleep(Duration::from_millis(300));
    }
    let started = Instant::now();
    while loose_objects(&repo) > 0 {
        assert!(started.elapsed() < Duration::from_secs(30), "maintenance never ran");
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_secs(3));
    let log = fixture.stop_daemon();
    assert_eq!(log.matches("vws daemon: idle maintenance app ran").count(), 1, "{log}");
}
