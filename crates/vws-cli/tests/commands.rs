#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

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

fn vws(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_vws"))
        .arg("--home")
        .arg(home)
        .arg("--no-daemon")
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("VWS_HOME")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn json(home: &Path, args: &[&str]) -> (bool, Value) {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    let output = vws(home, &all);
    (output.status.success(), serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stdout))))
}

fn statuses(report: &Value) -> Vec<(String, String)> {
    report["checks"].as_array().unwrap().iter().map(|check| (check["name"].as_str().unwrap().to_string(), check["status"].as_str().unwrap().to_string())).collect()
}

#[test]
fn usage_and_probe_leave_no_state_behind() {
    let root: PathBuf = std::env::temp_dir().join(format!("vws-readonly-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("data")).unwrap();
    let root = root.canonicalize().unwrap();
    fs::write(root.join("data/file.txt"), "content\n").unwrap();
    let home = root.join("home");
    let (measured, usage) = json(&home, &["usage", root.join("data").to_str().unwrap()]);
    assert!(measured && usage["files"] == 1, "{usage}");
    let (probed, probe) = json(&home, &["probe", root.join("data").to_str().unwrap()]);
    assert!(probed && probe["clone_supported"] == true && probe["same_volume_as_templates"] == true, "{probe}");
    assert!(!home.exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn doctor_open_and_template_usage_report_what_they_find() {
    let root: PathBuf = std::env::temp_dir().join(format!("vws-commands-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let repo = root.join("app");
    git(&root, &["init", "-q", "-b", "main", repo.to_str().unwrap()]);
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    let home = root.join("home");
    let path = root.join("work space");
    assert!(vws(&home, &["create", repo.to_str().unwrap(), "feature/x", "--path", path.to_str().unwrap()]).status.success());

    let (healthy, report) = json(&home, &["doctor"]);
    assert!(healthy, "{report}");
    let found = statuses(&report);
    for name in ["git", "filesystem", "backups", "repo app", "workspaces", "trash", "operations"] {
        assert!(found.iter().any(|(check, _)| check == name), "{name} missing from {found:?}");
    }
    assert!(found.iter().filter(|(name, _)| name != "backups" && name != "git").all(|(_, status)| status == "ok"), "{found:?}");
    assert!(found.contains(&("git".into(), "ok".into())) || found.contains(&("git".into(), "warn".into())), "{found:?}");

    let (desktop_command, finder_command): (&[&str], &[&str]) =
        if cfg!(target_os = "macos") { (&["open", "-a", "GitHub Desktop"], &["open"]) } else { (&["github-desktop"], &["xdg-open"]) };
    let (_, desktop) = json(&home, &["open", "feature/x", "--app", "desktop", "--print"]);
    assert_eq!(desktop["command"], serde_json::json!([desktop_command, &[path.to_str().unwrap()]].concat()));
    let (_, finder) = json(&home, &["open", "feature/x", "--print"]);
    assert_eq!(finder["command"], serde_json::json!([finder_command, &[path.to_str().unwrap()]].concat()));

    let (_, plain) = json(&home, &["template", "list"]);
    assert!(plain[0].get("usage").is_none(), "{plain}");
    let (_, measured) = json(&home, &["template", "list", "--usage"]);
    assert!(measured[0]["usage"]["logical_bytes"].as_u64().unwrap() > 0, "{measured}");
    assert_eq!(measured[0]["id"], plain[0]["id"]);

    fs::remove_dir_all(&path).unwrap();
    let (_, warned) = json(&home, &["doctor"]);
    assert!(statuses(&warned).contains(&("workspaces".into(), "warn".into())), "{warned}");
    fs::rename(&repo, root.join("moved")).unwrap();
    let (healthy, failed) = json(&home, &["doctor"]);
    assert!(!healthy);
    assert!(statuses(&failed).contains(&("repo app".into(), "fail".into())), "{failed}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn the_daemon_prints_a_systemd_user_unit() {
    let home = std::env::temp_dir().join(format!("vws-unit-{}", std::process::id())).join("home 100%");
    let output = vws(&home, &["daemon", "--systemd-unit"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let unit = String::from_utf8_lossy(&output.stdout);
    let exec = format!("ExecStart=\"{}\" --home \"{}\" daemon", env!("CARGO_BIN_EXE_vws"), home.display().to_string().replace('%', "%%"));
    assert!(unit.contains(&exec), "{unit}");
    assert!(unit.contains("Restart=always") && unit.contains("WantedBy=default.target"), "{unit}");
    assert!(!home.exists());

    let output = vws(&home, &["daemon", "--systemd-unit", "--background-refresh", "--refresh-templates-every", "60"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let unit = String::from_utf8_lossy(&output.stdout);
    assert!(unit.contains(&format!("{exec} \"--background-refresh\" \"--refresh-templates-every\" \"60\"\n")), "{unit}");
    let output = vws(&home, &["daemon", "--launchd-plist", "--background-refresh", "--fetch-every", "0"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let plist = String::from_utf8_lossy(&output.stdout);
    assert!(
        plist.contains("<string>daemon</string>\n    <string>--background-refresh</string>\n    <string>--fetch-every</string>\n    <string>0</string>\n  </array>"),
        "{plist}"
    );
    assert!(!home.exists());
}
