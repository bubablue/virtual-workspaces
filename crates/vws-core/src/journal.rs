use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use serde::Serialize;
use vws_store::{Operation, Store};

use crate::home::Home;
use crate::support::{new_id, now_seconds};
use crate::{Error, Result};

pub(crate) const CREATE: &str = "create";
pub(crate) const REMOVE: &str = "remove";
pub(crate) const TEMPLATE: &str = "template";
pub(crate) const RECORDED: &str = "recorded";
const LOCK_KEY: &str = "lock";
pub(crate) const LOCK_PREFIX: &str = "operation-";
pub(crate) const STAGING_PREFIX: &str = "staging-operation-";
const CRASH_VARIABLE: &str = "VWS_TEST_CRASH_AT";
pub(crate) const CRASH_EXIT_CODE: i32 = 99;

pub(crate) fn lock_path(home: &Home, operation: &Operation) -> Option<PathBuf> {
    let name = operation.detail.get(LOCK_KEY)?.as_str()?;
    (!name.is_empty() && !name.contains('/')).then(|| home.locks().join(name))
}

pub(crate) fn open_lock(path: &Path) -> Result<File> {
    OpenOptions::new().create(true).truncate(false).write(true).open(path).map_err(Error::io(format!("opening lock {}", path.display())))
}

pub(crate) fn crash_point(kind: &str, step: &str) {
    if let Ok(wanted) = std::env::var(CRASH_VARIABLE)
        && (wanted == step || wanted == format!("{kind}:{step}"))
    {
        std::process::exit(CRASH_EXIT_CODE);
    }
}

pub(crate) struct Journal {
    store: Store,
    kind: &'static str,
    pub id: i64,
    lock_path: PathBuf,
    lock: Option<File>,
}

impl Journal {
    pub fn begin<T: Serialize>(home: &Home, store: &Store, kind: &'static str, subject: &str, detail: &T) -> Result<Self> {
        let token = new_id();
        let name = format!("{LOCK_PREFIX}{kind}-{subject}-{token}.lock");
        let lock_path = home.locks().join(&name);
        let staging = home.locks().join(format!("{STAGING_PREFIX}{token}"));
        let lock = open_lock(&staging)?;
        lock.lock().map_err(Error::io(format!("locking {}", staging.display())))?;
        fs::rename(&staging, &lock_path).map_err(Error::io(format!("placing lock {}", lock_path.display())))?;
        let mut detail = serde_json::to_value(detail).map_err(|error| Error::State(error.to_string()))?;
        if let Some(fields) = detail.as_object_mut() {
            fields.insert(LOCK_KEY.into(), name.into());
        }
        let id = match store.begin_operation(kind, subject, &detail, now_seconds()) {
            Ok(id) => id,
            Err(error) => {
                let _ = fs::remove_file(&lock_path);
                return Err(error.into());
            }
        };
        let journal = Self { store: store.clone(), kind, id, lock_path, lock: Some(lock) };
        crash_point(kind, "started");
        Ok(journal)
    }

    pub fn step(&self, step: &str) -> Result<()> {
        self.store.operation_step(self.id, step)?;
        crash_point(self.kind, step);
        Ok(())
    }

    pub fn committed(&self, step: &str) {
        crash_point(self.kind, step);
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        if let Some(lock) = self.lock.take() {
            let _ = fs::remove_file(&self.lock_path);
            drop(lock);
        }
    }
}
