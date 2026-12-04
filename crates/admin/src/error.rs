//! Typed errors for the admin API.
//!
//! Handlers never panic. Every failure maps to an RFC 7807
//! `application/problem+json` response, matching the public `/api/v1` surface.

use axum::Json;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use localwayback_core::CoreError;
use localwayback_storage::StorageError;
use serde_json::json;

/// Result alias used by admin queries, commands and handlers.
pub type Result<T> = std::result::Result<T, AdminError>;

/// A typed admin failure.
#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Conflict(String),
    #[error("admin console is disabled (admin.enabled = false)")]
    Disabled,
    #[error("this operation needs a running job queue")]
    NoJobQueue,
    #[error("this operation needs a storage router")]
    NoStorage,
    #[error("the running configuration is not available to the admin console")]
    NoConfig,
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("core error: {0}")]
    Core(#[from] CoreError),
    #[error("crawl error: {0}")]
    Crawl(#[from] localwayback_crawl::CrawlError),
    #[error("parity error: {0}")]
    Parity(#[from] localwayback_parity::ParityError),
    #[error("serialisation error: {0}")]
    Json(#[from] serde_json::Error),
}

impl AdminError {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::Disabled => StatusCode::NOT_FOUND,
            Self::NoJobQueue | Self::NoStorage | Self::NoConfig => StatusCode::SERVICE_UNAVAILABLE,
            Self::Crawl(err) => match err {
                localwayback_crawl::CrawlError::Disabled => StatusCode::CONFLICT,
                localwayback_crawl::CrawlError::SeedNotFound(_)
                | localwayback_crawl::CrawlError::RunNotFound(_) => StatusCode::NOT_FOUND,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            },
            Self::Parity(err) => match err {
                localwayback_parity::ParityError::Disabled => StatusCode::CONFLICT,
                localwayback_parity::ParityError::NotFound(_) => StatusCode::NOT_FOUND,
                localwayback_parity::ParityError::Invalid(_)
                | localwayback_parity::ParityError::TooLarge { .. }
                | localwayback_parity::ParityError::ShardTooLarge { .. } => {
                    StatusCode::UNPROCESSABLE_ENTITY
                }
                localwayback_parity::ParityError::TooManyLosses { .. }
                | localwayback_parity::ParityError::InsufficientShards { .. }
                | localwayback_parity::ParityError::Inconsistent(_, _)
                | localwayback_parity::ParityError::Incomplete(_) => StatusCode::CONFLICT,
                localwayback_parity::ParityError::Core(_)
                | localwayback_parity::ParityError::Storage(_)
                | localwayback_parity::ParityError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
            },
            Self::Database(_) | Self::Storage(_) | Self::Core(_) | Self::Json(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::NotFound(_) | Self::Disabled => "Not Found",
            Self::Invalid(_) => "Invalid Input",
            Self::Conflict(_) => "Conflict",
            Self::NoJobQueue | Self::NoStorage | Self::NoConfig => "Unavailable",
            Self::Crawl(_) => "Crawl Error",
            Self::Parity(_) => "Parity Error",
            Self::Database(_) | Self::Storage(_) | Self::Core(_) | Self::Json(_) => "Internal",
        }
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        let status = self.status();
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::error!(error = %self, "admin request failed");
        }
        let detail = if status == StatusCode::INTERNAL_SERVER_ERROR {
            "the server could not complete this request; see the server log".to_string()
        } else {
            self.to_string()
        };
        let payload = json!({
            "type": "about:blank",
            "title": self.title(),
            "status": status.as_u16(),
            "detail": detail,
        });
        (
            status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            Json(payload),
        )
            .into_response()
    }
}
