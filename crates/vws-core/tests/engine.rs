#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;
use std::sync::atomic::{AtomicU32, Ordering};

use vws_core::{
    BuildMode, CacheStatus, ConfigSource, CreateReport, CreateRequest, Engine, Error, FixupKind, RemoveOptions, StepReason, StepStatus, TemplateOptions, TemplateStepStatus,
};

static SETUP: Once = Once::new();
static COUNTER: AtomicU32 = AtomicU32::new(0);

const ALPHA: &str = r#"set -e
root="$(pwd -P)"
mkdir -p .alpha/bin .alpha/pkg dist
cp alpha.lock .alpha/pkg/version
ln -sfn ../pkg/version .alpha/bin/version
ln -sfn "$root/.alpha/pkg" .alpha/abs-pkg
printf '#!/bin/sh\nexport ALPHA_PATH="%s/.alpha"\n' "$root" > .alpha/bin/shim
chmod +x .alpha/bin/shim
echo "$VWS_PHASE $ALPHA_MODE" >> .alpha/runs
if git rev-parse --git-dir >/dev/null 2>&1; then echo yes > .alpha/git; else echo no > .alpha/git; fi
printf 'blob\000%s' "$root" > .alpha/native.bin
echo built > dist/out.js
"#;

const BETA: &str = r#"set -e
mkdir -p beta-out
cat beta/deps.txt > beta-out/resolved
echo "$VWS_PHASE" >> beta-out/runs
"#;

fn committed_config(alpha_mode: &str, extra: &str) -> String {
    format!(
        "[[setup]]\nname = \"alpha\"\nrun = '''\n{ALPHA}'''\ninputs = [\"alpha.lock\"]\nenv = {{ ALPHA_MODE = \"{alpha_mode}\" }}\n\n[[setup]]\nname = \"beta\"\nrun = '''\n{BETA}'''\ninputs = [\"beta/**\"]\nfingerprint = [\"echo beta-tool-1\"]\n{extra}\n[outputs]\nexclude = [\"dist/\"]\n"
    )
}

fn setup() {
    SETUP.call_once(|| unsafe {
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("GIT_AUTHOR_NAME", "Test");
        std::env::set_var("GIT_AUTHOR_EMAIL", "test@example.com");
        std::env::set_var("GIT_COMMITTER_NAME", "Test");
        std::env::set_var("GIT_COMMITTER_EMAIL", "test@example.com");
    });
}

struct Fixture {
    root: PathBuf,
    origin: PathBuf,
    repo: PathBuf,
    engine: Engine,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git").args(args).current_dir(dir).output().unwrap();
    assert!(output.status.success(), "git {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim_end().to_string()
}

fn steps(report: &CreateReport) -> Vec<(&str, StepStatus, Option<StepReason>)> {
    report.setup.iter().map(|step| (step.name.as_str(), step.status, step.reason)).collect()
}

impl Fixture {
    fn new() -> Self {
        Self::with_config(Some(&committed_config("fast", "")))
    }

    fn with_config(config: Option<&str>) -> Self {
        setup();
        let root = std::env::temp_dir().join(format!("vws-engine-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let origin = root.join("origin.git");
        let repo = root.join("app");
        git(&root, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
        git(&root, &["clone", "-q", origin.to_str().unwrap(), repo.to_str().unwrap()]);
        fs::create_dir_all(repo.join("src/nested")).unwrap();
        fs::create_dir_all(repo.join("beta")).unwrap();
        fs::write(repo.join(".gitignore"), ".alpha/\nbeta-out/\ndist/\n*.log\n.env.local\n.gamma/\n").unwrap();
        fs::write(repo.join("README.md"), "readme\n").unwrap();
        fs::write(repo.join("alpha.lock"), "alpha 1\n").unwrap();
        fs::write(repo.join("beta/deps.txt"), "beta 1\n").unwrap();
        fs::write(repo.join("src/index.txt"), "index 1\n").unwrap();
        fs::write(repo.join("src/nested/file with spaces.txt"), vec![b'x'; 200_000]).unwrap();
        fs::write(repo.join("build.sh"), "#!/bin/sh\necho build\n").unwrap();
        fs::set_permissions(repo.join("build.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("build.sh", repo.join("current")).unwrap();
        for i in 0..50 {
            fs::write(repo.join(format!("src/nested/m{i:02}.txt")), format!("m {i}\n")).unwrap();
        }
        if let Some(config) = config {
            fs::write(repo.join(".vws.toml"), config).unwrap();
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        git(&repo, &["push", "-q", "origin", "HEAD:main"]);
        git(&repo, &["remote", "set-head", "origin", "main"]);
        let engine = Engine::open(Some(root.join("home"))).unwrap();
        Self { root, origin, repo, engine }
    }

    fn repo_arg(&self) -> String {
        self.repo.to_string_lossy().into_owned()
    }

    fn build_template(&self) -> vws_core::TemplateReport {
        self.engine.build_template(&self.repo_arg(), TemplateOptions::default()).unwrap()
    }

    fn set_local_config(&self, text: &str) {
        self.engine.set_repo_config(&self.repo_arg(), text).unwrap();
    }

    fn request(&self, branch: &str) -> CreateRequest {
        let mut request = CreateRequest::new(self.repo_arg(), branch);
        request.path = Some(self.root.join("workspaces").join(branch.replace('/', "-")));
        request
    }

    fn create_from_origin(&self, branch: &str) -> CreateReport {
        let mut request = self.request(branch);
        request.from = Some("origin/main".into());
        self.engine.create_workspace(request).unwrap()
    }

    fn push_change(&self, path: &str, content: &str) {
        let scratch = self.root.join(format!("pusher-{}", COUNTER.fetch_add(1, Ordering::Relaxed)));
        git(&self.root, &["clone", "-q", self.origin.to_str().unwrap(), scratch.to_str().unwrap()]);
        fs::write(scratch.join(path), content).unwrap();
        git(&scratch, &["add", "-A"]);
        git(&scratch, &["commit", "-q", "-m", &format!("change {path}")]);
        git(&scratch, &["push", "-q", "origin", "HEAD:main"]);
        git(&self.repo, &["fetch", "-q", "origin"]);
    }

    fn assert_no_leftovers(&self, branch: &str) {
        let folder = branch.replace('/', "-");
        assert!(!self.root.join("workspaces").join(&folder).exists());
        assert_eq!(git(&self.repo, &["branch", "--list", branch]), "");
        assert!(!git(&self.repo, &["worktree", "list"]).contains(&folder));
        assert!(self.engine.workspaces(None).unwrap().iter().all(|w| w.record.branch.as_deref() != Some(branch)));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn without_config_a_workspace_gets_tracked_files_only() {
    let fixture = Fixture::with_config(None);
    fs::create_dir_all(fixture.repo.join(".alpha")).unwrap();
    fs::write(fixture.repo.join(".alpha/local"), "local\n").unwrap();
    fs::write(fixture.repo.join("debug.log"), "log\n").unwrap();
    fs::write(fixture.repo.join(".env.local"), "SECRET=1\n").unwrap();
    let template = fixture.build_template().template;
    assert_eq!(template.config_source, ConfigSource::None);
    assert!(template.setup.is_empty());
    assert!(template.outputs.is_empty());
    assert!(template.fixups.is_empty());
    assert_eq!(template.entries, 58);
    let report = fixture.engine.create_workspace(fixture.request("feature/plain")).unwrap();
    assert!(report.setup.is_empty() && report.copied.is_empty() && report.missing.is_empty());
    let path = &report.workspace.path;
    assert_eq!(git(path, &["status", "--porcelain", "--ignored", "--untracked-files=all"]), "");
    assert!(!path.join(".alpha").exists());
    assert!(!path.join("debug.log").exists());
    assert!(!path.join(".env.local").exists());
    let view = fixture.engine.repo_config(&fixture.repo_arg()).unwrap();
    assert_eq!((view.source, view.file.as_deref()), (ConfigSource::None, None));
}

#[test]
fn template_keeps_discovered_outputs_and_records_fixups() {
    let fixture = Fixture::new();
    git(&fixture.root, &["init", "-q"]);
    let report = fixture.build_template();
    let template = &report.template;
    let tree = &template.tree;
    assert_eq!(template.config_source, ConfigSource::Committed);
    let ran: Vec<_> = template.setup.iter().map(|s| (s.name.as_str(), s.status)).collect();
    assert_eq!(ran, [("alpha", TemplateStepStatus::Ran), ("beta", TemplateStepStatus::Ran)]);
    assert_eq!(template.outputs, [".alpha/", "beta-out/"]);
    assert_eq!(template.entries, 59);
    assert!(!tree.join("dist").exists());
    assert!(!tree.join(".git").exists());
    assert_eq!(fs::read_to_string(tree.join(".alpha/git")).unwrap(), "no\n");
    assert_eq!(fs::read_to_string(tree.join(".alpha/runs")).unwrap(), "template fast\n");
    assert_eq!(fs::read_to_string(tree.join("beta-out/resolved")).unwrap(), "beta 1\n");
    let kinds: Vec<_> = template.fixups.iter().map(|f| (f.path.to_string_lossy().into_owned(), f.kind)).collect();
    assert!(kinds.contains(&(".alpha/abs-pkg".into(), FixupKind::Symlink)), "{kinds:?}");
    assert!(kinds.contains(&(".alpha/bin/shim".into(), FixupKind::Text)), "{kinds:?}");
    assert!(kinds.iter().all(|(_, kind)| *kind != FixupKind::Binary), "{kinds:?}");
    assert_eq!(template.binary_fixups, 1);
    assert_eq!(report.binary_fixup_examples, [PathBuf::from(".alpha/native.bin")]);
    let worktrees = git(&fixture.repo, &["worktree", "list", "--porcelain"]);
    assert!(!worktrees.contains("templates.noindex"), "{worktrees}");
    let stored = fixture.engine.templates(None).unwrap().pop().unwrap();
    assert_eq!(stored.setup.iter().map(|s| (s.name.as_str(), s.fingerprint.inputs.len())).collect::<Vec<_>>(), [("alpha", 64), ("beta", 64)]);
}

#[test]
fn workspaces_are_clean_independent_and_share_blocks() {
    let fixture = Fixture::new();
    fixture.build_template();
    let a = fixture.engine.create_workspace(fixture.request("feature/a")).unwrap();
    let b = fixture.engine.create_workspace(fixture.request("feature/b")).unwrap();
    for report in [&a, &b] {
        assert_eq!(report.smudged, 0, "{report:?}");
        assert_eq!(report.refreshed, 0, "{report:?}");
        assert_eq!(steps(report), [("alpha", StepStatus::Reused, None), ("beta", StepStatus::Reused, None)]);
        assert_eq!(report.binary_fixups, 1);
        let path = &report.workspace.path;
        assert_eq!(git(path, &["status", "--porcelain", "--untracked-files=all"]), "");
        assert!(Command::new("git").args(["diff-files", "--quiet"]).current_dir(path).status().unwrap().success());
        assert_eq!(fs::read_to_string(path.join(".alpha/pkg/version")).unwrap(), "alpha 1\n");
        assert_eq!(fs::read_to_string(path.join(".alpha/runs")).unwrap(), "template fast\n");
        assert!(!path.join("dist").exists());
        assert_eq!(fs::read_link(path.join("current")).unwrap(), PathBuf::from("build.sh"));
        assert_eq!(fs::symlink_metadata(path.join("build.sh")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read_link(path.join(".alpha/abs-pkg")).unwrap(), path.join(".alpha/pkg"));
        let shim = fs::read_to_string(path.join(".alpha/bin/shim")).unwrap();
        assert!(shim.contains(&format!("{}/.alpha", path.display())), "{shim}");
        assert_eq!(vws_storage::private_size(&path.join("src/nested/file with spaces.txt")).unwrap(), 0);
    }
    let pa = &a.workspace.path;
    let pb = &b.workspace.path;
    assert_eq!(git(pa, &["branch", "--show-current"]), "feature/a");
    assert_eq!(git(pb, &["branch", "--show-current"]), "feature/b");
    assert_eq!(git(pa, &["rev-parse", "--path-format=absolute", "--git-common-dir"]), git(pb, &["rev-parse", "--path-format=absolute", "--git-common-dir"]));
    assert_ne!(git(pa, &["rev-parse", "--path-format=absolute", "--git-path", "index"]), git(pb, &["rev-parse", "--path-format=absolute", "--git-path", "index"]));

    fs::write(pa.join("README.md"), "changed in a\n").unwrap();
    git(pa, &["add", "README.md"]);
    assert_eq!(fs::read_to_string(pb.join("README.md")).unwrap(), "readme\n");
    assert_eq!(git(pb, &["status", "--porcelain"]), "");
    assert_eq!(git(pa, &["status", "--porcelain"]), "M  README.md");
    let template = fixture.engine.templates(None).unwrap().pop().unwrap();
    assert_eq!(fs::read_to_string(template.tree.join("README.md")).unwrap(), "readme\n");
    let listed = fixture.engine.workspaces(None).unwrap();
    assert_eq!(listed[0].record.setup.iter().map(|s| (s.name.as_str(), s.status)).collect::<Vec<_>>(), [("alpha", StepStatus::Reused), ("beta", StepStatus::Reused)]);
}

#[test]
fn a_split_index_setting_never_reaches_the_indexes_vws_reads() {
    let fixture = Fixture::new();
    git(&fixture.repo, &["config", "core.splitIndex", "true"]);
    git(&fixture.repo, &["config", "splitIndex.maxPercentChange", "0"]);
    fixture.build_template();
    let report = fixture.engine.create_workspace(fixture.request("feature/split")).unwrap();
    assert_eq!(report.smudged, 0);
    let common = PathBuf::from(git(&fixture.repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"]));
    let shared: Vec<_> = fs::read_dir(&common).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().starts_with("sharedindex.")).collect();
    assert!(shared.is_empty(), "{shared:?}");
    assert_eq!(git(&report.workspace.path, &["status", "--porcelain"]), "");
}

#[test]
fn workspace_matches_a_plain_git_worktree() {
    let fixture = Fixture::new();
    fixture.build_template();
    let report = fixture.engine.create_workspace(fixture.request("feature/compare")).unwrap();
    let plain = fixture.root.join("plain");
    git(&fixture.repo, &["worktree", "add", "-q", "--detach", plain.to_str().unwrap(), "origin/main"]);
    let ours = &report.workspace.path;
    assert_eq!(git(ours, &["ls-files", "--stage"]), git(&plain, &["ls-files", "--stage"]));
    for line in git(&plain, &["ls-files", "-z"]).split('\0').filter(|l| !l.is_empty()) {
        let a = fs::symlink_metadata(plain.join(line)).unwrap();
        let b = fs::symlink_metadata(ours.join(line)).unwrap();
        assert_eq!(a.permissions().mode(), b.permissions().mode(), "{line}");
        if a.file_type().is_symlink() {
            assert_eq!(fs::read_link(plain.join(line)).unwrap(), fs::read_link(ours.join(line)).unwrap());
        } else {
            assert_eq!(fs::read(plain.join(line)).unwrap(), fs::read(ours.join(line)).unwrap(), "{line}");
        }
    }
}

#[test]
fn only_the_step_whose_inputs_changed_reruns() {
    let fixture = Fixture::new();
    let template = fixture.build_template().template;
    fixture.push_change("src/index.txt", "index 2\n");
    let unrelated = fixture.create_from_origin("feature/unrelated");
    assert_ne!(unrelated.workspace.commit, template.commit);
    assert_eq!(fs::read_to_string(unrelated.workspace.path.join("src/index.txt")).unwrap(), "index 2\n");
    assert_eq!(steps(&unrelated), [("alpha", StepStatus::Reused, None), ("beta", StepStatus::Reused, None)]);
    assert_eq!(git(&unrelated.workspace.path, &["status", "--porcelain"]), "");
    assert_eq!(vws_storage::private_size(&unrelated.workspace.path.join("src/nested/file with spaces.txt")).unwrap(), 0);

    fixture.push_change("beta/deps.txt", "beta 2\n");
    let report = fixture.create_from_origin("feature/beta");
    assert_eq!(steps(&report), [("alpha", StepStatus::Reused, None), ("beta", StepStatus::Rerun, Some(StepReason::Inputs))]);
    let path = &report.workspace.path;
    assert_eq!(fs::read_to_string(path.join("beta-out/resolved")).unwrap(), "beta 2\n");
    assert_eq!(fs::read_to_string(path.join("beta-out/runs")).unwrap(), "template\nworkspace\n");
    assert_eq!(fs::read_to_string(path.join(".alpha/runs")).unwrap(), "template fast\n");
    assert_eq!(git(path, &["status", "--porcelain", "--untracked-files=all"]), "");
    assert_eq!(fs::read_to_string(template.tree.join("beta-out/resolved")).unwrap(), "beta 1\n");

    let mut stale = fixture.request("feature/beta-stale");
    stale.from = Some("origin/main".into());
    stale.setup = false;
    let report = fixture.engine.create_workspace(stale).unwrap();
    assert_eq!(steps(&report), [("alpha", StepStatus::Reused, None), ("beta", StepStatus::Stale, Some(StepReason::Inputs))]);
    assert_eq!(fs::read_to_string(report.workspace.path.join("beta-out/resolved")).unwrap(), "beta 1\n");
}

#[test]
fn config_changes_on_a_branch_rerun_changed_and_new_steps() {
    let fixture = Fixture::new();
    fixture.build_template();
    let gamma = "\n[[setup]]\nname = \"gamma\"\nrun = \"mkdir -p .gamma && echo \\\"$VWS_STEP\\\" > .gamma/step\"\ninputs = []\n";
    fixture.push_change(".vws.toml", &committed_config("slow", gamma));
    let report = fixture.create_from_origin("feature/config");
    assert_eq!(
        steps(&report),
        [("alpha", StepStatus::Rerun, Some(StepReason::Definition)), ("beta", StepStatus::Reused, None), ("gamma", StepStatus::Rerun, Some(StepReason::New))]
    );
    let path = &report.workspace.path;
    assert_eq!(fs::read_to_string(path.join(".alpha/runs")).unwrap(), "template fast\nworkspace slow\n");
    assert_eq!(fs::read_to_string(path.join(".alpha/git")).unwrap(), "yes\n");
    assert_eq!(fs::read_to_string(path.join(".gamma/step")).unwrap(), "gamma\n");
    assert_eq!(git(path, &["status", "--porcelain", "--untracked-files=all"]), "");
}

#[test]
fn local_override_wins_over_the_committed_config() {
    let fixture = Fixture::new();
    let committed = fixture.engine.repo_config(&fixture.repo_arg()).unwrap();
    assert_eq!((committed.source, committed.file.as_deref(), committed.config.setup.len()), (ConfigSource::Committed, Some(".vws.toml"), 2));
    assert!(committed.commit.is_some());

    fixture.set_local_config("[[setup]]\nname = \"gamma\"\nrun = \"mkdir -p .gamma && echo \\\"$VWS_PHASE\\\" > .gamma/made\"\ninputs = []\n");
    let local = fixture.engine.repo_config(&fixture.repo_arg()).unwrap();
    assert_eq!((local.source, local.commit.as_deref(), local.file.as_deref()), (ConfigSource::Local, None, None));
    let template = fixture.build_template().template;
    assert_eq!(template.config_source, ConfigSource::Local);
    assert_eq!(template.setup.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["gamma"]);
    assert_eq!(template.outputs, [".gamma/"]);
    assert!(!template.tree.join(".alpha").exists());
    let report = fixture.engine.create_workspace(fixture.request("feature/local")).unwrap();
    assert_eq!(steps(&report), [("gamma", StepStatus::Reused, None)]);
    assert_eq!(fs::read_to_string(report.workspace.path.join(".gamma/made")).unwrap(), "template\n");
    assert!(!report.workspace.path.join(".alpha").exists());

    assert!(matches!(fixture.engine.set_repo_config(&fixture.repo_arg(), "bogus = 1\n"), Err(Error::Invalid(_))));
    assert_eq!(fixture.engine.repo_config(&fixture.repo_arg()).unwrap().source, ConfigSource::Local);
    let cleared = fixture.engine.clear_repo_config(&fixture.repo_arg()).unwrap();
    assert_eq!(cleared.source, ConfigSource::Committed);
    assert_eq!(fixture.build_template().template.config_source, ConfigSource::Committed);
}

#[test]
fn changed_tools_follow_each_steps_on_change() {
    let fixture = Fixture::new();
    let tool = fixture.root.join("tool-version");
    fs::write(&tool, "1\n").unwrap();
    let fingerprint = format!("fingerprint = [\"cat '{}'\"]\ninputs = []\n", tool.display());
    fixture.set_local_config(&format!(
        "[[setup]]\nname = \"keep\"\nrun = \"mkdir -p .gamma && echo kept > .gamma/keep\"\non_change = \"stale\"\n{fingerprint}\n[[setup]]\nname = \"redo\"\nrun = \"mkdir -p .gamma && echo \\\"$VWS_PHASE\\\" >> .gamma/redo\"\n{fingerprint}"
    ));
    fixture.build_template();
    let same = fixture.engine.create_workspace(fixture.request("feature/same-tools")).unwrap();
    assert_eq!(steps(&same), [("keep", StepStatus::Reused, None), ("redo", StepStatus::Reused, None)]);

    fs::write(&tool, "2\n").unwrap();
    let report = fixture.engine.create_workspace(fixture.request("feature/new-tools")).unwrap();
    assert_eq!(steps(&report), [("keep", StepStatus::Stale, Some(StepReason::Tools)), ("redo", StepStatus::Rerun, Some(StepReason::Tools))]);
    assert_eq!(fs::read_to_string(report.workspace.path.join(".gamma/redo")).unwrap(), "template\nworkspace\n");

    fixture.set_local_config(&format!("[[setup]]\nname = \"strict\"\nrun = \"mkdir -p .gamma\"\non_change = \"fail\"\n{fingerprint}"));
    fixture.build_template();
    fs::write(&tool, "3\n").unwrap();
    let refused = fixture.engine.create_workspace(fixture.request("feature/strict"));
    assert!(matches!(&refused, Err(Error::Setup(message)) if message.contains("strict") && message.contains("tools")), "{refused:?}");
    fixture.assert_no_leftovers("feature/strict");
}

#[test]
fn a_config_lock_held_while_the_branch_is_created_only_delays_the_create() {
    let fixture = Fixture::new();
    fixture.build_template();
    let lock = fixture.repo.join(".git/config.lock");
    let branch_ref = fixture.repo.join(".git/refs/heads/feature/locked");
    fs::write(&lock, "held by another git process\n").unwrap();
    let report = std::thread::scope(|scope| {
        let releaser = scope.spawn(|| {
            let started = std::time::Instant::now();
            while !branch_ref.exists() && started.elapsed() < std::time::Duration::from_secs(30) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            fs::remove_file(&lock).unwrap();
            branch_ref.exists()
        });
        let report = fixture.create_from_origin("feature/locked");
        assert!(releaser.join().unwrap(), "the branch was never created while the lock was held");
        report
    });
    let path = &report.workspace.path;
    assert_eq!(git(path, &["branch", "--show-current"]), "feature/locked");
    assert_eq!(git(path, &["rev-parse", "--abbrev-ref", "@{upstream}"]), "origin/main");
    assert_eq!(git(path, &["status", "--porcelain"]), "");
}

fn gc_auto(repo: &Path) -> Option<String> {
    let output = Command::new("git").args(["config", "--local", "--get", "gc.auto"]).current_dir(repo).output().unwrap();
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[test]
fn managed_maintenance_sets_gc_auto_and_removal_restores_it() {
    let fixture = Fixture::new();
    let repo = fixture.engine.manage_maintenance(&fixture.repo_arg()).unwrap();
    assert!(repo.manages_maintenance);
    assert_eq!((repo.gc_auto_before.as_deref(), gc_auto(&fixture.repo).as_deref()), (None, Some("0")));
    let ran = fixture.engine.maintenance(None).unwrap();
    assert_eq!(ran.iter().map(|r| r.outcome.as_str()).collect::<Vec<_>>(), ["ran"], "{ran:?}");

    let workspace = fixture.engine.create_workspace(fixture.request("feature/kept")).unwrap().workspace;
    assert!(matches!(fixture.engine.remove_repo(&fixture.repo_arg()), Err(Error::Conflict(_))));
    fixture.engine.remove_workspace(&workspace.id, RemoveOptions { force: true, delete_branch: true }).unwrap();
    let removal = fixture.engine.remove_repo(&fixture.repo_arg()).unwrap();
    assert_eq!((removal.templates_removed, removal.gc_auto_restored), (1, true));
    assert_eq!(gc_auto(&fixture.repo), None);
    assert!(fixture.engine.repos().unwrap().is_empty());
    assert!(!fixture.root.join("home/templates.noindex").join(&repo.id).exists());

    git(&fixture.repo, &["config", "--local", "gc.auto", "7"]);
    fixture.engine.manage_maintenance(&fixture.repo_arg()).unwrap();
    assert_eq!(gc_auto(&fixture.repo).as_deref(), Some("0"));
    fixture.engine.remove_repo(&fixture.repo_arg()).unwrap();
    assert_eq!(gc_auto(&fixture.repo).as_deref(), Some("7"));
}

#[test]
fn maintenance_waits_while_an_operation_is_in_flight() {
    let fixture = Fixture::new();
    fixture.engine.manage_maintenance(&fixture.repo_arg()).unwrap();
    fixture.set_local_config("[[setup]]\nname = \"slow\"\nrun = \"sleep 2\"\n");
    std::thread::scope(|scope| {
        let build = scope.spawn(|| fixture.build_template());
        let started = std::time::Instant::now();
        while fixture.engine.operations(5).unwrap().iter().all(|o| o.status != "running") && started.elapsed() < std::time::Duration::from_secs(20) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let busy = fixture.engine.maintenance(Some(&fixture.repo_arg())).unwrap();
        assert_eq!(busy[0].outcome, "busy", "{busy:?}");
        build.join().unwrap();
    });
    assert_eq!(fixture.engine.maintenance(None).unwrap()[0].outcome, "ran");
}

#[test]
fn a_template_whose_commit_was_pruned_is_rebuilt() {
    let fixture = Fixture::new();
    let old = fixture.build_template().template;
    git(&fixture.repo, &["checkout", "-q", "--orphan", "fresh"]);
    git(&fixture.repo, &["commit", "-q", "-m", "rewritten history"]);
    git(&fixture.repo, &["push", "-q", "-f", "origin", "fresh:main"]);
    git(&fixture.repo, &["fetch", "-q", "origin"]);
    git(&fixture.repo, &["branch", "-q", "-D", "main"]);
    git(&fixture.repo, &["reflog", "expire", "--expire=now", "--all"]);
    git(&fixture.repo, &["gc", "-q", "--prune=now"]);
    assert!(!Command::new("git").args(["cat-file", "-e", &old.commit]).current_dir(&fixture.repo).status().unwrap().success());
    let report = fixture.engine.create_workspace(fixture.request("feature/after-rewrite")).unwrap();
    assert!(report.template_built);
    assert_eq!(report.workspace.commit, git(&fixture.repo, &["rev-parse", "origin/main"]));
    assert_eq!(git(&report.workspace.path, &["status", "--porcelain"]), "");
}

const REFRESHABLE: &str = r#"[[setup]]
name = "gamma"
run = '''
set -e
root="$(pwd -P)"
mkdir -p .gamma
cp alpha.lock .gamma/version
ln -sfn "$root/.gamma/version" .gamma/abs-link
echo "ROOT=$root" > .gamma/env.txt
echo "$VWS_PHASE" >> .gamma/runs
'''
inputs = ["alpha.lock"]

[[setup]]
name = "delta"
run = '''
set -e
mkdir -p beta-out
cat beta/deps.txt > beta-out/resolved
echo "$VWS_PHASE" >> beta-out/runs
'''
inputs = ["beta/**"]
"#;

fn template_steps(report: &vws_core::TemplateReport) -> Vec<(&str, TemplateStepStatus)> {
    report.template.setup.iter().map(|step| (step.name.as_str(), step.status)).collect()
}

#[test]
fn refresh_updates_a_clone_of_the_template_and_reruns_only_changed_steps() {
    let fixture = Fixture::new();
    fixture.set_local_config(REFRESHABLE);
    let first = fixture.build_template();
    let unchanged = fixture.engine.refresh_template(&fixture.repo_arg(), TemplateOptions::default()).unwrap();
    assert_eq!((unchanged.mode, unchanged.template.id.as_str()), (BuildMode::Current, first.template.id.as_str()));

    fixture.push_change("src/index.txt", "index 2\n");
    let refreshed = fixture.engine.refresh_template(&fixture.repo_arg(), TemplateOptions::default()).unwrap();
    assert_eq!((refreshed.mode, refreshed.previous.as_deref()), (BuildMode::Incremental, Some(first.template.id.as_str())), "{:?}", refreshed.reason);
    assert_eq!(template_steps(&refreshed), [("gamma", TemplateStepStatus::Reused), ("delta", TemplateStepStatus::Reused)]);
    let tree = &refreshed.template.tree;
    assert_eq!(fs::read_to_string(tree.join("src/index.txt")).unwrap(), "index 2\n");
    assert_eq!(fs::read_to_string(tree.join(".gamma/runs")).unwrap(), "template\n");
    assert_eq!(fs::read_link(tree.join(".gamma/abs-link")).unwrap(), tree.join(".gamma/version"));
    assert_eq!(fs::read_to_string(tree.join(".gamma/env.txt")).unwrap(), format!("ROOT={}\n", tree.display()));
    assert_eq!(fs::read_to_string(first.template.tree.join("src/index.txt")).unwrap(), "index 1\n");
    assert_eq!(refreshed.template.fixups.len(), first.template.fixups.len());
    let current: Vec<_> = fixture.engine.templates(None).unwrap().into_iter().filter(|t| t.current).map(|t| t.id).collect();
    assert_eq!(current, std::slice::from_ref(&refreshed.template.id));

    let workspace = fixture.engine.create_workspace(fixture.request("feature/after-refresh")).unwrap();
    assert_eq!(steps(&workspace), [("gamma", StepStatus::Reused, None), ("delta", StepStatus::Reused, None)]);
    assert_eq!((workspace.smudged, workspace.refreshed), (0, 0));
    let path = &workspace.workspace.path;
    assert_eq!(git(path, &["status", "--porcelain", "--untracked-files=all"]), "");
    assert_eq!(fs::read_link(path.join(".gamma/abs-link")).unwrap(), path.join(".gamma/version"));

    fixture.push_change("beta/deps.txt", "beta 2\n");
    let rerun = fixture.engine.refresh_template(&fixture.repo_arg(), TemplateOptions::default()).unwrap();
    assert_eq!(rerun.mode, BuildMode::Incremental);
    assert_eq!(template_steps(&rerun), [("gamma", TemplateStepStatus::Reused), ("delta", TemplateStepStatus::Ran)]);
    assert_eq!(fs::read_to_string(rerun.template.tree.join("beta-out/resolved")).unwrap(), "beta 2\n");
    assert_eq!(fs::read_to_string(rerun.template.tree.join("beta-out/runs")).unwrap(), "template\ntemplate\n");
    let fresh = fixture.create_from_origin("feature/after-rerun");
    assert_eq!(steps(&fresh), [("gamma", StepStatus::Reused, None), ("delta", StepStatus::Reused, None)]);
}

#[test]
fn refresh_builds_from_scratch_when_binaries_name_the_template() {
    let fixture = Fixture::new();
    let first = fixture.build_template();
    assert_eq!(first.template.binary_fixups, 1);
    fixture.push_change("src/index.txt", "index 2\n");
    let refreshed = fixture.engine.refresh_template(&fixture.repo_arg(), TemplateOptions::default()).unwrap();
    assert_eq!(refreshed.mode, BuildMode::Full);
    assert!(refreshed.reason.as_deref().is_some_and(|reason| reason.contains("binary")), "{:?}", refreshed.reason);
    assert_eq!(fs::read_to_string(refreshed.template.tree.join(".alpha/runs")).unwrap(), "template fast\n");
}

#[test]
fn create_refreshes_a_template_that_fell_behind() {
    let fixture = Fixture::new();
    fixture.set_local_config(REFRESHABLE);
    let first = fixture.build_template().template;
    fixture.push_change("src/index.txt", "index 2\n");
    let mut patient = fixture.request("feature/patient");
    patient.refresh_after = Some(5);
    let patient = fixture.engine.create_workspace(patient).unwrap();
    assert!(!patient.template_refreshed);
    assert_eq!(patient.workspace.template_id, first.id);

    let mut eager = fixture.request("feature/eager");
    eager.refresh_after = Some(1);
    let eager = fixture.engine.create_workspace(eager).unwrap();
    assert!(eager.template_refreshed);
    assert_ne!(eager.workspace.template_id, first.id);
    assert_eq!(fs::read_to_string(eager.workspace.path.join("src/index.txt")).unwrap(), "index 2\n");

    fixture.push_change("beta/deps.txt", "beta 2\n");
    let mut changed = fixture.request("feature/changed-inputs");
    changed.refresh_after = Some(100);
    let changed = fixture.engine.create_workspace(changed).unwrap();
    assert!(changed.template_refreshed);
    assert_eq!(steps(&changed), [("gamma", StepStatus::Reused, None), ("delta", StepStatus::Reused, None)]);
    assert_eq!(fs::read_to_string(changed.workspace.path.join("beta-out/resolved")).unwrap(), "beta 2\n");
}

fn porcelain(path: &Path) -> String {
    git(path, &["status", "--porcelain=v2", "--untracked-files=all"])
}

#[test]
fn a_fork_carries_staged_unstaged_and_untracked_changes() {
    let fixture = Fixture::new();
    fixture.build_template();
    let source = fixture.engine.create_workspace(fixture.request("feature/source")).unwrap().workspace;
    let a = &source.path;
    fs::write(a.join("README.md"), "staged change\n").unwrap();
    git(a, &["add", "README.md"]);
    fs::write(a.join("src/index.txt"), "unstaged change\n").unwrap();
    fs::write(a.join("src/nested/m01.txt"), "staged then changed\n").unwrap();
    git(a, &["add", "src/nested/m01.txt"]);
    fs::write(a.join("src/nested/m01.txt"), "changed again\n").unwrap();
    fs::remove_file(a.join("src/nested/m02.txt")).unwrap();
    git(a, &["rm", "-q", "src/nested/m03.txt"]);
    fs::set_permissions(a.join("build.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(a.join("notes.txt"), "untracked\n").unwrap();
    fs::write(a.join(".alpha/pkg/version"), "changed output\n").unwrap();
    let before = porcelain(a);
    assert!(before.lines().count() >= 7, "{before}");

    let request = vws_core::ForkRequest { branch: "feature/forked".into(), path: Some(fixture.root.join("workspaces/forked")), name: None };
    let report = fixture.engine.fork_workspace(&source.id, request).unwrap();
    let b = &report.workspace.path;
    assert_eq!(report.source, source.id);
    assert_eq!(porcelain(b), before);
    assert_eq!(porcelain(a), before);
    assert_eq!(git(b, &["diff", "--cached"]), git(a, &["diff", "--cached"]));
    assert_eq!(git(b, &["diff"]), git(a, &["diff"]));
    assert_eq!(git(b, &["branch", "--show-current"]), "feature/forked");
    assert_eq!(git(b, &["rev-parse", "HEAD"]), git(a, &["rev-parse", "HEAD"]));
    assert!(report.adopted > 0 && report.smudged > 0, "{report:?}");
    assert_eq!(fs::read_to_string(b.join("notes.txt")).unwrap(), "untracked\n");
    assert_eq!(fs::read_to_string(b.join(".alpha/pkg/version")).unwrap(), "changed output\n");
    assert_eq!(fs::read_link(b.join(".alpha/abs-pkg")).unwrap(), b.join(".alpha/pkg"));
    assert!(fs::read_to_string(b.join(".alpha/bin/shim")).unwrap().contains(&format!("{}/.alpha", b.display())));
    assert_eq!(vws_storage::private_size(&b.join("src/nested/file with spaces.txt")).unwrap(), 0);

    fs::write(b.join("notes.txt"), "only in the fork\n").unwrap();
    assert_eq!(fs::read_to_string(a.join("notes.txt")).unwrap(), "untracked\n");
    let listed = fixture.engine.workspaces(None).unwrap();
    assert_eq!(listed.len(), 2);
    let again = vws_core::ForkRequest { branch: "feature/forked".into(), path: Some(fixture.root.join("workspaces/again")), name: None };
    assert!(matches!(fixture.engine.fork_workspace(&source.id, again), Err(Error::Conflict(_))));
    fixture.assert_no_leftovers("feature/never");
}

#[test]
fn a_step_marked_always_reruns_in_every_workspace() {
    let fixture = Fixture::new();
    fixture.set_local_config("[[setup]]\nname = \"gamma\"\nrun = \"mkdir -p .gamma && echo \\\"$VWS_PHASE\\\" >> .gamma/runs\"\ninputs = []\nrerun = \"always\"\n");
    fixture.build_template();
    let report = fixture.engine.create_workspace(fixture.request("feature/always")).unwrap();
    assert_eq!(steps(&report), [("gamma", StepStatus::Rerun, Some(StepReason::Always))]);
    assert_eq!(fs::read_to_string(report.workspace.path.join(".gamma/runs")).unwrap(), "template\nworkspace\n");
    let mut request = fixture.request("feature/always-stale");
    request.setup = false;
    let stale = fixture.engine.create_workspace(request).unwrap();
    assert_eq!(steps(&stale), [("gamma", StepStatus::Stale, Some(StepReason::Always))]);
    assert_eq!(fs::read_to_string(stale.workspace.path.join(".gamma/runs")).unwrap(), "template\n");
}

const LARGE_TEXT_STEP: &str = r#"[[setup]]
name = "gamma"
run = '''
mkdir -p .gamma
root="$(pwd -P)"
for i in $(seq 1 40); do echo "$root/.gamma line $i" >> .gamma/large.txt; done
'''
inputs = []
"#;

#[test]
fn the_text_fixup_limit_comes_from_the_config() {
    let fixture = Fixture::new();
    fixture.set_local_config(&format!("{LARGE_TEXT_STEP}\n[fixups]\nmax_text_bytes = 1024\n"));
    let limited = fixture.build_template().template;
    assert!(fs::metadata(limited.tree.join(".gamma/large.txt")).unwrap().len() > 1024);
    assert!(limited.fixups.is_empty(), "{:?}", limited.fixups);
    fixture.set_local_config(LARGE_TEXT_STEP);
    let default = fixture.build_template().template;
    let found: Vec<_> = default.fixups.iter().map(|f| (f.path.to_string_lossy().into_owned(), f.kind)).collect();
    assert_eq!(found, [(".gamma/large.txt".to_string(), FixupKind::Text)]);
    let report = fixture.engine.create_workspace(fixture.request("feature/large")).unwrap();
    let text = fs::read_to_string(report.workspace.path.join(".gamma/large.txt")).unwrap();
    assert!(text.starts_with(&format!("{}/.gamma line 1", report.workspace.path.display())), "{text}");
}

#[test]
fn setup_that_breaks_the_rules_fails_the_build_without_a_template() {
    let fixture = Fixture::new();
    let cases = [("echo stray > stray.txt", "stray.txt"), ("echo changed > README.md", "setup steps must not change tracked files"), ("echo oops >&2; exit 3", "failed (3)")];
    for (run, expected) in cases {
        fixture.set_local_config(&format!("[[setup]]\nname = \"bad\"\nrun = \"{run}\"\n"));
        let message = match fixture.engine.build_template(&fixture.repo_arg(), TemplateOptions::default()) {
            Err(error) => error.to_string(),
            Ok(report) => panic!("{run} should fail, built {}", report.template.id),
        };
        assert!(message.contains(expected), "{run}: {message}");
    }
    assert!(fixture.engine.templates(None).unwrap().is_empty());
    let repo_id = fixture.engine.repo(&fixture.repo_arg()).unwrap().id;
    assert_eq!(fs::read_dir(fixture.root.join("home/templates.noindex").join(repo_id)).unwrap().count(), 0);
}

#[test]
fn copy_from_checkout_clones_ignored_files_from_the_main_checkout() {
    let fixture = Fixture::new();
    fs::write(fixture.repo.join(".env.local"), "SECRET=1\n").unwrap();
    fixture.set_local_config("[copy_from_checkout]\npaths = [\".env.local\", \"config/.env.local\"]\n");
    let template = fixture.build_template().template;
    assert!(!template.tree.join(".env.local").exists());
    let report = fixture.engine.create_workspace(fixture.request("feature/secrets")).unwrap();
    assert_eq!((report.copied.as_slice(), report.missing.as_slice()), (&[".env.local".to_string()][..], &["config/.env.local".to_string()][..]));
    let path = &report.workspace.path;
    assert_eq!(fs::read_to_string(path.join(".env.local")).unwrap(), "SECRET=1\n");
    assert_eq!(vws_storage::private_size(&path.join(".env.local")).unwrap(), 0);
    assert_eq!(git(path, &["status", "--porcelain", "--untracked-files=all"]), "");

    fixture.set_local_config("[copy_from_checkout]\npaths = [\"README.md\"]\n");
    let refused = fixture.engine.create_workspace(fixture.request("feature/tracked-copy"));
    assert!(matches!(&refused, Err(Error::Invalid(message)) if message.contains("README.md")), "{refused:?}");
    fixture.assert_no_leftovers("feature/tracked-copy");
}

const BUILD_TOOL: &str = r#"set -e
key=$(cat src/index.txt alpha.lock | cksum | cut -d' ' -f1)
entry=".gamma/build-cache/$key"
if [ -f "$entry/result" ]; then echo hit; else echo miss; mkdir -p "$entry"; echo "built from $(cat src/index.txt)" > "$entry/result"; fi
mkdir -p dist
cp "$entry/result" dist/result
"#;

fn build(path: &Path) -> String {
    let output = Command::new("sh").arg("tool.sh").current_dir(path).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim_end().to_string()
}

#[test]
fn seeded_build_caches_give_a_fresh_workspace_a_cache_hit() {
    let fixture = Fixture::with_config(None);
    fixture.push_change("tool.sh", BUILD_TOOL);
    git(&fixture.repo, &["merge", "-q", "--ff-only", "origin/main"]);
    fixture.set_local_config("[[setup]]\nname = \"warm\"\nrun = \"sh tool.sh\"\n\n[caches]\npaths = [\".gamma/build-cache\", \"tool/cache\"]\n");
    let template = fixture.build_template().template;
    assert!(template.tree.join("dist/result").is_file());
    assert!(!template.tree.join(".gamma/build-cache").exists(), "{:?}", template.outputs);
    assert_eq!(build(&fixture.repo), "miss");

    let plain = fixture.engine.create_workspace(fixture.request("feature/cold")).unwrap();
    assert!(plain.caches.is_none());
    assert_eq!(build(&plain.workspace.path), "miss");

    let mut request = fixture.request("feature/warm");
    request.seed_caches = true;
    let seeded = fixture.engine.create_workspace(request).unwrap();
    let caches = seeded.caches.as_ref().unwrap();
    assert_eq!(caches.from, fixture.repo);
    let statuses: Vec<(&str, CacheStatus)> = caches.paths.iter().map(|seed| (seed.path.as_str(), seed.status)).collect();
    assert_eq!(statuses, [(".gamma/build-cache", CacheStatus::Seeded), ("tool/cache", CacheStatus::Missing)]);
    let path = &seeded.workspace.path;
    let entry = fs::read_dir(path.join(".gamma/build-cache")).unwrap().next().unwrap().unwrap().path();
    assert_eq!(vws_storage::private_size(&entry.join("result")).unwrap(), 0);
    assert_eq!(git(path, &["status", "--porcelain", "--untracked-files=all"]), "");
    assert_eq!(build(path), "hit");
    assert_eq!(fs::read_to_string(path.join("dist/result")).unwrap(), "built from index 1\n");

    let mut request = fixture.request("feature/from-workspace");
    request.seed_cache_from = Some(plain.workspace.path.join("src"));
    let from_workspace = fixture.engine.create_workspace(request).unwrap();
    assert_eq!(from_workspace.caches.as_ref().unwrap().from, plain.workspace.path);
    assert_eq!(build(&from_workspace.workspace.path), "hit");

    let other = fixture.root.join("other");
    git(&fixture.root, &["init", "-q", other.to_str().unwrap()]);
    for (source, branch, expected) in [(other, "feature/other-repo", "another repository"), (fixture.root.join("nowhere"), "feature/nowhere", "does not exist")] {
        let mut request = fixture.request(branch);
        request.seed_cache_from = Some(source);
        let refused = fixture.engine.create_workspace(request);
        assert!(matches!(&refused, Err(Error::Invalid(message) | Error::NotFound(message)) if message.contains(expected)), "{refused:?}");
        fixture.assert_no_leftovers(branch);
    }

    fs::create_dir_all(fixture.repo.join("notes")).unwrap();
    fs::write(fixture.repo.join("notes/todo.txt"), "todo\n").unwrap();
    fixture.set_local_config("[[setup]]\nname = \"warm\"\nrun = \"sh tool.sh\"\n\n[caches]\npaths = [\"notes\"]\n");
    let mut request = fixture.request("feature/tracked-cache");
    request.seed_caches = true;
    let refused = fixture.engine.create_workspace(request);
    assert!(matches!(&refused, Err(Error::Invalid(message)) if message.contains("notes") && message.contains("not ignored")), "{refused:?}");
    fixture.assert_no_leftovers("feature/tracked-cache");
}

#[test]
fn detached_workspaces_have_no_branch_and_protect_detached_commits() {
    let fixture = Fixture::new();
    fixture.build_template();
    let branches_before = git(&fixture.repo, &["branch", "--list"]);
    let mut request = CreateRequest::detached(fixture.repo_arg(), "review-1");
    request.from = Some("origin/main".into());
    let report = fixture.engine.create_workspace(request).unwrap();
    let path = &report.workspace.path;
    assert_eq!((report.workspace.branch.as_deref(), report.workspace.name.as_str()), (None, "review-1"));
    assert!(path.ends_with("review-1"), "{}", path.display());
    assert_eq!(git(path, &["branch", "--show-current"]), "");
    assert_eq!(git(path, &["rev-parse", "HEAD"]), git(&fixture.repo, &["rev-parse", "origin/main"]));
    assert_eq!(git(path, &["status", "--porcelain"]), "");
    assert_eq!(git(&fixture.repo, &["branch", "--list"]), branches_before);
    assert_eq!(steps(&report), [("alpha", StepStatus::Reused, None), ("beta", StepStatus::Reused, None)]);

    fs::write(path.join("review.txt"), "notes\n").unwrap();
    git(path, &["add", "review.txt"]);
    git(path, &["commit", "-q", "-m", "detached work"]);
    let refused = fixture.engine.remove_workspace("review-1", RemoveOptions::default());
    assert!(matches!(&refused, Err(Error::Conflict(message)) if message.contains("1 commit")), "{refused:?}");
    let removed = fixture.engine.remove_workspace("review-1", RemoveOptions { force: true, delete_branch: true }).unwrap();
    assert!(!removed.branch_deleted);
    assert!(!path.exists());
    assert_eq!(git(&fixture.repo, &["branch", "--list"]), branches_before);

    let unnamed = fixture.engine.create_workspace(CreateRequest { name: None, ..CreateRequest::detached(fixture.repo_arg(), "") });
    assert!(matches!(unnamed, Err(Error::Invalid(_))), "{unnamed:?}");
}

#[test]
fn branches_track_their_start_unless_asked_not_to() {
    let fixture = Fixture::new();
    fixture.build_template();
    let tracked = fixture.create_from_origin("feature/tracked");
    assert_eq!(git(&tracked.workspace.path, &["rev-parse", "--abbrev-ref", "@{upstream}"]), "origin/main");
    let mut request = fixture.request("feature/untracked");
    request.from = Some("origin/main".into());
    request.track = false;
    let untracked = fixture.engine.create_workspace(request).unwrap();
    let output = Command::new("git").args(["rev-parse", "--abbrev-ref", "@{upstream}"]).current_dir(&untracked.workspace.path).output().unwrap();
    assert!(!output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
}

#[test]
fn the_post_checkout_hook_runs_only_when_asked() {
    let fixture = Fixture::new();
    let log = fixture.root.join("hook.log");
    let hook = fixture.repo.join(".git/hooks/post-checkout");
    fs::write(&hook, format!("#!/bin/sh\necho \"$1 $2 $3 $(basename \"$PWD\")\" >> '{}'\n", log.display())).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.build_template();
    let quiet = fixture.engine.create_workspace(fixture.request("feature/quiet")).unwrap();
    assert!(quiet.post_checkout.is_none());
    assert!(!log.exists(), "{}", fs::read_to_string(&log).unwrap_or_default());

    let mut request = fixture.request("feature/hooked");
    request.run_hooks = true;
    let hooked = fixture.engine.create_workspace(request).unwrap();
    let ran = hooked.post_checkout.as_ref().unwrap();
    assert_eq!(ran.exit_code, Some(0));
    assert_eq!(fs::read_to_string(&log).unwrap(), format!("{} {} 1 feature-hooked\n", "0".repeat(40), hooked.workspace.commit));

    fs::write(&hook, "#!/bin/sh\necho broken >&2\nexit 3\n").unwrap();
    let mut request = fixture.request("feature/broken-hook");
    request.run_hooks = true;
    let broken = fixture.engine.create_workspace(request).unwrap();
    let failed = broken.post_checkout.as_ref().unwrap();
    assert_eq!((failed.exit_code, failed.output.as_deref()), (Some(3), Some("broken")));
    assert!(broken.workspace.path.join("README.md").is_file());
}

#[test]
fn conflicts_are_rejected_without_leftovers() {
    let fixture = Fixture::new();
    fixture.build_template();
    fixture.engine.create_workspace(fixture.request("feature/taken")).unwrap();
    let before = git(&fixture.repo, &["worktree", "list", "--porcelain"]);

    let mut same_branch = fixture.request("feature/taken");
    same_branch.path = Some(fixture.root.join("workspaces/other"));
    assert!(matches!(fixture.engine.create_workspace(same_branch), Err(Error::Conflict(_))));

    let mut same_path = fixture.request("feature/new-branch");
    same_path.path = Some(fixture.root.join("workspaces/feature-taken"));
    assert!(matches!(fixture.engine.create_workspace(same_path), Err(Error::Conflict(_))));

    let mut bad_from = fixture.request("feature/bad-from");
    bad_from.from = Some("does-not-exist".into());
    assert!(matches!(fixture.engine.create_workspace(bad_from), Err(Error::NotFound(_))));

    assert_eq!(git(&fixture.repo, &["worktree", "list", "--porcelain"]), before);
    assert!(!fixture.root.join("workspaces/other").exists());
    assert_eq!(git(&fixture.repo, &["branch", "--list", "feature/new-branch", "feature/bad-from"]), "");
}

#[test]
fn a_tampered_template_is_detected_and_creation_rolls_back() {
    let fixture = Fixture::new();
    let template = fixture.build_template().template;
    fs::write(template.tree.join("README.md"), "tampered\n").unwrap();
    let result = fixture.engine.create_workspace(fixture.request("feature/tampered"));
    assert!(matches!(result, Err(Error::Dirty(_))), "{result:?}");
    fixture.assert_no_leftovers("feature/tampered");
    assert!(fixture.engine.workspaces(None).unwrap().is_empty());
}

#[test]
fn remove_protects_work_and_leaves_other_workspaces_intact() {
    let fixture = Fixture::new();
    fixture.build_template();
    let a = fixture.engine.create_workspace(fixture.request("feature/keep")).unwrap().workspace;
    let b = fixture.engine.create_workspace(fixture.request("feature/drop")).unwrap().workspace;

    fs::write(b.path.join("README.md"), "unsaved\n").unwrap();
    fs::write(b.path.join("notes.txt"), "draft\n").unwrap();
    git(&b.path, &["mv", "build.sh", "make.sh"]);
    let refused = fixture.engine.remove_workspace(&b.id, RemoveOptions::default());
    assert!(
        matches!(&refused, Err(Error::Conflict(message)) if message.contains("M README.md") && message.contains("?? notes.txt") && message.contains("R make.sh") && !message.contains("build.sh")),
        "{refused:?}"
    );
    git(&b.path, &["checkout", "--", "README.md"]);
    git(&b.path, &["mv", "make.sh", "build.sh"]);
    fs::remove_file(b.path.join("notes.txt")).unwrap();
    fs::write(b.path.join("new.txt"), "work\n").unwrap();
    git(&b.path, &["add", "new.txt"]);
    git(&b.path, &["commit", "-q", "-m", "local work"]);
    assert!(matches!(fixture.engine.remove_workspace(&b.id, RemoveOptions::default()), Err(Error::Conflict(_))));

    let report = fixture.engine.remove_workspace(&b.id, RemoveOptions { force: true, delete_branch: false }).unwrap();
    assert!(!report.branch_deleted);
    assert!(!b.path.exists());
    assert!(!git(&fixture.repo, &["worktree", "list"]).contains("feature-drop"));
    assert_eq!(git(&fixture.repo, &["branch", "--list", "feature/drop"]), "  feature/drop");
    assert_eq!(git(&a.path, &["status", "--porcelain"]), "");
    assert_eq!(fs::read_to_string(a.path.join("README.md")).unwrap(), "readme\n");

    let clean = fixture.engine.create_workspace(fixture.request("feature/clean")).unwrap().workspace;
    let removed = fixture.engine.remove_workspace(&clean.name, RemoveOptions { force: false, delete_branch: true }).unwrap();
    assert!(removed.branch_deleted);
    assert_eq!(fixture.engine.workspaces(None).unwrap().len(), 1);
}

#[test]
fn concurrent_creates_for_one_repository_all_succeed() {
    let fixture = Fixture::new();
    fixture.build_template();
    let reports: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..6)
            .map(|i| {
                let engine = fixture.engine.clone();
                let request = fixture.request(&format!("feature/parallel-{i}"));
                scope.spawn(move || engine.create_workspace(request))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for report in &reports {
        let report = report.as_ref().unwrap();
        assert_eq!(report.smudged, 0);
        assert_eq!(git(&report.workspace.path, &["status", "--porcelain"]), "");
    }
    assert_eq!(fixture.engine.workspaces(None).unwrap().len(), 6);
    assert_eq!(git(&fixture.repo, &["worktree", "list"]).lines().count(), 7);
}

#[test]
fn same_branch_requested_twice_at_once_leaves_one_winner() {
    let fixture = Fixture::new();
    fixture.build_template();
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..2)
            .map(|i| {
                let engine = fixture.engine.clone();
                let mut request = fixture.request("feature/contended");
                request.path = Some(fixture.root.join(format!("workspaces/contended-{i}")));
                scope.spawn(move || engine.create_workspace(request))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let winners: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
    assert_eq!(winners.len(), 1, "{results:?}");
    assert_eq!(git(&winners[0].workspace.path, &["branch", "--show-current"]), "feature/contended");
    assert_eq!(git(&fixture.repo, &["worktree", "list"]).lines().count(), 2);
    assert_eq!(fixture.engine.workspaces(None).unwrap().len(), 1);
}

#[test]
fn gc_removes_superseded_templates() {
    let fixture = Fixture::new();
    let first = fixture.build_template().template;
    let workspace = fixture.engine.create_workspace(fixture.request("feature/old")).unwrap().workspace;
    let second = fixture.build_template().template;
    let report = fixture.engine.gc().unwrap();
    assert_eq!(report.templates_removed, vec![first.id.clone()]);
    assert!(!first.directory.exists());
    assert!(second.tree.is_dir());
    assert_eq!(git(&workspace.path, &["status", "--porcelain"]), "");
    assert_eq!(fs::read_to_string(workspace.path.join("README.md")).unwrap(), "readme\n");
}
