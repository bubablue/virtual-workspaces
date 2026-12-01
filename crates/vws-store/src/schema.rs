use rusqlite::{Connection, TransactionBehavior};

use crate::StoreError;

const V1: &str = "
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
";

const V2: &str = "
CREATE TABLE repo_config (
    repo_id TEXT PRIMARY KEY NOT NULL REFERENCES repos(id),
    content TEXT NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE template_setup (
    template_id TEXT NOT NULL REFERENCES templates(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    name TEXT NOT NULL,
    status TEXT NOT NULL,
    definition TEXT NOT NULL,
    inputs TEXT NOT NULL,
    tools TEXT NOT NULL,
    ms INTEGER NOT NULL,
    PRIMARY KEY (template_id, position)
) STRICT;

UPDATE templates SET is_current = 0;
ALTER TABLE templates DROP COLUMN include;
ALTER TABLE templates DROP COLUMN dependencies;
ALTER TABLE templates RENAME COLUMN included_paths TO outputs;
ALTER TABLE templates ADD COLUMN config_source TEXT NOT NULL DEFAULT 'none';

ALTER TABLE workspaces DROP COLUMN dependencies;
ALTER TABLE workspaces ADD COLUMN setup TEXT NOT NULL DEFAULT '[]';
";

const V3: &str = "
ALTER TABLE templates ADD COLUMN binary_fixups INTEGER NOT NULL DEFAULT 0;
UPDATE templates SET
    binary_fixups = (SELECT count(*) FROM json_each(templates.fixups) WHERE json_extract(json_each.value, '$.kind') = 'binary'),
    fixups = (SELECT json_group_array(json(json_each.value)) FROM json_each(templates.fixups) WHERE json_extract(json_each.value, '$.kind') <> 'binary');
";

const V4: &str = "
ALTER TABLE repos ADD COLUMN manages_maintenance INTEGER NOT NULL DEFAULT 0;
ALTER TABLE repos ADD COLUMN gc_auto_before TEXT;
";

const MIGRATIONS: &[&str] = &[V1, V2, V3, V4];

pub const LATEST_VERSION: u32 = MIGRATIONS.len() as u32;

fn version(connection: &Connection) -> Result<u32, StoreError> {
    Ok(connection.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

pub(crate) fn migrate(connection: &mut Connection) -> Result<u32, StoreError> {
    let found = version(connection)?;
    if found == LATEST_VERSION {
        return Ok(found);
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let found = version(&transaction)?;
    if found > LATEST_VERSION {
        return Err(StoreError::Newer { found, supported: LATEST_VERSION });
    }
    for (number, script) in MIGRATIONS.iter().enumerate().skip(found as usize) {
        transaction.execute_batch(script)?;
        transaction.pragma_update(None, "user_version", number as u32 + 1)?;
    }
    transaction.commit()?;
    Ok(found)
}
