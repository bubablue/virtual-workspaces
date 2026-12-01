use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use vws_index::{Entry, HashKind, Index, IndexError, StatData};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn git_at_least(major: u32, minor: u32) -> bool {
    let output = Command::new("git").arg("--version").output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let version: Vec<u32> = text.trim().trim_start_matches("git version ").split(|c: char| !c.is_ascii_digit()).take(2).filter_map(|part| part.parse().ok()).collect();
    version.as_slice() >= [major, minor].as_slice()
}

struct Repo {
    root: PathBuf,
    hash: HashKind,
}

impl Repo {
    fn new(format: &str) -> Self {
        let root = std::env::temp_dir().join(format!("vws-index-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let repo = Self { root, hash: HashKind::from_object_format(format).unwrap() };
        repo.git(&["init", "-q", &format!("--object-format={format}")]);
        repo.git(&["config", "user.email", "test@example.com"]);
        repo.git(&["config", "user.name", "Test"]);
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git").args(args).current_dir(&self.root).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    }

    fn index_path(&self) -> PathBuf {
        self.root.join(".git/index")
    }

    fn populate(&self) {
        fs::create_dir_all(self.root.join("src/deep/er")).unwrap();
        fs::write(self.root.join("README.md"), "hello\n").unwrap();
        fs::write(self.root.join("src/deep/er/file with spaces.txt"), "spaces\n").unwrap();
        fs::write(self.root.join("src/naïve-ünïcode.ts"), "export {}\n").unwrap();
        fs::write(self.root.join("src/run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(self.root.join("src/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("src/run.sh", self.root.join("current")).unwrap();
        for i in 0..40 {
            fs::write(self.root.join(format!("src/deep/module-{i:03}.ts")), format!("export const v = {i}\n")).unwrap();
        }
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "initial"]);
        self.git(&["status", "--porcelain"]);
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn snapshot(repo: &Repo) -> (String, String, String) {
    (repo.git(&["ls-files", "--stage", "--debug"]), repo.git(&["status", "--porcelain=v1", "--untracked-files=all"]), repo.git(&["diff", "--cached", "--name-status"]))
}

fn replace_index_with_ours(repo: &Repo) -> Index {
    let index = Index::read(&repo.index_path(), repo.hash).unwrap();
    fs::remove_file(repo.index_path()).unwrap();
    index.write_locked(&repo.index_path()).unwrap();
    index
}

#[test]
fn version_two_round_trip_is_byte_identical() {
    let repo = Repo::new("sha1");
    repo.populate();
    let original = fs::read(repo.index_path()).unwrap();
    let index = Index::parse(&original, repo.hash).unwrap();
    assert_eq!(index.version, 2);
    assert_eq!(index.entries.len(), 45);
    assert!(index.extensions.iter().any(|e| &e.signature == b"TREE"));
    assert_eq!(index.to_bytes(), original);
}

#[test]
fn sha256_repository_round_trip_is_byte_identical() {
    let repo = Repo::new("sha256");
    repo.populate();
    let original = fs::read(repo.index_path()).unwrap();
    let index = Index::parse(&original, repo.hash).unwrap();
    assert_eq!(index.entries[0].oid.len(), 32);
    assert_eq!(index.to_bytes(), original);
}

#[test]
fn version_four_is_read_and_rewritten_as_version_two_that_git_accepts() {
    let repo = Repo::new("sha1");
    repo.populate();
    let before = snapshot(&repo);
    repo.git(&["update-index", "--index-version", "4"]);
    let v4 = Index::read(&repo.index_path(), repo.hash).unwrap();
    assert_eq!(v4.version, 4);
    let ours = replace_index_with_ours(&repo);
    assert_eq!(ours.entries, v4.entries);
    let reread = Index::read(&repo.index_path(), repo.hash).unwrap();
    assert_eq!(reread.version, 2);
    assert_eq!(snapshot(&repo), before);
}

#[test]
fn intent_to_add_entries_are_written_as_version_three() {
    let repo = Repo::new("sha1");
    repo.populate();
    fs::write(repo.root.join("later.txt"), "later\n").unwrap();
    repo.git(&["add", "-N", "later.txt"]);
    let before = snapshot(&repo);
    let index = replace_index_with_ours(&repo);
    assert!(index.entries.iter().any(|entry| entry.path == b"later.txt" && entry.intent_to_add()));
    assert_eq!(Index::read(&repo.index_path(), repo.hash).unwrap().version, 3);
    assert_eq!(snapshot(&repo), before);
}

#[test]
fn optional_cache_extensions_are_dropped_and_git_rebuilds_them() {
    let repo = Repo::new("sha1");
    repo.populate();
    repo.git(&["-c", "core.untrackedCache=true", "-c", "index.recordEndOfIndexEntries=true", "-c", "index.threads=4", "update-index", "--untracked-cache", "--force-write-index"]);
    repo.git(&["-c", "core.untrackedCache=true", "status", "--porcelain"]);
    let mut index = Index::read(&repo.index_path(), repo.hash).unwrap();
    let names: Vec<String> = index.extensions.iter().map(|e| e.name()).collect();
    assert!(names.contains(&"UNTR".to_string()), "{names:?}");
    let before = snapshot(&repo);
    let dropped = index.retain_portable_extensions().unwrap();
    assert!(dropped.contains(&"UNTR".to_string()));
    fs::remove_file(repo.index_path()).unwrap();
    index.write_locked(&repo.index_path()).unwrap();
    assert_eq!(snapshot(&repo), before);
}

#[test]
fn skip_hash_indexes_are_accepted() {
    if !git_at_least(2, 40) {
        eprintln!("skipped: index.skipHash needs Git 2.40");
        return;
    }
    let repo = Repo::new("sha1");
    repo.populate();
    fs::write(repo.root.join("README.md"), "changed\n").unwrap();
    repo.git(&["-c", "index.skipHash=true", "add", "README.md"]);
    let bytes = fs::read(repo.index_path()).unwrap();
    assert!(bytes[bytes.len() - 20..].iter().all(|b| *b == 0));
    let index = Index::parse(&bytes, repo.hash).unwrap();
    assert!(index.entries.iter().any(|e| e.path == b"README.md"));
}

#[test]
fn corrupted_index_is_rejected() {
    let repo = Repo::new("sha1");
    repo.populate();
    let mut bytes = fs::read(repo.index_path()).unwrap();
    bytes[40] ^= 0xff;
    assert!(matches!(Index::parse(&bytes, repo.hash), Err(IndexError::ChecksumMismatch)));
}

#[test]
fn required_extensions_are_refused() {
    let repo = Repo::new("sha1");
    repo.populate();
    let mut index = Index::read(&repo.index_path(), repo.hash).unwrap();
    index.extensions.push(vws_index::Extension { signature: *b"link", data: vec![0; 20] });
    assert!(matches!(index.retain_portable_extensions(), Err(IndexError::RequiredExtension(name)) if name == "link"));
}

#[test]
fn a_split_index_written_by_git_is_refused_by_name() {
    let repo = Repo::new("sha1");
    repo.populate();
    repo.git(&["update-index", "--split-index"]);
    fs::write(repo.root.join("README.md"), "changed after the split\n").unwrap();
    repo.git(&["add", "README.md"]);
    fs::write(repo.root.join("added-after-split.txt"), "new\n").unwrap();
    repo.git(&["add", "added-after-split.txt"]);
    let refused = Index::read(&repo.index_path(), repo.hash);
    assert!(matches!(&refused, Err(IndexError::RequiredExtension(name)) if name == "link"), "{refused:?}");
}

#[test]
fn sizes_over_four_gib_are_kept_modulo_two_to_the_thirty_two_as_git_does() {
    let root = std::env::temp_dir().join(format!("vws-index-large-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let path = root.join("large.bin");
    let file = fs::File::create(&path).unwrap();
    file.set_len(5 << 30).unwrap();
    drop(file);
    let metadata = fs::symlink_metadata(&path).unwrap();
    assert_eq!(metadata.len(), 5 << 30);
    let stat = StatData::from_metadata(&metadata);
    assert_eq!(u64::from(stat.size), (5u64 << 30) % (1u64 << 32));
    assert!(stat.matches(&StatData::from_metadata(&fs::symlink_metadata(&path).unwrap())));
    let entry = Entry { stat, mode: 0o100644, oid: vec![0; 20], flags: 9, extended_flags: 0, path: b"large.bin".to_vec() };
    let index = Index { version: 2, hash: HashKind::Sha1, entries: vec![entry], extensions: Vec::new() };
    let reread = Index::parse(&index.to_bytes(), HashKind::Sha1).unwrap();
    assert_eq!(reread.entries[0].stat.size, stat.size);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn stat_data_matches_what_git_recorded() {
    let repo = Repo::new("sha1");
    repo.populate();
    let index = Index::read(&repo.index_path(), repo.hash).unwrap();
    for entry in &index.entries {
        let path = repo.root.join(std::str::from_utf8(&entry.path).unwrap());
        let current = StatData::from_metadata(&fs::symlink_metadata(&path).unwrap());
        assert!(entry.stat.matches(&current), "{}", path.display());
    }
}

#[test]
fn long_paths_round_trip() {
    let long: Vec<u8> = (0..5000).map(|i| b'a' + (i % 26) as u8).collect();
    let index = Index {
        version: 2,
        hash: HashKind::Sha1,
        entries: vec![Entry { stat: StatData::default(), mode: 0o100644, oid: HashKind::Sha1.blob_id(b""), flags: 0, extended_flags: 0, path: long.clone() }],
        extensions: vec![],
    };
    let parsed = Index::parse(&index.to_bytes(), HashKind::Sha1).unwrap();
    assert_eq!(parsed.entries[0].path, long);
    assert_eq!(parsed, index);
}

#[test]
fn blob_id_matches_git_hash_object() {
    let repo = Repo::new("sha1");
    fs::write(repo.root.join("x"), "content\n").unwrap();
    let expected = repo.git(&["hash-object", "x"]);
    assert_eq!(vws_index::hex(&HashKind::Sha1.blob_id(b"content\n")), expected.trim());
    let _ = Path::new("unused");
}
