//! Typed errors for the preview engine.

/// Errors returned by preview rendering and cache operations.
#[derive(Debug, thiserror::Error)]
pub enum PreviewError {
    #[error("invalid preview configuration: {0}")]
    Config(String),

    #[error("invalid blob hash: expected 64 hex characters, got {0:?}")]
    InvalidHash(String),

    #[error("input is too large: {size} bytes exceeds the {max} byte limit")]
    InputTooLarge { size: u64, max: u64 },

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{what} timed out after {secs:.1}s")]
    Timeout { what: String, secs: f64 },

    #[error("preview renderer is busy: no slot became available within {0}")]
    Busy(String),

    #[error("no previewer supports this input")]
    NoPreviewer,

    #[error("required tool `{0}` is not configured or not executable")]
    ToolMissing(String),

    #[error("tool `{tool}` failed (status {code:?}): {stderr}")]
    ToolFailed {
        tool: String,
        code: Option<i32>,
        stderr: String,
    },

    #[error("unsupported input: {0}")]
    Unsupported(String),

    #[error("invalid text input: {0}")]
    InvalidText(String),

    #[error("image error: {0}")]
    Image(String),

    #[error("archive rejected: {0}")]
    ArchiveBomb(String),

    #[error("archive error: {0}")]
    ArchiveInvalid(String),

    #[error("epub error: {0}")]
    Epub(String),

    #[error("warc error: {0}")]
    Warc(String),

    #[error("cache error: {0}")]
    Cache(String),

    #[error("internal preview error: {0}")]
    Internal(String),
}

/// Convenient result alias.
pub type Result<T> = std::result::Result<T, PreviewError>;
