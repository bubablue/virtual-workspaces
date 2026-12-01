#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use vws_core::{CreateRequest, Engine, TemplateOptions};

const DEFAULT_SEED: u64 = 0x1501_a710_2026;
const DEFAULT_OPERATIONS: usize = 1000;
const WORKSPACES: usize = 4;
const CONFIG: &str = "[[setup]]\nname = \"out\"\nrun = \"mkdir -p out && echo made > out/file\"\ninputs = [\"deps.txt\"]\n";

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn entries(root: &Path) -> BTreeMap<PathBuf, String> {
    let mut found = BTreeMap::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        for entry in fs::read_dir(root.join(&relative)).unwrap() {
            let entry = entry.unwrap();
            let name = relative.join(entry.file_name());
            if name == Path::new(".git") {
                continue;
            }
            let metadata = fs::symlink_metadata(entry.path()).unwrap();
            let description = if metadata.file_type().is_symlink() {
                format!("link {}", fs::read_link(entry.path()).unwrap().display())
            } else if metadata.is_dir() {
                pending.push(name.clone());
                "dir".into()
            } else {
                let content = fs::read(entry.path()).unwrap();
                format!("file {:o} {}", metadata.permissions().mode() & 0o777, content.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100_0000_01b3)))
            };
            found.insert(name, description);
        }
    }
    found
}

#[derive(PartialEq, Debug)]
struct Snapshot {
    status: String,
    files: BTreeMap<PathBuf, String>,
}

fn snapshot(path: &Path) -> Snapshot {
    Snapshot { status: git(path, &["status", "--porcelain=v2", "--branch", "--untracked-files=all"]), files: entries(path) }
}

fn files_of(path: &Path, symlinks: bool) -> Vec<PathBuf> {
    entries(path).into_iter().filter(|(name, kind)| kind.starts_with(if symlinks { "link" } else { "file" }) && !name.starts_with("out")).map(|(name, _)| name).collect()
}

fn operate(path: &Path, branches: &[String], random: &mut Random, number: usize) -> String {
    let files = files_of(path, false);
    let pick = |random: &mut Random, items: &[PathBuf]| -> Option<PathBuf> { (!items.is_empty()).then(|| items[random.below(items.len())].clone()) };
    match random.below(7) {
        0 => {
            let target = match pick(random, &files) {
                Some(existing) if random.below(2) == 0 => existing,
                _ => PathBuf::from(["", "src/", "docs/"][random.below(3)]).join(format!("n{number}.txt")),
            };
            fs::create_dir_all(path.join(&target).parent().unwrap()).unwrap();
            fs::write(path.join(&target), format!("op {number} {}\n", random.next())).unwrap();
            format!("write {}", target.display())
        }
        1 => match pick(random, &files) {
            Some(target) => {
                fs::remove_file(path.join(&target)).unwrap();
                format!("delete {}", target.display())
            }
            None => "delete (nothing)".into(),
        },
        2 => match pick(random, &files) {
            Some(target) => {
                let mode = fs::metadata(path.join(&target)).unwrap().permissions().mode();
                fs::set_permissions(path.join(&target), fs::Permissions::from_mode(if mode & 0o111 == 0 { 0o755 } else { 0o644 })).unwrap();
                format!("chmod {}", target.display())
            }
            None => "chmod (nothing)".into(),
        },
        3 => {
            let link = pick(random, &files_of(path, true)).unwrap_or_else(|| PathBuf::from(format!("link{number}")));
            let _ = fs::remove_file(path.join(&link));
            symlink(format!("target-{number}"), path.join(&link)).unwrap();
            format!("retarget {}", link.display())
        }
        4 => {
            git(path, &["add", "-A"]);
            "stage".into()
        }
        5 => {
            git(path, &["add", "-A"]);
            git(path, &["commit", "-q", "--allow-empty", "-m", &format!("op {number}")]);
            "commit".into()
        }
        _ => {
            git(path, &["add", "-A"]);
            git(path, &["commit", "-q", "--allow-empty", "-m", &format!("before checkout {number}")]);
            let current = git(path, &["branch", "--show-current"]).trim().to_string();
            let others: Vec<&String> = branches.iter().filter(|branch| **branch != current).collect();
            let branch = others[random.below(others.len())];
            git(path, &["checkout", "-q", branch]);
            format!("checkout {branch}")
        }
    }
}

#[test]
fn random_operations_in_one_workspace_never_reach_another() {
    let seed = std::env::var("VWS_ISOLATION_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_SEED);
    let operations = std::env::var("VWS_ISOLATION_OPERATIONS").ok().and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_OPERATIONS);
    let mut random = Random(seed);
    let root = std::env::temp_dir().join(format!("vws-isolation-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let origin = root.join("origin.git");
    let repo = root.join("app");
    git(&root, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
    git(&root, &["clone", "-q", origin.to_str().unwrap(), repo.to_str().unwrap()]);
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();
    fs::write(repo.join(".gitignore"), "out/\n").unwrap();
    fs::write(repo.join(".vws.toml"), CONFIG).unwrap();
    fs::write(repo.join("deps.txt"), "1\n").unwrap();
    for i in 0..12 {
        fs::write(repo.join(format!("src/s{i}.txt")), format!("source {i}\n")).unwrap();
        fs::write(repo.join(format!("docs/d{i}.md")), format!("doc {i}\n")).unwrap();
    }
    fs::write(repo.join("run.sh"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(repo.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("run.sh", repo.join("current")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    git(&repo, &["push", "-q", "origin", "HEAD:main"]);
    git(&repo, &["remote", "set-head", "origin", "main"]);

    let engine = Engine::open(Some(root.join("home"))).unwrap();
    let template = engine.build_template(repo.to_str().unwrap(), TemplateOptions::default()).unwrap().template;
    let template_files = entries(&template.tree);
    let template_index = fs::read(&template.index).unwrap();
    let mut paths = Vec::new();
    let mut branch_pools = Vec::new();
    for k in 0..WORKSPACES {
        let mut request = CreateRequest::new(repo.to_string_lossy(), format!("iso/{k}"));
        request.path = Some(root.join("ws").join(k.to_string()));
        paths.push(engine.create_workspace(request).unwrap().workspace.path);
        let pool: Vec<String> = std::iter::once(format!("iso/{k}")).chain((0..2).map(|j| format!("iso/{k}-side-{j}"))).collect();
        for side in &pool[1..] {
            git(&repo, &["branch", side, "origin/main"]);
        }
        branch_pools.push(pool);
    }
    let mut expected: Vec<Snapshot> = paths.iter().map(|path| snapshot(path)).collect();

    for number in 0..operations {
        let k = random.below(WORKSPACES);
        let operation = operate(&paths[k], &branch_pools[k], &mut random, number);
        let now: Vec<(usize, Snapshot)> = std::thread::scope(|scope| {
            let handles: Vec<_> = paths.iter().enumerate().filter(|(other, _)| *other != k).map(|(other, path)| scope.spawn(move || (other, snapshot(path)))).collect();
            handles.into_iter().map(|handle| handle.join().unwrap()).collect()
        });
        for (other, now) in now {
            assert!(
                now == expected[other],
                "seed {seed}, operation {number} ({operation} in workspace {k}) changed workspace {other}:\nbefore {:?}\nafter {now:?}",
                expected[other]
            );
        }
        assert!(entries(&template.tree) == template_files, "seed {seed}, operation {number} ({operation} in workspace {k}) changed the template");
        assert!(fs::read(&template.index).unwrap() == template_index, "seed {seed}, operation {number} ({operation} in workspace {k}) changed the template index");
        expected[k] = snapshot(&paths[k]);
    }
    let _ = fs::remove_dir_all(&root);
}
