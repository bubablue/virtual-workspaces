use std::ffi::OsString;
use std::fs::OpenOptions;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::types::{ToSql, Type};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::StoreError;
use crate::records::{ConfigSource, Fingerprint, Operation, RepoConfig, RepoRecord, State, TemplateRecord, TemplateStep, TemplateStepStatus, WorkspaceRecord};
use crate::schema::{self, LATEST_VERSION};

const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

const REPO_COLUMNS: &str = "id, name, root, common_dir, object_format, base, added_at, manages_maintenance, gc_auto_before";
const TEMPLATE_COLUMNS: &str =
    "id, repo_id, base, base_ref, commit_id, directory, tree, index_file, config_source, outputs, fixups, binary_fixups, entries, built_at, build_ms, is_current";
const WORKSPACE_COLUMNS: &str = "id, name, repo_id, template_id, path, branch, from_ref, commit_id, created_at, setup";
const STEP_COLUMNS: &str = "name, status, definition, inputs, tools, ms";
const OPERATION_COLUMNS: &str = "id, kind, subject_id, step, status, started_at, finished_at, detail";

pub const RUNNING: &str = "running";

fn blob(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

fn path_at(row: &Row, index: usize) -> rusqlite::Result<PathBuf> {
    Ok(PathBuf::from(OsString::from_vec(row.get::<_, Vec<u8>>(index)?)))
}

fn invalid(index: usize, message: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, Type::Text, message.into())
}

fn json_at<T: DeserializeOwned>(row: &Row, index: usize) -> rusqlite::Result<T> {
    let text: String = row.get(index)?;
    serde_json::from_str(&text).map_err(|error| invalid(index, error.to_string()))
}

fn json<T: Serialize>(value: &T) -> Result<String, StoreError> {
    Ok(serde_json::to_string(value)?)
}

fn repo_row(row: &Row) -> rusqlite::Result<RepoRecord> {
    Ok(RepoRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        root: path_at(row, 2)?,
        common_dir: path_at(row, 3)?,
        object_format: row.get(4)?,
        base: row.get(5)?,
        added_at: row.get(6)?,
        manages_maintenance: row.get(7)?,
        gc_auto_before: row.get(8)?,
    })
}

fn template_row(row: &Row) -> rusqlite::Result<TemplateRecord> {
    let source: String = row.get(8)?;
    Ok(TemplateRecord {
        id: row.get(0)?,
        repo_id: row.get(1)?,
        base: row.get(2)?,
        base_ref: row.get(3)?,
        commit: row.get(4)?,
        directory: path_at(row, 5)?,
        tree: path_at(row, 6)?,
        index: path_at(row, 7)?,
        config_source: ConfigSource::parse(&source).ok_or_else(|| invalid(8, format!("unknown config source {source}")))?,
        setup: Vec::new(),
        outputs: json_at(row, 9)?,
        fixups: json_at(row, 10)?,
        binary_fixups: row.get(11)?,
        entries: row.get(12)?,
        built_at: row.get(13)?,
        build_ms: row.get(14)?,
        current: row.get(15)?,
    })
}

fn step_row(row: &Row) -> rusqlite::Result<TemplateStep> {
    let status: String = row.get(1)?;
    Ok(TemplateStep {
        name: row.get(0)?,
        status: TemplateStepStatus::parse(&status).ok_or_else(|| invalid(1, format!("unknown setup status {status}")))?,
        fingerprint: Fingerprint { definition: row.get(2)?, inputs: row.get(3)?, tools: row.get(4)? },
        ms: row.get(5)?,
    })
}

fn workspace_row(row: &Row) -> rusqlite::Result<WorkspaceRecord> {
    Ok(WorkspaceRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        repo_id: row.get(2)?,
        template_id: row.get(3)?,
        path: path_at(row, 4)?,
        branch: Some(row.get::<_, String>(5)?).filter(|branch| !branch.is_empty()),
        from: row.get(6)?,
        commit: row.get(7)?,
        created_at: row.get(8)?,
        setup: json_at(row, 9)?,
    })
}

fn operation_row(row: &Row) -> rusqlite::Result<Operation> {
    Ok(Operation {
        id: row.get(0)?,
        kind: row.get(1)?,
        subject_id: row.get(2)?,
        step: row.get(3)?,
        status: row.get(4)?,
        started_at: row.get(5)?,
        finished_at: row.get(6)?,
        detail: json_at(row, 7)?,
    })
}

fn finish(tx: &Transaction, id: i64, step: Option<&str>, status: &str, finished_at: u64) -> Result<(), StoreError> {
    let changed =
        tx.execute("UPDATE operations SET step = coalesce(?2, step), status = ?3, finished_at = ?4 WHERE id = ?1 AND finished_at IS NULL", params![id, step, status, finished_at])?;
    if changed == 0 {
        return Err(StoreError::Operation(id));
    }
    Ok(())
}

fn rows<T>(connection: &Connection, sql: &str, params: &[&dyn ToSql], map: fn(&Row) -> rusqlite::Result<T>) -> Result<Vec<T>, StoreError> {
    let mut statement = connection.prepare(sql)?;
    let found = statement.query_map(params, map)?.collect::<rusqlite::Result<Vec<T>>>()?;
    Ok(found)
}

#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let store = Self { path: path.into() };
        let mut lock_path = store.path.clone().into_os_string();
        lock_path.push(".lock");
        let lock = OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path).map_err(StoreError::Io)?;
        lock.lock().map_err(StoreError::Io)?;
        let mut connection = store.connect()?;
        let mode: String = connection.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(StoreError::JournalMode(mode));
        }
        schema::migrate(&mut connection)?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn version(&self) -> Result<u32, StoreError> {
        Ok(self.connect()?.pragma_query_value(None, "user_version", |row| row.get(0))?)
    }

    fn connect(&self) -> Result<Connection, StoreError> {
        let connection = Connection::open(&self.path)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        connection.pragma_update(None, "foreign_keys", true)?;
        Ok(connection)
    }

    fn write<T>(&self, change: impl FnOnce(&Transaction) -> Result<T, StoreError>) -> Result<T, StoreError> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = change(&transaction)?;
        transaction.commit()?;
        Ok(value)
    }

    fn query<T>(&self, sql: &str, params: &[&dyn ToSql], map: fn(&Row) -> rusqlite::Result<T>) -> Result<Vec<T>, StoreError> {
        rows(&self.connect()?, sql, params, map)
    }

    fn query_one<T>(&self, sql: &str, params: &[&dyn ToSql], map: fn(&Row) -> rusqlite::Result<T>) -> Result<Option<T>, StoreError> {
        Ok(self.connect()?.query_row(sql, params, map).optional()?)
    }

    pub fn upsert_repo(&self, record: &RepoRecord) -> Result<RepoRecord, StoreError> {
        self.write(|tx| {
            let updated = tx.execute("UPDATE repos SET base = ?2, root = ?3 WHERE id = ?1", params![record.id, record.base, blob(&record.root)])?;
            if updated == 0 {
                tx.execute(
                    &format!("INSERT INTO repos ({REPO_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"),
                    params![
                        record.id,
                        record.name,
                        blob(&record.root),
                        blob(&record.common_dir),
                        record.object_format,
                        record.base,
                        record.added_at,
                        record.manages_maintenance,
                        record.gc_auto_before
                    ],
                )?;
            }
            Ok(tx.query_row(&format!("SELECT {REPO_COLUMNS} FROM repos WHERE id = ?1"), [&record.id], repo_row)?)
        })
    }

    pub fn repos(&self) -> Result<Vec<RepoRecord>, StoreError> {
        self.query(&format!("SELECT {REPO_COLUMNS} FROM repos ORDER BY rowid"), &[], repo_row)
    }

    pub fn repo(&self, id_or_name: &str) -> Result<Option<RepoRecord>, StoreError> {
        self.query_one(&format!("SELECT {REPO_COLUMNS} FROM repos WHERE id = ?1 OR name = ?1 ORDER BY rowid LIMIT 1"), &[&id_or_name], repo_row)
    }

    pub fn repo_by_common_dir(&self, common_dir: &Path) -> Result<Option<RepoRecord>, StoreError> {
        self.query_one(&format!("SELECT {REPO_COLUMNS} FROM repos WHERE common_dir = ?1"), &[&blob(common_dir)], repo_row)
    }

    pub fn set_maintenance(&self, repo_id: &str, manages: bool, gc_auto_before: Option<&str>) -> Result<(), StoreError> {
        self.write(|tx| {
            tx.execute("UPDATE repos SET manages_maintenance = ?2, gc_auto_before = ?3 WHERE id = ?1", params![repo_id, manages, gc_auto_before])?;
            Ok(())
        })
    }

    pub fn remove_repo(&self, repo_id: &str) -> Result<(), StoreError> {
        self.write(|tx| {
            tx.execute("DELETE FROM templates WHERE repo_id = ?1", [repo_id])?;
            tx.execute("DELETE FROM repo_config WHERE repo_id = ?1", [repo_id])?;
            tx.execute("DELETE FROM repos WHERE id = ?1", [repo_id])?;
            Ok(())
        })
    }

    pub fn repo_config(&self, repo_id: &str) -> Result<Option<RepoConfig>, StoreError> {
        self.query_one("SELECT content, updated_at FROM repo_config WHERE repo_id = ?1", &[&repo_id], |row| Ok(RepoConfig { content: row.get(0)?, updated_at: row.get(1)? }))
    }

    pub fn set_repo_config(&self, repo_id: &str, config: &RepoConfig) -> Result<(), StoreError> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO repo_config (repo_id, content, updated_at) VALUES (?1, ?2, ?3) ON CONFLICT (repo_id) DO UPDATE SET content = excluded.content, updated_at = excluded.updated_at",
                params![repo_id, config.content, config.updated_at],
            )?;
            Ok(())
        })
    }

    pub fn clear_repo_config(&self, repo_id: &str) -> Result<bool, StoreError> {
        self.write(|tx| Ok(tx.execute("DELETE FROM repo_config WHERE repo_id = ?1", [repo_id])? > 0))
    }

    pub fn add_template(&self, record: &TemplateRecord) -> Result<(), StoreError> {
        self.add_template_and_finish(record, None)
    }

    pub fn add_template_and_finish(&self, record: &TemplateRecord, operation: Option<(i64, &str, u64)>) -> Result<(), StoreError> {
        let (outputs, fixups) = (json(&record.outputs)?, json(&record.fixups)?);
        self.write(|tx| {
            if let Some((id, step, finished_at)) = operation {
                finish(tx, id, Some(step), "done", finished_at)?;
            }
            tx.execute("UPDATE templates SET is_current = 0 WHERE repo_id = ?1 AND base = ?2", params![record.repo_id, record.base])?;
            tx.execute(
                &format!("INSERT INTO templates ({TEMPLATE_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)"),
                params![
                    record.id,
                    record.repo_id,
                    record.base,
                    record.base_ref,
                    record.commit,
                    blob(&record.directory),
                    blob(&record.tree),
                    blob(&record.index),
                    record.config_source.as_str(),
                    outputs,
                    fixups,
                    record.binary_fixups,
                    record.entries,
                    record.built_at,
                    record.build_ms,
                    record.current
                ],
            )?;
            for (position, step) in record.setup.iter().enumerate() {
                tx.execute(
                    &format!("INSERT INTO template_setup (template_id, position, {STEP_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"),
                    params![record.id, position, step.name, step.status.as_str(), step.fingerprint.definition, step.fingerprint.inputs, step.fingerprint.tools, step.ms],
                )?;
            }
            Ok(())
        })
    }

    fn templates_matching(&self, condition: &str, params: &[&dyn ToSql]) -> Result<Vec<TemplateRecord>, StoreError> {
        let connection = self.connect()?;
        let mut templates = rows(&connection, &format!("SELECT {TEMPLATE_COLUMNS} FROM templates WHERE {condition}"), params, template_row)?;
        for template in &mut templates {
            template.setup = rows(&connection, &format!("SELECT {STEP_COLUMNS} FROM template_setup WHERE template_id = ?1 ORDER BY position"), &[&template.id], step_row)?;
        }
        Ok(templates)
    }

    pub fn templates(&self, repo_id: Option<&str>) -> Result<Vec<TemplateRecord>, StoreError> {
        self.templates_matching("?1 IS NULL OR repo_id = ?1 ORDER BY rowid", &[&repo_id])
    }

    pub fn old_templates(&self) -> Result<Vec<TemplateRecord>, StoreError> {
        self.templates_matching("is_current = 0 ORDER BY rowid", &[])
    }

    pub fn current_template(&self, repo_id: &str, base: &str) -> Result<Option<TemplateRecord>, StoreError> {
        Ok(self.templates_matching("repo_id = ?1 AND base = ?2 AND is_current = 1 ORDER BY built_at DESC, rowid DESC LIMIT 1", &[&repo_id, &base])?.pop())
    }

    fn insert_workspace(tx: &Transaction, record: &WorkspaceRecord, setup: &str) -> Result<(), StoreError> {
        tx.execute(
            &format!("INSERT INTO workspaces ({WORKSPACE_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"),
            params![
                record.id,
                record.name,
                record.repo_id,
                record.template_id,
                blob(&record.path),
                record.branch.as_deref().unwrap_or_default(),
                record.from,
                record.commit,
                record.created_at,
                setup
            ],
        )?;
        Ok(())
    }

    pub fn add_workspace(&self, record: &WorkspaceRecord) -> Result<(), StoreError> {
        let setup = json(&record.setup)?;
        self.write(|tx| Self::insert_workspace(tx, record, &setup))
    }

    pub fn add_workspace_and_finish(&self, record: &WorkspaceRecord, operation: i64, step: &str, finished_at: u64) -> Result<(), StoreError> {
        let setup = json(&record.setup)?;
        self.write(|tx| {
            Self::insert_workspace(tx, record, &setup)?;
            finish(tx, operation, Some(step), "done", finished_at)
        })
    }

    pub fn remove_workspace_and_finish(&self, id: &str, operation: i64, step: &str, status: &str, finished_at: u64) -> Result<(), StoreError> {
        self.write(|tx| {
            tx.execute("DELETE FROM workspaces WHERE id = ?1", [id])?;
            finish(tx, operation, Some(step), status, finished_at)
        })
    }

    pub fn workspace(&self, id: &str) -> Result<Option<WorkspaceRecord>, StoreError> {
        self.query_one(&format!("SELECT {WORKSPACE_COLUMNS} FROM workspaces WHERE id = ?1"), &[&id], workspace_row)
    }

    pub fn template(&self, id: &str) -> Result<Option<TemplateRecord>, StoreError> {
        Ok(self.templates_matching("id = ?1", &[&id])?.pop())
    }

    pub fn begin_operation(&self, kind: &str, subject_id: &str, detail: &serde_json::Value, started_at: u64) -> Result<i64, StoreError> {
        let detail = json(detail)?;
        self.write(|tx| {
            tx.execute(
                "INSERT INTO operations (kind, subject_id, step, status, started_at, finished_at, detail) VALUES (?1, ?2, NULL, ?3, ?4, NULL, ?5)",
                params![kind, subject_id, RUNNING, started_at, detail],
            )?;
            Ok(tx.last_insert_rowid())
        })
    }

    pub fn operation_step(&self, id: i64, step: &str) -> Result<(), StoreError> {
        self.write(|tx| {
            let changed = tx.execute("UPDATE operations SET step = ?2 WHERE id = ?1 AND finished_at IS NULL", params![id, step])?;
            if changed == 0 {
                return Err(StoreError::Operation(id));
            }
            Ok(())
        })
    }

    pub fn finish_operation(&self, id: i64, status: &str, finished_at: u64) -> Result<(), StoreError> {
        self.write(|tx| finish(tx, id, None, status, finished_at))
    }

    pub fn running_operations(&self) -> Result<Vec<Operation>, StoreError> {
        self.query(&format!("SELECT {OPERATION_COLUMNS} FROM operations WHERE finished_at IS NULL ORDER BY id"), &[], operation_row)
    }

    pub fn operations(&self, limit: usize) -> Result<Vec<Operation>, StoreError> {
        self.query(&format!("SELECT {OPERATION_COLUMNS} FROM operations ORDER BY id DESC LIMIT ?1"), &[&limit], operation_row)
    }

    pub fn prune_operations(&self, finished_before: u64) -> Result<usize, StoreError> {
        self.write(|tx| Ok(tx.execute("DELETE FROM operations WHERE finished_at IS NOT NULL AND finished_at < ?1", [finished_before])?))
    }

    pub fn workspaces(&self, repo_id: Option<&str>) -> Result<Vec<WorkspaceRecord>, StoreError> {
        self.query(&format!("SELECT {WORKSPACE_COLUMNS} FROM workspaces WHERE ?1 IS NULL OR repo_id = ?1 ORDER BY rowid"), &[&repo_id], workspace_row)
    }

    pub fn find_workspaces(&self, selector: &str, paths: &[PathBuf]) -> Result<Vec<WorkspaceRecord>, StoreError> {
        let blobs: Vec<&[u8]> = paths.iter().map(|path| blob(path)).collect();
        let slots: Vec<String> = (0..blobs.len()).map(|position| format!("?{}", position + 2)).collect();
        let by_path = if slots.is_empty() { String::new() } else { format!(" OR path IN ({})", slots.join(", ")) };
        let mut values: Vec<&dyn ToSql> = vec![&selector];
        values.extend(blobs.iter().map(|value| value as &dyn ToSql));
        self.query(
            &format!("SELECT {WORKSPACE_COLUMNS} FROM workspaces WHERE id = ?1 OR name = ?1 OR (branch = ?1 AND branch <> '') {by_path} ORDER BY rowid"),
            &values,
            workspace_row,
        )
    }

    pub fn remove_workspace(&self, id: &str) -> Result<(), StoreError> {
        self.write(|tx| {
            tx.execute("DELETE FROM workspaces WHERE id = ?1", [id])?;
            Ok(())
        })
    }

    pub fn forget(&self, template_ids: &[String], workspace_ids: &[String]) -> Result<(), StoreError> {
        self.write(|tx| {
            for id in template_ids {
                tx.execute("DELETE FROM templates WHERE id = ?1", [id])?;
            }
            for id in workspace_ids {
                tx.execute("DELETE FROM workspaces WHERE id = ?1", [id])?;
            }
            Ok(())
        })
    }

    pub fn snapshot(&self) -> Result<State, StoreError> {
        Ok(State { version: LATEST_VERSION, repos: self.repos()?, templates: self.templates(None)?, workspaces: self.workspaces(None)? })
    }
}
