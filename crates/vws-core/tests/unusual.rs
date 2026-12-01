#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use vws_core::{CreateRequest, Engine, Error, ForkRequest, RemoveOptions, TemplateOptions};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com");
    command
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = git_command(dir, args).output().unwrap();
    assert!(output.status.success(), "git {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim_end().to_string()
}

fn git_input(dir: &Path, args: &[&str], input: &str) -> String {
    let mut child = git_command(dir, args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim_end().to_string()
}

struct Scratch {
    root: PathBuf,
}

impl Scratch {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!("vws-{label}-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self { root: root.canonicalize().unwrap() }
    }

    fn repo(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let repo = self.root.join(name);
        git(&self.root, &["init", "-q", "-b", "main", repo.to_str().unwrap()]);
        for (path, content) in files {
            let target = repo.join(path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, content).unwrap();
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        repo
    }

    fn engine(&self) -> Engine {
        Engine::open(Some(self.root.join("home"))).unwrap()
    }

    fn request(&self, repo: &Path, branch: &str) -> CreateRequest {
        let mut request = CreateRequest::new(repo.to_string_lossy(), branch);
        request.path = Some(self.root.join("ws").join(branch.replace('/', "-")));
        request
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn paths_that_differ_only_by_case_are_refused_on_a_case_insensitive_volume() {
    let scratch = Scratch::new("case");
    if vws_storage::case_sensitive(&scratch.root).unwrap() {
        eprintln!("skipped: {} is on a case-sensitive volume", scratch.root.display());
        return;
    }
    let repo = scratch.repo("app", &[("README.md", "upper\n"), ("src/a.txt", "a\n")]);
    let engine = scratch.engine();
    engine.build_template(repo.to_str().unwrap(), TemplateOptions::default()).unwrap();
    let blob = git_input(&repo, &["hash-object", "-w", "--stdin"], "lower\n");
    let mut listing = git(&repo, &["ls-tree", "HEAD"]);
    listing.push_str(&format!("\n100644 blob {blob}\treadme.md\n"));
    let tree = git_input(&repo, &["mktree"], &listing);
    let commit = git(&repo, &["commit-tree", &tree, "-p", "HEAD", "-m", "colliding paths"]);

    let mut request = scratch.request(&repo, "feature/collide");
    request.from = Some(commit.clone());
    let refused = engine.create_workspace(request);
    assert!(matches!(&refused, Err(Error::Unsupported(message)) if message.contains("README.md and readme.md")), "{refused:?}");
    assert!(!scratch.root.join("ws/feature-collide").exists());
    assert_eq!(git(&repo, &["branch", "--list", "feature/collide"]), "");

    git(&repo, &["update-ref", "refs/heads/main", &commit]);
    let build = engine.build_template(repo.to_str().unwrap(), TemplateOptions::default());
    assert!(matches!(&build, Err(Error::Unsupported(message)) if message.contains("differ only by case")), "{build:?}");
}

#[test]
fn lfs_files_are_smudged_once_in_the_template_and_cloned_into_workspaces() {
    let scratch = Scratch::new("lfs");
    if !git_command(&scratch.root, &["lfs", "version"]).output().is_ok_and(|output| output.status.success()) {
        eprintln!("skipped: git-lfs is not installed");
        return;
    }
    let repo = scratch.root.join("app");
    git(&scratch.root, &["init", "-q", "-b", "main", repo.to_str().unwrap()]);
    git(&repo, &["lfs", "install", "--local"]);
    git(&repo, &["lfs", "track", "*.bin"]);
    let content = "large binary content\n".repeat(1000);
    fs::write(repo.join("data.bin"), &content).unwrap();
    fs::write(repo.join("README.md"), "lfs\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "lfs"]);
    assert!(git(&repo, &["cat-file", "-p", "HEAD:data.bin"]).starts_with("version https://git-lfs.github.com/spec/v1"));

    let engine = scratch.engine();
    let template = engine.build_template(repo.to_str().unwrap(), TemplateOptions::default()).unwrap().template;
    assert_eq!(fs::read_to_string(template.tree.join("data.bin")).unwrap(), content);
    let report = engine.create_workspace(scratch.request(&repo, "feature/lfs")).unwrap();
    let path = &report.workspace.path;
    assert_eq!(fs::read_to_string(path.join("data.bin")).unwrap(), content);
    assert_eq!((report.smudged, report.refreshed), (0, 0));
    assert_eq!(vws_storage::private_size(&path.join("data.bin")).unwrap(), 0);
    assert_eq!(git(path, &["status", "--porcelain"]), "");
}

#[test]
fn submodules_stay_empty_by_default_and_are_initialized_on_request() {
    let scratch = Scratch::new("submodules");
    let library = scratch.repo("lib", &[("lib.txt", "library\n")]);
    let repo = scratch.repo("app", &[("README.md", "app\n")]);
    git(&repo, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", library.to_str().unwrap(), "vendor/lib"]);
    git(&repo, &["commit", "-q", "-m", "add submodule"]);

    let engine = scratch.engine();
    let template = engine.build_template(repo.to_str().unwrap(), TemplateOptions::default()).unwrap().template;
    assert!(template.tree.join("vendor/lib").is_dir());
    assert_eq!(fs::read_dir(template.tree.join("vendor/lib")).unwrap().count(), 0);

    let plain = engine.create_workspace(scratch.request(&repo, "feature/plain")).unwrap();
    let path = &plain.workspace.path;
    assert!(!plain.submodules_initialized);
    assert_eq!(fs::read_dir(path.join("vendor/lib")).unwrap().count(), 0);
    assert_eq!(git(path, &["status", "--porcelain"]), "");
    assert!(git(path, &["submodule", "status"]).starts_with('-'), "{}", git(path, &["submodule", "status"]));

    let mut request = scratch.request(&repo, "feature/with-submodules");
    request.submodules = true;
    let mut environment: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    environment.extend([("GIT_CONFIG_COUNT", "1"), ("GIT_CONFIG_KEY_0", "protocol.file.allow"), ("GIT_CONFIG_VALUE_0", "always")].map(|(k, v)| (k.to_string(), v.to_string())));
    let initialized = vws_core::with_environment(environment, || engine.create_workspace(request)).unwrap();
    let path = &initialized.workspace.path;
    assert!(initialized.submodules_initialized);
    assert_eq!(fs::read_to_string(path.join("vendor/lib/lib.txt")).unwrap(), "library\n");
    assert_eq!(git(path, &["status", "--porcelain"]), "");
    assert!(git(path, &["submodule", "status"]).starts_with(' '), "{}", git(path, &["submodule", "status"]));

    let forked = engine.fork_workspace("feature/plain", ForkRequest { branch: "feature/plain-fork".into(), path: Some(scratch.root.join("ws/plain-fork")), name: None }).unwrap();
    assert_eq!(git(&forked.workspace.path, &["status", "--porcelain"]), "");
    assert!(forked.submodules.is_empty());

    let module = path.join("vendor/lib");
    fs::write(module.join("lib.txt"), "changed in the submodule\n").unwrap();
    fs::write(module.join("draft.txt"), "untracked in the submodule\n").unwrap();
    let fork = engine.fork_workspace("feature/with-submodules", ForkRequest { branch: "feature/fork".into(), path: Some(scratch.root.join("ws/fork")), name: None }).unwrap();
    assert_eq!(fork.submodules, ["vendor/lib"]);
    let copy = fork.workspace.path.join("vendor/lib");
    assert_eq!(fs::read_to_string(copy.join("lib.txt")).unwrap(), "changed in the submodule\n");
    assert_eq!(git(&copy, &["status", "--porcelain"]), git(&module, &["status", "--porcelain"]));
    assert_eq!(git(&copy, &["rev-parse", "HEAD"]), git(&module, &["rev-parse", "HEAD"]));
    assert_eq!(git(&copy, &["remote", "get-url", "origin"]), library.to_str().unwrap());
    let fork_admin = PathBuf::from(git(&fork.workspace.path, &["rev-parse", "--path-format=absolute", "--git-dir"]));
    assert!(PathBuf::from(git(&copy, &["rev-parse", "--absolute-git-dir"])).starts_with(&fork_admin));
    assert_eq!(git(&fork.workspace.path, &["submodule", "status"]), git(path, &["submodule", "status"]));

    git(&copy, &["add", "-A"]);
    git(&copy, &["commit", "-q", "-m", "work in the forked submodule"]);
    assert_ne!(git(&copy, &["rev-parse", "HEAD"]), git(&module, &["rev-parse", "HEAD"]));
    assert!(git(&module, &["status", "--porcelain"]).contains("lib.txt"));

    let admin = PathBuf::from(git(path, &["rev-parse", "--path-format=absolute", "--git-dir"]));
    assert!(admin.join("modules").is_dir());
    engine.remove_workspace("feature/with-submodules", RemoveOptions { force: true, delete_branch: true }).unwrap();
    assert!(!path.exists() && !admin.exists());
    assert_eq!(git(&copy, &["log", "-1", "--format=%s"]), "work in the forked submodule");
    assert_eq!(git(&copy, &["status", "--porcelain"]), "");
}
