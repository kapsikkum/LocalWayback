//! Errors for the torrent metadata crate.

use localwayback_core::CoreError;

#[derive(Debug, thiserror::Error)]
pub enum TorrentError {
    #[error("invalid torrent: {0}")]
    Invalid(String),

    #[error("torrent not found: {0}")]
    NotFound(String),

    #[error("torrent exceeds the 64 MiB metadata limit")]
    TooLarge,

    #[error("invalid magnet URI: {0}")]
    InvalidMagnet(String),

    #[error("internet archive fetch failed: {0}")]
    Remote(String),

    #[error("internal error: {0}")]
    Internal(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("core error: {0}")]
    Core(#[from] CoreError),

    #[error("ingest error: {0}")]
    Ingest(#[from] localwayback_ingest::IngestError),

    #[error("storage error: {0}")]
    Storage(#[from] localwayback_storage::StorageError),

    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, TorrentError>;
