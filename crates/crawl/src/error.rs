//! Crawler errors.

use std::io;

use thiserror::Error;

pub type Result<T> = std::result::Result<T, CrawlError>;

#[derive(Debug, Error)]
pub enum CrawlError {
    #[error(
        "the crawler is disabled (set `[crawl] enabled = true` in config.toml; \
         the live crawler is off by default)"
    )]
    Disabled,

    #[error("invalid crawl configuration: {0}")]
    Config(String),

    #[error("invalid crawl request: {0}")]
    Invalid(String),

    #[error("crawl target rejected: {0}")]
    PrivateTarget(String),

    #[error("robots.txt blocks this URL: {0}")]
    RobotsBlocked(String),

    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("http error for {url}: {message}")]
    Http { url: String, message: String },

    #[error("storage error: {0}")]
    Storage(#[from] localwayback_storage::StorageError),

    #[error("ingest error: {0}")]
    Ingest(#[from] localwayback_ingest::IngestError),

    #[error("internet archive error: {0}")]
    Ia(#[from] localwayback_ia::IaError),

    #[error("core error: {0}")]
    Core(#[from] localwayback_core::error::CoreError),

    #[error("crawl run {0} not found")]
    RunNotFound(String),

    #[error("crawl seed {0} not found")]
    SeedNotFound(String),

    #[error("crawl budget exhausted: {0}")]
    Budget(String),
}

impl From<url::ParseError> for CrawlError {
    fn from(err: url::ParseError) -> Self {
        CrawlError::Invalid(format!("URL parse error: {err}"))
    }
}
