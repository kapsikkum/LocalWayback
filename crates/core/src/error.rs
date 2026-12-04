//! Typed error type shared by every crate that talks to the core.

/// Errors returned by core operations.
///
/// Library and request paths never panic on bad input; they return one of
/// these variants instead. `Debug` output is safe to log: configuration
/// errors never include secret values (see [`crate::config::SecretString`]).
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("job queue error: {0}")]
    Queue(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("operation cancelled")]
    Cancelled,
}

/// Convenient result alias for core operations.
pub type Result<T> = std::result::Result<T, CoreError>;
