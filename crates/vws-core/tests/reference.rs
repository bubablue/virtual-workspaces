#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use vws_core::{CreateRequest, Engine, TemplateOptions};

static COUNTER: AtomicU32 = AtomicU32::new(0);
const DEFAULT_SEED: u64 = 0x5eed_2026_1124;
const COMMITS: usize = 24;
const BASE_COMMIT: usize = 11;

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

    fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        (!items.is_empty()).then(|| &items[self.below(items.len())])
    }

    fn bytes(&mut self, limit: usize) -> Vec<u8> {
        let length = self.below(limit + 1);
        (0..length).map(|_| if self.below(4) == 0 { b'\n' } else { b'a' + self.below(26) as u8 }).collect()
    }
}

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

struct Tracked {
    files: Vec<String>,
    symlinks: Vec<String>,
    directories: Vec<String>,
}

fn tracked(repo: &Path) -> Tracked {
    let mut files = Vec::new();
    let mut symlinks = Vec::new();
    let mut directories = Vec::new();
    for line in git(repo, &["ls-files", "-s", "-z"]).split('\0').filter(|line| !line.is_empty()) {
        let (meta, path) = line.split_once('\t').unwrap();
        if meta.starts_with("120000") {
            symlinks.push(path.to_string())
        } else {
            files.push(path.to_string())
        }
        let mut parent = Path::new(path).parent();
        while let Some(directory) = parent.filter(|p| !p.as_os_str().is_empty()) {
            directories.push(directory.to_string_lossy().into_owned());
            parent = directory.parent();
        }
    }
    directories.sort();
    directories.dedup();
    Tracked { files, symlinks, directories }
}

fn free(repo: &Path, path: &str) -> bool {
    let target = repo.join(path);
    if fs::symlink_metadata(&target).is_ok() {
        return false;
    }
    let mut parent = Path::new(path).parent();
    while let Some(directory) = parent.filter(|p| !p.as_os_str().is_empty()) {
        if fs::symlink_metadata(repo.join(directory)).is_ok_and(|m| !m.is_dir()) {
            return false;
        }
        parent = directory.parent();
    }
    true
}

fn write(repo: &Path, path: &str, content: &[u8]) {
    let target = repo.join(path);
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(target, content).unwrap();
}

fn mutate(repo: &Path, random: &mut Random, counter: &mut usize) {
    let state = tracked(repo);
    let folders = ["", "a", "a/b", "c", "c/d/e", "with space", "z"];
    *counter += 1;
    let fresh = format!("{}{}f{counter}.txt", folders[random.below(folders.len())], if random.below(2) == 0 { "/" } else { "/n" });
    let fresh = fresh.trim_start_matches('/').to_string();
    match random.below(10) {
        0 | 1 => {
            if free(repo, &fresh) {
                write(repo, &fresh, &random.bytes(3000));
            }
        }
        2 => {
            if let Some(path) = random.pick(&state.files).cloned() {
                write(repo, &path, &random.bytes(2000));
            }
        }
        3 => {
            if let Some(path) = random.pick(&state.files).cloned() {
                git(repo, &["rm", "-q", "-f", "--", &path]);
            }
        }
        4 => {
            if let Some(path) = random.pick(&state.files).cloned()
                && free(repo, &fresh)
            {
                fs::create_dir_all(repo.join(&fresh).parent().unwrap()).unwrap();
                git(repo, &["mv", "--", &path, &fresh]);
            }
        }
        5 => {
            if let Some(path) = random.pick(&state.files).cloned() {
                let target = repo.join(&path);
                let mode = fs::metadata(&target).unwrap().permissions().mode();
                fs::set_permissions(&target, fs::Permissions::from_mode(if mode & 0o111 == 0 { 0o755 } else { 0o644 })).unwrap();
            }
        }
        6 => {
            if free(repo, &fresh) {
                let target = random.pick(&state.files).map(|p| format!("/{p}")).unwrap_or_else(|| "/missing".into());
                let depth = fresh.matches('/').count();
                let relative = format!("{}{}", "../".repeat(depth), target.trim_start_matches('/'));
                fs::create_dir_all(repo.join(&fresh).parent().unwrap()).unwrap();
                symlink(if random.below(4) == 0 { "dangling/target".to_string() } else { relative }, repo.join(&fresh)).unwrap();
            }
        }
        7 => {
            if let Some(path) = random.pick(&state.symlinks).cloned() {
                fs::remove_file(repo.join(&path)).unwrap();
                symlink(format!("retargeted-{counter}"), repo.join(&path)).unwrap();
            }
        }
        8 => {
            if let Some(path) = random.pick(&state.files).cloned() {
                git(repo, &["rm", "-q", "-f", "--", &path]);
                write(repo, &format!("{path}/became-a-folder.txt"), &random.bytes(500));
            }
        }
        _ => {
            if let Some(directory) = random.pick(&state.directories).cloned() {
                git(repo, &["rm", "-q", "-r", "-f", "--", &directory]);
                let _ = fs::remove_dir_all(repo.join(&directory));
                write(repo, &directory, &random.bytes(500));
            }
        }
    }
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, String> {
    let mut entries = BTreeMap::new();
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
                "dir".to_string()
            } else {
                let content = fs::read(entry.path()).unwrap();
                format!("file {:o} {} {}", metadata.permissions().mode() & 0o777, content.len(), content.iter().fold(0u64, |h, b| h.wrapping_mul(131).wrapping_add(*b as u64)))
            };
            entries.insert(name, description);
        }
    }
    entries
}

fn assert_history_covers_every_change(repo: &Path, commits: &[String], seed: u64) {
    let log = git(repo, &["log", "-M", "--raw", "--format=%H", "main"]);
    let raw: Vec<Vec<&str>> = log.lines().filter(|line| line.starts_with(':')).map(|line| line.split_whitespace().collect()).collect();
    let renames = raw.iter().filter(|fields| fields[4].starts_with('R')).count();
    let mode_changes = raw.iter().filter(|fields| fields[4] == "M" && fields[0][1..] != *fields[1]).count();
    let retargets = raw.iter().filter(|fields| fields[0] == ":120000" && fields[1] == "120000" && fields[4] == "M").count();
    let mut blobs = std::collections::HashSet::new();
    let mut trees = std::collections::HashSet::new();
    let mut file_to_folder = 0;
    let mut folder_to_file = 0;
    for commit in commits {
        let listing = git(repo, &["ls-tree", "-r", "-t", "-z", commit]);
        let mut now_blobs = std::collections::HashSet::new();
        let mut now_trees = std::collections::HashSet::new();
        for entry in listing.split('\0').filter(|entry| !entry.is_empty()) {
            let (meta, path) = entry.split_once('\t').unwrap();
            if meta.contains(" tree ") {
                now_trees.insert(path.to_string())
            } else {
                now_blobs.insert(path.to_string())
            };
        }
        file_to_folder += now_trees.iter().filter(|path| blobs.contains(*path)).count();
        folder_to_file += now_blobs.iter().filter(|path| trees.contains(*path)).count();
        blobs = now_blobs;
        trees = now_trees;
    }
    let coverage = [
        ("renames", renames),
        ("mode changes", mode_changes),
        ("symlink retargets", retargets),
        ("files that became folders", file_to_folder),
        ("folders that became files", folder_to_file),
    ];
    for (change, count) in coverage {
        assert!(count > 0, "seed {seed}: the generated history has no {change}; {coverage:?}");
    }
}

#[test]
fn workspaces_from_any_commit_match_plain_git_worktrees() {
    let seed = std::env::var("VWS_REFERENCE_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_SEED);
    let mut random = Random(seed);
    let root = std::env::temp_dir().join(format!("vws-reference-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let origin = root.join("origin.git");
    let author = root.join("author");
    git(&root, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
    git(&root, &["clone", "-q", origin.to_str().unwrap(), author.to_str().unwrap()]);

    let mut counter = 0;
    let mut commits = Vec::new();
    for number in 0..COMMITS {
        for _ in 0..(2 + random.below(5)) {
            mutate(&author, &mut random, &mut counter);
        }
        git(&author, &["add", "-A"]);
        git(&author, &["commit", "-q", "--allow-empty", "-m", &format!("commit {number}")]);
        commits.push(git(&author, &["rev-parse", "HEAD"]));
    }
    assert_history_covers_every_change(&author, &commits, seed);
    git(&author, &["branch", "base", &commits[BASE_COMMIT]]);
    git(&author, &["push", "-q", "origin", "main", "base"]);

    let repo = root.join("app");
    git(&root, &["clone", "-q", origin.to_str().unwrap(), repo.to_str().unwrap()]);
    let engine = Engine::open(Some(root.join("home"))).unwrap();
    engine.add_repo(&repo, Some("base")).unwrap();
    let template = engine.build_template(repo.to_str().unwrap(), TemplateOptions::default()).unwrap().template;
    assert_eq!(template.commit, commits[BASE_COMMIT], "seed {seed}");
    let template_before = snapshot(&template.tree);

    for (number, commit) in commits.iter().enumerate() {
        let context = format!("seed {seed}, commit {number} ({commit})");
        let mut request = CreateRequest::new(repo.to_string_lossy(), format!("ref/{number}"));
        request.from = Some(commit.clone());
        request.path = Some(root.join("ours").join(number.to_string()));
        let report = engine.create_workspace(request).unwrap_or_else(|error| panic!("{context}: {error}"));
        let ours = &report.workspace.path;
        let plain = root.join("plain").join(number.to_string());
        git(&repo, &["worktree", "add", "-q", "--detach", plain.to_str().unwrap(), commit]);

        assert_eq!(git(ours, &["ls-files", "--stage"]), git(&plain, &["ls-files", "--stage"]), "{context}");
        assert_eq!(snapshot(ours), snapshot(&plain), "{context}");
        assert_eq!(git(ours, &["status", "--porcelain", "--ignored", "--untracked-files=all"]), "", "{context}");
        assert!(git_command(ours, &["diff-files", "--quiet"]).status().unwrap().success(), "{context}: stat data does not match");
        assert_eq!(git(ours, &["rev-parse", "HEAD"]), *commit, "{context}");
    }
    assert_eq!(snapshot(&template.tree), template_before, "seed {seed}: the template changed");
    git(&repo, &["fsck", "--no-dangling", "--no-progress"]);
    let _ = fs::remove_dir_all(&root);
}
