//! Storage errors.

use localwayback_core::CoreError;

/// Errors returned by storage backends and the router.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("invalid storage key: {0}")]
    InvalidKey(String),

    #[error("invalid byte range: {0}")]
    InvalidRange(String),

    #[error("object not found: {0}")]
    NotFound(String),

    #[error("storage backend {backend} failed: {message}")]
    Backend { backend: String, message: String },

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("digest mismatch for {key}: expected {expected}, got {actual}")]
    DigestMismatch {
        key: String,
        expected: String,
        actual: String,
    },

    #[error("size mismatch for {key}: expected {expected} bytes, got {actual}")]
    SizeMismatch {
        key: String,
        expected: u64,
        actual: u64,
    },

    #[error("all replicas failed for blob {0}")]
    NoReplica(String),

    #[error("every replica of blob {0} is missing or has the wrong size")]
    ReplicaMissing(String),

    #[error("tier not found: {0}")]
    UnknownTier(String),

    #[error("tier {tier} is not {capability}")]
    Capability {
        tier: String,
        capability: &'static str,
    },

    #[error("configuration error: {0}")]
    Config(String),

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("could not enqueue job: {0}")]
    Enqueue(String),

    #[error("task join error: {0}")]
    Join(String),

    #[error("core error: {0}")]
    Core(String),
}

impl StorageError {
    pub fn backend(name: &str, err: impl std::fmt::Display) -> Self {
        Self::Backend {
            backend: name.to_string(),
            message: err.to_string(),
        }
    }
}

impl From<CoreError> for StorageError {
    fn from(err: CoreError) -> Self {
        Self::Core(err.to_string())
    }
}

impl From<StorageError> for CoreError {
    fn from(err: StorageError) -> Self {
        CoreError::Storage(err.to_string())
    }
}

pub type Result<T> = std::result::Result<T, StorageError>;
