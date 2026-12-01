use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use vws_index::{HashKind, Index, IndexError};

fn git(repo: &Path, index: Option<&Path>, args: &[&str]) -> String {
    let mut command = Command::new("git");
    command.arg("--no-optional-locks").args(args).current_dir(repo).env("GIT_CONFIG_NOSYSTEM", "1").env("LC_ALL", "C");
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "git {args:?} in {}: {}", repo.display(), String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn rewrite(original: &Index, portable: bool, destination: &Path) {
    let mut copy = original.clone();
    if portable {
        copy.retain_portable_extensions().unwrap();
    }
    let _ = fs::remove_file(destination);
    copy.write_locked(destination).unwrap();
}

#[test]
#[ignore = "needs VWS_INDEX_CORPUS=<repo>:<repo>:… pointing at real checkouts or clones"]
fn real_indexes_survive_a_read_and_rewrite() {
    let corpus = std::env::var("VWS_INDEX_CORPUS").expect("set VWS_INDEX_CORPUS to a colon-separated list of repositories");
    let scratch = std::env::temp_dir().join(format!("vws-index-corpus-{}", std::process::id()));
    fs::create_dir_all(&scratch).unwrap();
    let mut checked = 0;
    for (number, repo) in corpus.split(':').filter(|item| !item.is_empty()).map(PathBuf::from).enumerate() {
        let index_path = PathBuf::from(git(&repo, None, &["rev-parse", "--path-format=absolute", "--git-path", "index"]).trim());
        let format = git(&repo, None, &["rev-parse", "--show-object-format"]);
        let hash = HashKind::from_object_format(format.trim()).unwrap();
        let original = scratch.join(format!("{number}-original"));
        fs::copy(&index_path, &original).unwrap();
        let index = match Index::read(&original, hash) {
            Ok(index) => index,
            Err(IndexError::RequiredExtension(name)) => {
                eprintln!("{}: skipped, the index uses the required extension {name}", repo.display());
                continue;
            }
            Err(error) => panic!("{}: {error}", repo.display()),
        };
        let expected = git(&repo, Some(&original), &["ls-files", "--stage", "--debug"]);
        for portable in [false, true] {
            let rewritten = scratch.join(format!("{number}-rewritten-{portable}"));
            rewrite(&index, portable, &rewritten);
            let actual = git(&repo, Some(&rewritten), &["ls-files", "--stage", "--debug"]);
            assert!(expected == actual, "{}: ls-files --stage --debug differs after rewriting (portable: {portable})", repo.display());
            let reread = Index::read(&rewritten, hash).unwrap();
            assert_eq!(reread.entries.len(), index.entries.len(), "{}", repo.display());
        }
        let extensions: Vec<String> = index.extensions.iter().map(|extension| extension.name()).collect();
        eprintln!("{}: version {}, {} entries, extensions {:?}: ok", repo.display(), index.version, index.entries.len(), extensions);
        checked += 1;
    }
    let _ = fs::remove_dir_all(&scratch);
    assert!(checked > 0, "no repository in VWS_INDEX_CORPUS could be checked");
}
