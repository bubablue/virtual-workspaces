use std::fmt;

#[derive(Debug)]
pub enum StoreError {
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
    Newer { found: u32, supported: u32 },
    JournalMode(String),
    Io(std::io::Error),
    Operation(i64),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(error) => write!(f, "state database: {error}"),
            Self::Json(error) => write!(f, "state database holds an invalid record: {error}"),
            Self::Newer { found, supported } => write!(f, "the state database was written by a newer vws (schema {found}, this vws supports up to {supported})"),
            Self::JournalMode(mode) => write!(f, "the state database could not switch to WAL mode (it reports {mode})"),
            Self::Io(error) => write!(f, "locking the state database: {error}"),
            Self::Operation(id) => write!(f, "operation {id} is not running"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}
