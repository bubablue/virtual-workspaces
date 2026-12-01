use std::io::{BufRead, Write};
use std::path::Path;

use serde_json::{Value, json};

use crate::{Backend, absolute, selector};

const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

fn string(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn boolean(description: &str) -> Value {
    json!({ "type": "boolean", "description": description })
}

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({ "name": name, "description": description, "inputSchema": { "type": "object", "properties": properties, "required": required } })
}

fn tools() -> Value {
    json!([
        tool(
            "create",
            "Create a workspace: a Git worktree on a new branch whose files, installed dependencies included, are copy-on-write clones of the repository's template. Returns the create report as JSON.",
            json!({
                "repo": string("Repository id, name or absolute path"),
                "branch": string("New branch name; omit it and give name for a detached workspace"),
                "name": string("Workspace name (default: the folder name)"),
                "from": string("Commit or ref to start from (default: the template's base)"),
                "path": string("Absolute folder for the workspace (default: <repo>.worktrees/<branch> next to the repository)"),
                "base": string("Base branch whose template to use"),
                "setup": boolean("Rerun setup steps whose inputs changed (default true)"),
                "track": boolean("Make the branch track a remote-tracking start point (default true)"),
                "run_hooks": boolean("Run the post-checkout hook afterwards (default false)"),
                "submodules": boolean("Initialize submodules in the workspace (default false)"),
                "seed_caches": boolean("Clone the build caches listed in the repository's setup config from the main checkout (default false)"),
                "seed_cache_from": string("Absolute path of the worktree to clone the build caches from instead of the main checkout"),
                "refresh_after": { "type": "integer", "minimum": 0, "description": "Refresh the template first when its base moved at least this many commits" }
            }),
            &["repo"],
        ),
        tool("list", "List workspaces, optionally for one repository. Returns JSON.", json!({ "repo": string("Repository id, name or absolute path") }), &[]),
        tool(
            "inspect",
            "Show a workspace's branch, HEAD, number of changed paths and real disk use. Returns JSON.",
            json!({ "workspace": string("Workspace id, name, branch or absolute path"), "usage": boolean("Measure disk use (default true)") }),
            &["workspace"],
        ),
        tool(
            "fork",
            "Copy a workspace, staged, unstaged and untracked changes included, onto a new branch at the same commit. Returns JSON.",
            json!({
                "workspace": string("Workspace id, name, branch or absolute path"),
                "branch": string("New branch for the copy"),
                "path": string("Absolute folder for the copy"),
                "name": string("Name for the copy")
            }),
            &["workspace", "branch"],
        ),
        tool(
            "remove",
            "Remove a workspace. Refuses when it has uncommitted changes or commits on no other branch, unless force is true. Returns JSON.",
            json!({
                "workspace": string("Workspace id, name, branch or absolute path"),
                "force": boolean("Discard uncommitted changes and unpushed commits"),
                "delete_branch": boolean("Also delete the branch (only if merged, unless force)")
            }),
            &["workspace"],
        ),
        tool("usage", "Measure a folder's logical size and its private (unshared) bytes. Returns JSON.", json!({ "path": string("Absolute folder to measure") }), &["path"]),
    ])
}

fn normalize(arguments: &mut Value, selectors: &[&str], paths: &[&str]) {
    let Some(fields) = arguments.as_object_mut() else { return };
    for key in selectors {
        if let Some(Value::String(text)) = fields.get_mut(*key) {
            *text = selector(text);
        }
    }
    for key in paths {
        if let Some(Value::String(text)) = fields.get_mut(*key) {
            *text = absolute(Path::new(text)).to_string_lossy().into_owned();
        }
    }
}

fn call_tool(backend: &mut Backend, params: &Value) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
    let mut arguments = params.get("arguments").cloned().filter(Value::is_object).unwrap_or_else(|| json!({}));
    let method = match name {
        "create" => {
            normalize(&mut arguments, &["repo"], &["path", "seed_cache_from"]);
            "create"
        }
        "list" => {
            normalize(&mut arguments, &["repo"], &[]);
            "list"
        }
        "inspect" | "remove" => {
            normalize(&mut arguments, &["workspace"], &[]);
            name
        }
        "fork" => {
            normalize(&mut arguments, &["workspace"], &["path"]);
            "fork"
        }
        "usage" => {
            normalize(&mut arguments, &[], &["path"]);
            "usage"
        }
        other => return json!({ "content": [{ "type": "text", "text": format!("unknown tool {other}") }], "isError": true }),
    };
    match backend.call::<Value>(method, arguments) {
        Ok((value, _)) => json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(&value).unwrap_or_default() }], "isError": false }),
        Err(error) => json!({ "content": [{ "type": "text", "text": format!("error {}: {error}", error.exit_code()) }], "isError": true }),
    }
}

fn negotiate(params: &Value) -> &'static str {
    let requested = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
    PROTOCOL_VERSIONS.into_iter().find(|version| *version == requested).unwrap_or(PROTOCOL_VERSIONS[0])
}

fn write(stdout: &mut impl Write, message: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(message).unwrap_or_default();
    line.push(b'\n');
    stdout.write_all(&line)?;
    stdout.flush()
}

pub(crate) fn serve(backend: &mut Backend) -> vws_core::Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.map_err(vws_core::Error::io("reading an MCP request"))?;
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(error) => {
                let reply = json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": format!("parse error: {error}") } });
                write(&mut stdout, &reply).map_err(vws_core::Error::io("writing an MCP reply"))?;
                continue;
            }
        };
        let Some(id) = message.get("id").cloned() else { continue };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let outcome = match message.get("method").and_then(Value::as_str).unwrap_or_default() {
            "initialize" => Ok(json!({
                "protocolVersion": negotiate(&params),
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "vws", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "vws creates isolated Git workspaces whose files and dependencies are copy-on-write clones. Create one workspace per task, work and commit inside its path, then remove it."
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => Ok(call_tool(backend, &params)),
            other => Err(json!({ "code": -32601, "message": format!("method not found: {other}") })),
        };
        let reply = match outcome {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
        };
        write(&mut stdout, &reply).map_err(vws_core::Error::io("writing an MCP reply"))?;
    }
    Ok(())
}
