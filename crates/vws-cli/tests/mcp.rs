#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

fn git(dir: &Path, args: &[&str]) {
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
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

struct Session {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Session {
    fn start(home: &Path, cwd: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_vws"))
            .args(["--home", home.to_str().unwrap(), "--no-daemon", "mcp"])
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("VWS_HOME")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, stdout, next: 1 }
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap_or_else(|error| panic!("{error}: {line}"));
        assert_eq!((reply["jsonrpc"].as_str(), reply["id"].as_u64()), (Some("2.0"), Some(id)), "{reply}");
        reply
    }

    fn tool(&mut self, name: &str, arguments: Value) -> (bool, Value) {
        let reply = self.request("tools/call", json!({ "name": name, "arguments": arguments }));
        let result = &reply["result"];
        let text = result["content"][0]["text"].as_str().unwrap().to_string();
        let is_error = result["isError"].as_bool().unwrap();
        (is_error, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn an_mcp_client_creates_inspects_forks_and_removes_a_workspace() {
    let root = std::env::temp_dir().join(format!("vws-mcp-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let root: PathBuf = root.canonicalize().unwrap();
    let repo = root.join("app");
    git(&root, &["init", "-q", "-b", "main", repo.to_str().unwrap()]);
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);

    let mut session = Session::start(&root.join("home"), &root);
    let initialized = session.request("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } }));
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(initialized["result"]["serverInfo"]["name"], "vws");
    assert!(initialized["result"]["capabilities"]["tools"].is_object());
    session.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    let listed = session.request("tools/list", json!({}));
    let names: Vec<&str> = listed["result"]["tools"].as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["create", "list", "inspect", "fork", "remove", "usage"]);

    let (failed, created) = session.tool("create", json!({ "repo": "app", "branch": "agent/task", "path": "ws/task" }));
    assert!(!failed, "{created}");
    let path = root.join("ws/task");
    assert_eq!(created["workspace"]["path"].as_str(), Some(path.to_str().unwrap()));
    assert!(path.join("README.md").is_file());

    let (_, inspected) = session.tool("inspect", json!({ "workspace": "agent/task" }));
    assert_eq!((inspected["branch"].as_str(), inspected["changed_paths"].as_u64()), (Some("agent/task"), Some(0)));
    fs::write(path.join("work.txt"), "in progress\n").unwrap();
    let (_, forked) = session.tool("fork", json!({ "workspace": "agent/task", "branch": "agent/task-2", "path": root.join("ws/task-2") }));
    assert!(root.join("ws/task-2/work.txt").is_file(), "{forked}");
    let (_, listed) = session.tool("list", json!({}));
    assert_eq!(listed.as_array().unwrap().len(), 2);

    let (refused, message) = session.tool("remove", json!({ "workspace": "agent/task" }));
    assert!(refused, "{message}");
    assert!(message.as_str().unwrap().starts_with("error 4"), "{message}");
    let (failed, removed) = session.tool("remove", json!({ "workspace": "agent/task", "force": true, "delete_branch": true }));
    assert!(!failed && removed["branch_deleted"] == true, "{removed}");
    assert!(!path.exists());
    let (_, usage) = session.tool("usage", json!({ "path": root.join("ws/task-2") }));
    assert!(usage["files"].as_u64().unwrap() >= 2, "{usage}");

    let unknown = session.request("resources/list", json!({}));
    assert_eq!(unknown["error"]["code"], -32601);
    let (bad, _) = session.tool("explode", json!({}));
    assert!(bad);
    drop(session);
    let _ = fs::remove_dir_all(&root);
}
