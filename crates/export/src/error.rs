//! Errors returned by export builds.

use localwayback_core::CoreError;
use localwayback_storage::StorageError;

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("not found: {0}")]
    NotFound(String),

    #[error("invalid export request: {0}")]
    InvalidInput(String),

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("export cancelled")]
    Cancelled,

    #[error("export storage error: {0}")]
    Storage(#[from] StorageError),

    #[error("export io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("export serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("export core error: {0}")]
    Core(#[from] CoreError),
}

pub type Result<T> = std::result::Result<T, ExportError>;

impl From<sqlx::Error> for ExportError {
    fn from(err: sqlx::Error) -> Self {
        Self::Core(CoreError::Database(err))
    }
}
