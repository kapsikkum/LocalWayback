//! Ingest errors.

use localwayback_core::CoreError;
use localwayback_storage::StorageError;

#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    #[error("upload not found: {0}")]
    UploadNotFound(String),

    #[error("upload {0} is no longer open (completed, aborted or expired)")]
    UploadGone(String),

    #[error("upload conflict: {0}")]
    UploadConflict(String),

    #[error("invalid upload: {0}")]
    InvalidUpload(String),

    #[error("upload exceeds the configured size limit")]
    TooLarge,

    #[error("upload quota exceeded: {0}")]
    QuotaExceeded(String),

    #[error(
        "content {0} was taken down and is blocked; an admin must unblock it before it can be ingested again"
    )]
    BlockedBlob(String),

    #[error("too many open uploads: {0}")]
    TooManyUploads(String),

    #[error("collection not found: {0}")]
    CollectionNotFound(String),

    #[error("invalid filename: {0}")]
    InvalidFilename(String),

    #[error("invalid tag: {0}")]
    InvalidTag(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("core error: {0}")]
    Core(#[from] CoreError),

    #[error("storage error: {0}")]
    Storage(#[from] StorageError),

    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("internal error: {0}")]
    Internal(String),
}

pub type Result<T> = std::result::Result<T, IngestError>;
