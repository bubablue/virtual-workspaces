#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use vws_core::{CreateRequest, Engine, TemplateOptions};

const CREATES: usize = 20;
const AGENTS: usize = 4;
const CONFIG: &str = "[[setup]]\nname = \"out\"\nrun = \"mkdir -p out && echo made > out/file\"\ninputs = [\"deps.txt\"]\n";

fn git_output(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Agent")
        .env("GIT_AUTHOR_EMAIL", "agent@example.com")
        .env("GIT_COMMITTER_NAME", "Agent")
        .env("GIT_COMMITTER_EMAIL", "agent@example.com")
        .output()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = git_output(dir, args);
    assert!(output.status.success(), "git {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim_end().to_string()
}

#[test]
fn twenty_parallel_creates_succeed_while_agents_commit_and_fetch() {
    let root = std::env::temp_dir().join(format!("vws-stress-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let origin = root.join("origin.git");
    let repo = root.join("app");
    git(&root, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
    git(&root, &["clone", "-q", origin.to_str().unwrap(), repo.to_str().unwrap()]);
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join(".gitignore"), "out/\n").unwrap();
    fs::write(repo.join(".vws.toml"), CONFIG).unwrap();
    fs::write(repo.join("deps.txt"), "1\n").unwrap();
    for i in 0..40 {
        fs::write(repo.join(format!("src/f{i:02}.txt")), format!("{i}\n")).unwrap();
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    git(&repo, &["push", "-q", "origin", "HEAD:main"]);
    git(&repo, &["remote", "set-head", "origin", "main"]);
    git(&repo, &["config", "gc.auto", "1"]);
    git(&repo, &["config", "gc.autoPackLimit", "1"]);
    git(&repo, &["config", "gc.autoDetach", "false"]);

    let engine = Engine::open(Some(root.join("home"))).unwrap();
    engine.build_template(repo.to_str().unwrap(), TemplateOptions::default()).unwrap();
    let agents: Vec<PathBuf> = (0..AGENTS)
        .map(|k| {
            let mut request = CreateRequest::new(repo.to_string_lossy(), format!("agent/{k}"));
            request.path = Some(root.join("agents").join(k.to_string()));
            engine.create_workspace(request).unwrap().workspace.path
        })
        .collect();

    let stop = Arc::new(AtomicBool::new(false));
    let (agent_failures, reports) = std::thread::scope(|scope| {
        let agent_handles: Vec<_> = agents
            .iter()
            .enumerate()
            .map(|(k, path)| {
                let stop = stop.clone();
                scope.spawn(move || {
                    let mut failures = Vec::new();
                    let mut retried_fetches = 0;
                    let mut round = 0;
                    while !stop.load(Ordering::Relaxed) || round < 3 {
                        fs::write(path.join(format!("agent-{k}.txt")), format!("round {round}\n")).unwrap();
                        let own = format!("agent-{k}");
                        for args in [
                            vec!["add", "-A"],
                            vec!["commit", "-q", "-m", "agent work"],
                            vec!["push", "-q", "-u", "origin", &format!("HEAD:refs/heads/{own}")],
                            vec!["fetch", "-q", "origin", "main", &own],
                        ] {
                            let mut output = git_output(path, &args);
                            if !output.status.success() && args[0] == "fetch" {
                                retried_fetches += 1;
                                output = git_output(path, &args);
                            }
                            if !output.status.success() {
                                failures.push(format!("agent {k} git {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim()));
                            }
                        }
                        round += 1;
                    }
                    (failures, round, retried_fetches)
                })
            })
            .collect();
        let create_handles: Vec<_> = (0..CREATES)
            .map(|i| {
                let engine = engine.clone();
                let mut request = CreateRequest::new(repo.to_string_lossy(), format!("stress/{i}"));
                request.path = Some(root.join("stress").join(i.to_string()));
                request.from = Some("origin/main".into());
                scope.spawn(move || engine.create_workspace(request))
            })
            .collect();
        let reports: Vec<_> = create_handles.into_iter().map(|handle| handle.join().unwrap()).collect();
        stop.store(true, Ordering::Relaxed);
        let agent_results: Vec<_> = agent_handles.into_iter().map(|handle| handle.join().unwrap()).collect();
        let rounds: usize = agent_results.iter().map(|(_, rounds, _)| rounds).sum();
        let retried: usize = agent_results.iter().map(|(_, _, retried)| retried).sum();
        eprintln!("agents ran {rounds} rounds of add, commit, push and fetch during the creates; {retried} fetches needed a second try");
        (agent_results.into_iter().flat_map(|(failures, _, _)| failures).collect::<Vec<_>>(), reports)
    });

    let failed: Vec<String> = reports.iter().filter_map(|report| report.as_ref().err().map(|error| error.to_string())).collect();
    assert!(failed.is_empty(), "{} of {CREATES} creates failed:\n{}", failed.len(), failed.join("\n"));
    for report in reports.into_iter().map(Result::unwrap) {
        let path = &report.workspace.path;
        assert_eq!(git(path, &["status", "--porcelain"]), "", "{}", path.display());
        assert_eq!(git(path, &["rev-parse", "--abbrev-ref", "@{upstream}"]), "origin/main", "{}", path.display());
    }
    assert!(agent_failures.is_empty(), "agent commands failed:\n{}", agent_failures.join("\n"));
    assert_eq!(engine.workspaces(None).unwrap().len(), CREATES + AGENTS);
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), CREATES + AGENTS + 1);
    git(&repo, &["fsck", "--no-dangling", "--no-progress"]);
    let _ = fs::remove_dir_all(&root);
}
