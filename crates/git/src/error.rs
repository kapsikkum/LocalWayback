//! Errors from mirroring, provider sync and persistence.

use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, GitError>;

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("invalid repository reference {0:?}")]
    InvalidReference(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("repository location refused: {0}")]
    ProtocolNotAllowed(String),

    #[error("git command failed ({command}): {message}")]
    GitCommand { command: String, message: String },

    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("storage error: {0}")]
    Storage(#[from] localwayback_storage::StorageError),

    #[error("database error: {0}")]
    Db(#[from] localwayback_core::CoreError),

    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),

    #[error("provider error: {0}")]
    Provider(String),

    #[error("provider returned HTTP {status}: {body}")]
    Http { status: u16, body: String },

    #[error("rate limit exhausted until {reset_at}")]
    RateLimited { reset_at: i64 },
}

impl GitError {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
