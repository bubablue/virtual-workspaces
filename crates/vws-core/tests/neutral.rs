use std::fs;
use std::path::{Path, PathBuf};

const ECOSYSTEM_WORDS: &[&str] = &["node_modules", "pnpm", "yarn", "npm", "lockfile", "husky", "package.json", "cargo build", "uv sync", ".venv", "pip install"];

fn files(directory: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files(&path, found);
        } else {
            found.push(path);
        }
    }
}

#[test]
fn engine_sources_and_bench_scripts_name_no_ecosystem() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
    let mut checked = Vec::new();
    for crate_dir in fs::read_dir(workspace.join("crates")).unwrap() {
        let source = crate_dir.unwrap().path().join("src");
        if source.is_dir() {
            files(&source, &mut checked);
        }
    }
    let bench = workspace.join("bench");
    if bench.is_dir() {
        files(&bench, &mut checked);
    }
    assert!(checked.len() > 10, "{checked:?}");
    let mut hits = Vec::new();
    for path in &checked {
        let text = fs::read_to_string(path).unwrap().to_lowercase();
        for (number, line) in text.lines().enumerate() {
            for word in ECOSYSTEM_WORDS {
                if line.contains(word) {
                    hits.push(format!("{}:{}: {word}", path.strip_prefix(&workspace).unwrap().display(), number + 1));
                }
            }
        }
    }
    assert!(hits.is_empty(), "ecosystem-specific names in engine code:\n{}", hits.join("\n"));
}
