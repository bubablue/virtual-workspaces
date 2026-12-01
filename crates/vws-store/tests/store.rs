use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use vws_store::{
    ConfigSource, Fingerprint, Fixup, FixupKind, LATEST_VERSION, RepoConfig, RepoRecord, StepStatus, Store, StoreError, TemplateRecord, TemplateStep, TemplateStepStatus,
    WorkspaceRecord, WorkspaceStep,
};

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Scratch {
    root: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("vws-store-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn db(&self) -> PathBuf {
        self.root.join("state.db")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn odd_path(prefix: &str) -> PathBuf {
    let mut bytes = prefix.as_bytes().to_vec();
    bytes.extend_from_slice(b"/caf\xe9 \xff/x");
    PathBuf::from(OsString::from_vec(bytes))
}

fn repo(id: &str, name: &str) -> RepoRecord {
    RepoRecord {
        id: id.into(),
        name: name.into(),
        root: odd_path(&format!("/repos/{name}")),
        common_dir: PathBuf::from(format!("/repos/{name}/.git")),
        object_format: "sha1".into(),
        base: "main".into(),
        added_at: 1_700_000_000,
        manages_maintenance: false,
        gc_auto_before: None,
    }
}

fn template(id: &str, repo_id: &str, base: &str, built_at: u64) -> TemplateRecord {
    TemplateRecord {
        id: id.into(),
        repo_id: repo_id.into(),
        base: base.into(),
        base_ref: format!("refs/remotes/origin/{base}"),
        commit: "a".repeat(40),
        directory: odd_path(&format!("/home/templates/{id}")),
        tree: PathBuf::from(format!("/home/templates/{id}/tree")),
        index: PathBuf::from(format!("/home/templates/{id}/index")),
        config_source: ConfigSource::Committed,
        setup: vec![
            TemplateStep {
                name: "alpha".into(),
                status: TemplateStepStatus::Ran,
                ms: 1234,
                fingerprint: Fingerprint { definition: "d1".into(), inputs: "i1".into(), tools: "t1".into() },
            },
            TemplateStep { name: "beta".into(), status: TemplateStepStatus::Skipped, ms: 0, fingerprint: Fingerprint::default() },
        ],
        outputs: vec!["out/".into()],
        fixups: vec![Fixup { kind: FixupKind::Text, path: "out/shim".into() }, Fixup { kind: FixupKind::Symlink, path: "out/link".into() }],
        binary_fixups: 3,
        entries: 57,
        built_at,
        build_ms: 4321,
        current: true,
    }
}

fn workspace(id: &str, repo_id: &str, branch: &str) -> WorkspaceRecord {
    WorkspaceRecord {
        id: id.into(),
        name: branch.replace('/', "-"),
        repo_id: repo_id.into(),
        template_id: "t1".into(),
        path: odd_path(&format!("/work/{id}")),
        branch: Some(branch.into()),
        from: "refs/remotes/origin/main".into(),
        commit: "c".repeat(40),
        created_at: 1_700_000_100,
        setup: vec![WorkspaceStep { name: "alpha".into(), status: StepStatus::Reused }, WorkspaceStep { name: "beta".into(), status: StepStatus::Rerun }],
    }
}

#[test]
fn a_new_database_is_in_wal_mode_at_the_latest_schema() {
    let scratch = Scratch::new();
    let store = Store::open(scratch.db()).unwrap();
    assert_eq!(store.version().unwrap(), LATEST_VERSION);
    let connection = rusqlite::Connection::open(scratch.db()).unwrap();
    let mode: String = connection.pragma_query_value(None, "journal_mode", |row| row.get(0)).unwrap();
    assert_eq!(mode, "wal");
    let tables: Vec<String> =
        connection.prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name").unwrap().query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect();
    assert_eq!(tables, ["operations", "repo_config", "repos", "template_setup", "templates", "workspaces"]);
}

#[test]
fn records_round_trip_with_non_utf8_paths() {
    let scratch = Scratch::new();
    let store = Store::open(scratch.db()).unwrap();
    let r = repo("r1", "app");
    assert_eq!(store.upsert_repo(&r).unwrap(), r);
    let t = template("t1", "r1", "main", 10);
    store.add_template(&t).unwrap();
    let w = workspace("w1", "r1", "feature/a");
    store.add_workspace(&w).unwrap();

    let reopened = Store::open(scratch.db()).unwrap();
    assert_eq!(reopened.repos().unwrap(), vec![r.clone()]);
    assert_eq!(reopened.repo("app").unwrap(), Some(r.clone()));
    assert_eq!(reopened.repo("r1").unwrap(), Some(r.clone()));
    assert_eq!(reopened.repo_by_common_dir(&r.common_dir).unwrap(), Some(r.clone()));
    assert_eq!(reopened.templates(None).unwrap(), vec![t.clone()]);
    assert_eq!(reopened.current_template("r1", "main").unwrap(), Some(t));
    assert_eq!(reopened.workspaces(Some("r1")).unwrap(), vec![w.clone()]);
    let snapshot = reopened.snapshot().unwrap();
    assert_eq!((snapshot.version, snapshot.repos.len(), snapshot.templates.len(), snapshot.workspaces), (LATEST_VERSION, 1, 1, vec![w]));
}

#[test]
fn registering_a_repository_again_updates_base_and_root_only() {
    let scratch = Scratch::new();
    let store = Store::open(scratch.db()).unwrap();
    let first = repo("r1", "app");
    store.upsert_repo(&first).unwrap();
    let mut again = repo("r1", "renamed");
    again.base = "develop".into();
    again.root = PathBuf::from("/moved/app");
    again.added_at = 1_800_000_000;
    let stored = store.upsert_repo(&again).unwrap();
    assert_eq!(stored, RepoRecord { base: "develop".into(), root: PathBuf::from("/moved/app"), ..first });
    assert_eq!(store.repos().unwrap().len(), 1);
}

#[test]
fn a_new_template_retires_the_current_one_for_the_same_base_only() {
    let scratch = Scratch::new();
    let store = Store::open(scratch.db()).unwrap();
    store.upsert_repo(&repo("r1", "app")).unwrap();
    store.add_template(&template("t1", "r1", "main", 10)).unwrap();
    store.add_template(&template("t2", "r1", "release", 11)).unwrap();
    store.add_template(&template("t3", "r1", "main", 12)).unwrap();
    assert_eq!(store.current_template("r1", "main").unwrap().map(|t| t.id), Some("t3".into()));
    assert_eq!(store.current_template("r1", "release").unwrap().map(|t| t.id), Some("t2".into()));
    assert_eq!(store.old_templates().unwrap().into_iter().map(|t| t.id).collect::<Vec<_>>(), ["t1"]);
    assert_eq!(store.templates(Some("r1")).unwrap().into_iter().map(|t| (t.id, t.current)).collect::<Vec<_>>(), [("t1".into(), false), ("t2".into(), true), ("t3".into(), true)]);
}

#[test]
fn workspaces_are_found_by_id_name_branch_or_path_and_forgotten() {
    let scratch = Scratch::new();
    let store = Store::open(scratch.db()).unwrap();
    store.upsert_repo(&repo("r1", "app")).unwrap();
    store.add_template(&template("t1", "r1", "main", 10)).unwrap();
    let a = workspace("w1", "r1", "feature/a");
    let b = workspace("w2", "r1", "feature/b");
    store.add_workspace(&a).unwrap();
    store.add_workspace(&b).unwrap();
    let ids = |found: Vec<WorkspaceRecord>| found.into_iter().map(|w| w.id).collect::<Vec<_>>();
    assert_eq!(ids(store.find_workspaces("w1", &[]).unwrap()), ["w1"]);
    assert_eq!(ids(store.find_workspaces("feature-b", &[]).unwrap()), ["w2"]);
    assert_eq!(ids(store.find_workspaces("feature/a", &[]).unwrap()), ["w1"]);
    assert_eq!(ids(store.find_workspaces("nothing", &[PathBuf::from("/elsewhere"), b.path.clone()]).unwrap()), ["w2"]);
    assert!(store.find_workspaces("nothing", &[]).unwrap().is_empty());
    let detached = WorkspaceRecord { branch: None, ..workspace("w3", "r1", "unused") };
    store.add_workspace(&detached).unwrap();
    assert_eq!(store.workspace("w3").unwrap().map(|w| w.branch), Some(None));
    assert!(store.find_workspaces("", &[]).unwrap().is_empty());
    store.remove_workspace("w3").unwrap();
    store.remove_workspace("w1").unwrap();
    store.forget(&["t1".into()], &["w2".into()]).unwrap();
    assert!(store.workspaces(None).unwrap().is_empty());
    assert!(store.templates(None).unwrap().is_empty());
    let orphans: u32 = rusqlite::Connection::open(scratch.db()).unwrap().query_row("SELECT count(*) FROM template_setup", [], |row| row.get(0)).unwrap();
    assert_eq!(orphans, 0);
}

#[test]
fn the_local_config_is_set_replaced_and_cleared() {
    let scratch = Scratch::new();
    let store = Store::open(scratch.db()).unwrap();
    store.upsert_repo(&repo("r1", "app")).unwrap();
    assert_eq!(store.repo_config("r1").unwrap(), None);
    let first = RepoConfig { content: "[[setup]]\nname = \"a\"\nrun = \"true\"\n".into(), updated_at: 1 };
    store.set_repo_config("r1", &first).unwrap();
    assert_eq!(store.repo_config("r1").unwrap(), Some(first));
    let second = RepoConfig { content: String::new(), updated_at: 2 };
    store.set_repo_config("r1", &second).unwrap();
    assert_eq!(store.repo_config("r1").unwrap(), Some(second));
    assert!(store.clear_repo_config("r1").unwrap());
    assert!(!store.clear_repo_config("r1").unwrap());
    assert_eq!(store.repo_config("r1").unwrap(), None);
    assert!(store.set_repo_config("unknown", &RepoConfig { content: String::new(), updated_at: 3 }).is_err());
}

#[test]
fn a_database_from_a_newer_vws_is_refused() {
    let scratch = Scratch::new();
    Store::open(scratch.db()).unwrap();
    rusqlite::Connection::open(scratch.db()).unwrap().pragma_update(None, "user_version", LATEST_VERSION + 1).unwrap();
    match Store::open(scratch.db()) {
        Err(StoreError::Newer { found, supported }) => assert_eq!((found, supported), (LATEST_VERSION + 1, LATEST_VERSION)),
        other => panic!("expected a newer-schema error, got {other:?}"),
    }
}

#[test]
fn a_database_written_at_schema_one_is_migrated_and_keeps_its_records() {
    let scratch = Scratch::new();
    rusqlite::Connection::open(scratch.db()).unwrap().execute_batch(include_str!("fixtures/v1.sql")).unwrap();
    let store = Store::open(scratch.db()).unwrap();
    assert_eq!(store.version().unwrap(), LATEST_VERSION);
    let repos = store.repos().unwrap();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].root, PathBuf::from("/tmp/app"));
    assert_eq!(store.current_template("r1", "main").unwrap(), None);
    let retired = store.old_templates().unwrap();
    assert_eq!(retired.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["t-old", "t-new"]);
    let newest = &retired[1];
    assert_eq!(newest.outputs, ["node_modules/"]);
    assert_eq!(newest.fixups, vec![Fixup { kind: FixupKind::Symlink, path: "node_modules/abs".into() }, Fixup { kind: FixupKind::Text, path: "node_modules/.bin/shim".into() }]);
    assert_eq!((newest.binary_fixups, retired[0].binary_fixups, retired[0].fixups.len()), (1, 0, 0));
    assert_eq!((newest.config_source, newest.setup.len(), newest.entries), (ConfigSource::None, 0, 12));
    let workspaces = store.workspaces(None).unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].path, PathBuf::from(OsString::from_vec(b"/tmp/ws\xff/a".to_vec())));
    assert!(workspaces[0].setup.is_empty());
    assert_eq!(store.find_workspaces("feature/a", &[]).unwrap().len(), 1);
    store.upsert_repo(&repos[0]).unwrap();
    store.add_template(&template("t-fresh", "r1", "main", 1_700_000_010)).unwrap();
    assert_eq!(store.current_template("r1", "main").unwrap().map(|t| t.id), Some("t-fresh".into()));
}

#[test]
fn many_threads_opening_and_writing_at_once_all_succeed() {
    let scratch = Scratch::new();
    let db = scratch.db();
    std::thread::scope(|scope| {
        for thread in 0..8 {
            let db = db.clone();
            scope.spawn(move || {
                let store = Store::open(&db).unwrap();
                store.upsert_repo(&repo("r1", "app")).unwrap();
                for item in 0..25 {
                    store.add_workspace(&workspace(&format!("w{thread}-{item}"), "r1", &format!("feature/{thread}-{item}"))).unwrap();
                }
            });
        }
    });
    let store = Store::open(&db).unwrap();
    assert_eq!(store.workspaces(Some("r1")).unwrap().len(), 200);
    assert_eq!(store.repos().unwrap().len(), 1);
}
