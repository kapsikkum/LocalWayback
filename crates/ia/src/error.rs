//! Errors raised by Internet Archive ingest, CDX import and WARC indexing.

use localwayback_core::CoreError;
use localwayback_ingest::IngestError;
use localwayback_storage::StorageError;

pub type Result<T> = std::result::Result<T, IaError>;

#[derive(Debug, thiserror::Error)]
pub enum IaError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Core(#[from] CoreError),

    #[error(transparent)]
    Ingest(#[from] IngestError),

    #[error(transparent)]
    Storage(#[from] StorageError),

    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("invalid URL: {0}")]
    InvalidUrl(String),

    #[error("refusing non-public target: {0}")]
    PrivateTarget(String),

    #[error("archive.org returned status {status} for {url}")]
    UpstreamStatus { status: u16, url: String },

    #[error("IA metadata for {identifier} has no usable files")]
    NoFilesSelected { identifier: String },

    #[error("download of {url} failed after {attempts} attempts: {last}")]
    DownloadFailed {
        url: String,
        attempts: u32,
        last: String,
    },

    #[error("checksum mismatch for {filename}: {algorithm} expected {expected}, got {actual}")]
    ChecksumMismatch {
        filename: String,
        algorithm: String,
        expected: String,
        actual: String,
    },

    #[error("invalid WARC: {0}")]
    Warc(String),

    #[error("capture {0} has no stored payload")]
    NoPayload(String),

    #[error("payload for capture {0} exceeds the configured replay limit")]
    PayloadTooLarge(String),

    #[error(transparent)]
    Preview(#[from] localwayback_preview::PreviewError),
}
