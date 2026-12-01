use std::fmt;
use std::io;

use vws_git::GitError;
use vws_index::IndexError;
use vws_storage::StorageError;
use vws_store::StoreError;

#[derive(Debug)]
pub enum Error {
    Git(GitError),
    Storage(StorageError),
    Index(IndexError),
    Store(StoreError),
    Io { context: String, cause: io::Error },
    State(String),
    NotFound(String),
    Conflict(String),
    Invalid(String),
    Unsupported(String),
    Dirty(String),
    Setup(String),
    Remote { code: i32, message: String },
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn io(context: impl Into<String>) -> impl FnOnce(io::Error) -> Error {
        let context = context.into();
        move |cause| Error::Io { context, cause }
    }

    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Remote { code, .. } => *code,
            Self::NotFound(_) => 3,
            Self::Conflict(_) | Self::Dirty(_) => 4,
            Self::Invalid(_) | Self::Unsupported(_) => 2,
            _ => 1,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Git(error) => write!(f, "{error}"),
            Self::Storage(error) => write!(f, "{error}"),
            Self::Index(error) => write!(f, "{error}"),
            Self::Store(error) => write!(f, "{error}"),
            Self::Io { context, cause } => write!(f, "{context}: {cause}"),
            Self::State(message)
            | Self::NotFound(message)
            | Self::Conflict(message)
            | Self::Invalid(message)
            | Self::Unsupported(message)
            | Self::Dirty(message)
            | Self::Setup(message)
            | Self::Remote { message, .. } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<GitError> for Error {
    fn from(error: GitError) -> Self {
        Self::Git(error)
    }
}

impl From<StorageError> for Error {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<IndexError> for Error {
    fn from(error: IndexError) -> Self {
        Self::Index(error)
    }
}

impl From<StoreError> for Error {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}
