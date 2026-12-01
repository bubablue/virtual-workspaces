CREATE TABLE repos (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    root BLOB NOT NULL,
    common_dir BLOB NOT NULL UNIQUE,
    object_format TEXT NOT NULL,
    base TEXT NOT NULL,
    added_at INTEGER NOT NULL
) STRICT;

CREATE TABLE templates (
    id TEXT PRIMARY KEY NOT NULL,
    repo_id TEXT NOT NULL REFERENCES repos(id),
    base TEXT NOT NULL,
    base_ref TEXT NOT NULL,
    commit_id TEXT NOT NULL,
    directory BLOB NOT NULL,
    tree BLOB NOT NULL,
    index_file BLOB NOT NULL,
    include TEXT NOT NULL,
    included_paths TEXT NOT NULL,
    dependencies TEXT NOT NULL,
    fixups TEXT NOT NULL,
    entries INTEGER NOT NULL,
    built_at INTEGER NOT NULL,
    build_ms INTEGER NOT NULL,
    is_current INTEGER NOT NULL
) STRICT;

CREATE INDEX templates_by_base ON templates(repo_id, base, is_current);

CREATE TABLE workspaces (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    repo_id TEXT NOT NULL REFERENCES repos(id),
    template_id TEXT NOT NULL,
    path BLOB NOT NULL,
    branch TEXT NOT NULL,
    from_ref TEXT NOT NULL,
    commit_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    dependencies TEXT NOT NULL
) STRICT;

CREATE INDEX workspaces_by_repo ON workspaces(repo_id);
CREATE INDEX workspaces_by_path ON workspaces(path);

CREATE TABLE operations (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    step TEXT,
    status TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    finished_at INTEGER,
    detail TEXT NOT NULL
) STRICT;

CREATE INDEX operations_unfinished ON operations(id) WHERE finished_at IS NULL;

INSERT INTO repos VALUES ('r1', 'app', X'2f746d702f617070', X'2f746d702f6170702f2e676974', 'sha1', 'main', 1700000000);
INSERT INTO templates VALUES ('t-old', 'r1', 'main', 'refs/remotes/origin/main', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', X'2f686f6d652f74656d706c617465732f7431', X'2f686f6d652f74656d706c617465732f74312f74726565', X'2f686f6d652f74656d706c617465732f74312f696e646578', '["node_modules/"]', '[]', '{"inputs":[],"command":null,"installed":false,"install_ms":0}', '[]', 10, 1700000001, 1200, 0);
INSERT INTO templates VALUES ('t-new', 'r1', 'main', 'refs/remotes/origin/main', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', X'2f686f6d652f74656d706c617465732f7432', X'2f686f6d652f74656d706c617465732f74322f74726565', X'2f686f6d652f74656d706c617465732f74322f696e646578', '["node_modules/"]', '["node_modules/"]', '{"inputs":[{"path":"lock","oid":"cccccccccccccccccccccccccccccccccccccccc"}],"command":["sh","-c","true"],"installed":true,"install_ms":900}', '[{"kind":"symlink","path":"node_modules/abs"},{"kind":"binary","path":"node_modules/addon.node"},{"kind":"text","path":"node_modules/.bin/shim"}]', 12, 1700000002, 1500, 1);
INSERT INTO workspaces VALUES ('w1', 'feature-a', 'r1', 't-new', X'2f746d702f7773ff2f61', 'feature/a', 'refs/remotes/origin/main', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 1700000003, 'reused');
INSERT INTO operations (kind, subject_id, step, status, started_at, finished_at, detail) VALUES ('create', 'w1', 'recorded', 'done', 1700000003, 1700000004, '{}');
PRAGMA user_version = 1;
