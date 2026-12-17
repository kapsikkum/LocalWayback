//! `/api/v1` JSON surface for Phase 2.

pub mod auth;
pub mod collections;
pub mod dht;
pub mod exports;
pub mod feeds;
pub mod items;
pub mod oai;
pub mod openapi;
pub mod preview;
pub mod raw;
pub mod saved_searches;
pub mod search;
pub mod tags;
pub mod torrents;
pub mod uploads;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use localwayback_core::domain::{MediaKind, Origin, Visibility};
use localwayback_core::repos::{collections as collections_repo, tags as tags_repo};
use localwayback_core::{Access, CoreError};
use localwayback_ingest::IngestError;
use localwayback_storage::StorageError;
use localwayback_torrent::TorrentError;
use serde_json::json;
use sqlx::AnyPool;

use crate::AppState;

pub type ApiResult<T> = std::result::Result<T, ApiError>;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub title: &'static str,
    pub detail: String,
}

impl ApiError {
    pub fn new(status: StatusCode, title: &'static str, detail: impl Into<String>) -> Self {
        Self {
            status,
            title,
            detail: detail.into(),
        }
    }

    pub fn bad_request(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "Bad Request", detail)
    }

    pub fn not_found(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "Not Found", detail)
    }

    pub fn conflict(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "Conflict", detail)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        // Server faults carry SQL, filesystem paths and backend messages in
        // their text. Log them; never hand them to the caller.
        let detail =
            if self.status.is_server_error() && self.status != StatusCode::SERVICE_UNAVAILABLE {
                tracing::error!(
                    status = self.status.as_u16(),
                    title = self.title,
                    detail = %self.detail,
                    "api request failed"
                );
                "the server could not complete this request; see the server log".to_string()
            } else {
                self.detail
            };
        let payload = json!({
            "type": "about:blank",
            "title": self.title,
            "status": self.status.as_u16(),
            "detail": detail,
        });
        (
            self.status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            Json(payload),
        )
            .into_response()
    }
}

impl From<CoreError> for ApiError {
    fn from(err: CoreError) -> Self {
        match err {
            CoreError::NotFound(_) => {
                Self::new(StatusCode::NOT_FOUND, "Not Found", err.to_string())
            }
            CoreError::InvalidInput(_) => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid Input",
                err.to_string(),
            ),
            CoreError::Conflict(_) => Self::conflict(err.to_string()),
            CoreError::Config(_) => {
                Self::new(StatusCode::INTERNAL_SERVER_ERROR, "Config", err.to_string())
            }
            other => Self::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal",
                other.to_string(),
            ),
        }
    }
}

impl From<std::io::Error> for ApiError {
    fn from(err: std::io::Error) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "IO", err.to_string())
    }
}

impl From<StorageError> for ApiError {
    fn from(err: StorageError) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Storage",
            err.to_string(),
        )
    }
}

impl From<TorrentError> for ApiError {
    fn from(err: TorrentError) -> Self {
        match err {
            TorrentError::Core(core) => ApiError::from(core),
            other => {
                let status = match &other {
                    TorrentError::Invalid(_) | TorrentError::InvalidMagnet(_) => {
                        StatusCode::UNPROCESSABLE_ENTITY
                    }
                    TorrentError::NotFound(_) => StatusCode::NOT_FOUND,
                    TorrentError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
                    TorrentError::Remote(_) => StatusCode::BAD_GATEWAY,
                    TorrentError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
                    TorrentError::Core(_)
                    | TorrentError::Database(_)
                    | TorrentError::Io(_)
                    | TorrentError::Ingest(_)
                    | TorrentError::Storage(_)
                    | TorrentError::Serialization(_) => StatusCode::INTERNAL_SERVER_ERROR,
                };
                Self::new(status, "Torrent Error", other.to_string())
            }
        }
    }
}

impl From<IngestError> for ApiError {
    fn from(err: IngestError) -> Self {
        let err = match err {
            IngestError::Core(core) => return ApiError::from(core),
            other => other,
        };
        let status = match &err {
            IngestError::UploadNotFound(_) | IngestError::CollectionNotFound(_) => {
                StatusCode::NOT_FOUND
            }
            IngestError::UploadGone(_) => StatusCode::GONE,
            IngestError::UploadConflict(_) => StatusCode::CONFLICT,
            IngestError::TooLarge | IngestError::QuotaExceeded(_) => StatusCode::PAYLOAD_TOO_LARGE,
            IngestError::TooManyUploads(_) => StatusCode::TOO_MANY_REQUESTS,
            IngestError::BlockedBlob(_) => StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
            IngestError::InvalidUpload(_)
            | IngestError::InvalidFilename(_)
            | IngestError::InvalidTag(_) => StatusCode::UNPROCESSABLE_ENTITY,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self::new(status, "Ingest Error", err.to_string())
    }
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/auth/login", post(auth::login))
        .route("/api/v1/auth/logout", post(auth::logout))
        .route("/api/v1/auth/me", get(auth::me))
        .route("/api/v1/openapi.json", get(openapi::spec))
        .route("/api/v1/items", get(items::list).post(items::create))
        .route("/api/v1/items/{id}", get(items::detail))
        .route("/api/v1/items/{id}/raw", get(raw::raw).head(raw::raw_head))
        .route(
            "/api/v1/items/{id}/download",
            get(raw::download).head(raw::download_head),
        )
        .route("/api/v1/items/{id}/preview/{kind}", get(preview::serve))
        .route("/api/v1/items/{id}", patch(items::update))
        .route("/api/v1/items/{id}", delete(items::delete))
        .route("/api/v1/items/{id}/pin", post(items::pin))
        .route("/api/v1/items/{id}/unpin", post(items::unpin))
        .route("/api/v1/items/{id}/tags", get(tags::for_item))
        .route("/api/v1/items/{id}/tags", post(tags::attach))
        .route("/api/v1/items/{id}/tags/{tag}", delete(tags::detach))
        .route("/api/v1/items/{id}/collections", get(collections::for_item))
        .route("/api/v1/items/{id}/collections", post(collections::attach))
        .route(
            "/api/v1/items/{id}/collections/{collection_id}",
            delete(collections::detach),
        )
        .route(
            "/api/v1/collections",
            get(collections::list).post(collections::create),
        )
        .route("/api/v1/collections/{id}", get(collections::detail))
        .route("/api/v1/collections/{id}", patch(collections::update))
        .route("/api/v1/collections/{id}", delete(collections::delete))
        .route("/api/v1/tags", get(tags::list))
        .route("/api/v1/search", get(search::search))
        .route(
            "/api/v1/saved-searches",
            get(saved_searches::list).post(saved_searches::create),
        )
        .route(
            "/api/v1/saved-searches/{id}",
            patch(saved_searches::update).delete(saved_searches::delete),
        )
        .route(
            "/api/v1/saved-searches/{id}/feed-token",
            post(saved_searches::mint_feed_token).delete(saved_searches::revoke_feed_token),
        )
        .route("/feeds/search/{file}", get(feeds::serve))
        .route(
            "/api/v1/torrents",
            get(torrents::list).post(torrents::upload),
        )
        .route("/api/v1/torrents/magnet", post(torrents::add_magnet))
        .route("/api/v1/torrents/ia", post(torrents::add_ia))
        .route("/api/v1/torrents/{infohash}", get(torrents::detail))
        .route(
            "/api/v1/torrents/{infohash}/policy",
            patch(torrents::set_policy),
        )
        .route(
            "/api/v1/torrents/{infohash}/torrent",
            get(torrents::torrent_file),
        )
        .route("/api/v1/admin/dht", get(dht::summary))
        .route(
            "/api/v1/admin/dht/blocklist",
            get(dht::blocklist).post(dht::import_blocklist),
        )
        .route(
            "/api/v1/admin/dht/blocklist/{hash}",
            delete(dht::remove_blocklist),
        )
        .route("/api/v1/uploads", post(uploads::create))
        .route("/api/v1/uploads/{id}", get(uploads::detail))
        .route("/api/v1/uploads/{id}", patch(uploads::append))
        .route("/api/v1/uploads/{id}", delete(uploads::abort))
        .route("/api/v1/uploads/{id}/complete", post(uploads::complete))
        .route(
            "/api/v1/uploads/{id}/warc",
            get(uploads::warc_status).post(uploads::warc_import),
        )
        .route("/api/v1/exports", get(exports::list).post(exports::create))
        .route("/api/v1/exports/{id}", get(exports::detail))
        .route("/api/v1/exports/{id}/download", get(exports::download))
}

/// Resolve a collection slug (preferred) or ULID.
pub async fn resolve_collection(pool: &AnyPool, value: &str) -> ApiResult<String> {
    if let Some(found) = collections_repo::get_by_slug(pool, value).await? {
        return Ok(found.id);
    }
    if let Some(found) = collections_repo::get(pool, value).await? {
        return Ok(found.id);
    }
    Err(ApiError::not_found(format!("collection {value:?}")))
}

/// Parse an epoch-millisecond integer or an RFC3339 timestamp.
pub fn parse_time_ms(value: &str) -> ApiResult<i64> {
    let value = value.trim();
    if !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()) {
        let parsed = value
            .parse::<i64>()
            .map_err(|_| ApiError::bad_request("timestamp is not a number"))?;
        return Ok(if parsed < 10_000_000_000 {
            // Seconds were supplied; normalise to milliseconds.
            parsed.saturating_mul(1000)
        } else {
            parsed
        });
    }
    let parsed = time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .map_err(|_| ApiError::bad_request("timestamp must be epoch ms or RFC3339"))?;
    Ok(parsed.unix_timestamp().saturating_mul(1000))
}

pub fn parse_origin(value: &str) -> ApiResult<String> {
    value
        .parse::<Origin>()
        .map(|origin| origin.as_str().to_string())
        .map_err(|err| ApiError::bad_request(err.to_string()))
}

pub fn parse_media_kind(value: &str) -> ApiResult<String> {
    value
        .parse::<MediaKind>()
        .map(|kind| kind.as_str().to_string())
        .map_err(|err| ApiError::bad_request(err.to_string()))
}

pub fn parse_visibility(value: &str) -> ApiResult<String> {
    value
        .parse::<Visibility>()
        .map(|visibility| visibility.as_str().to_string())
        .map_err(|err| ApiError::bad_request(err.to_string()))
}

pub fn tag_strings(tags: Vec<tags_repo::TagRecord>) -> Vec<String> {
    tags.into_iter()
        .map(|tag| {
            if tag.namespace.is_empty() {
                tag.value
            } else {
                format!("{}:{}", tag.namespace, tag.value)
            }
        })
        .collect()
}

/// Fetch an item the caller may read. Missing, deleted, private and embargoed
/// items all yield the same 404 so existence is not disclosed.
pub async fn item_or_404(
    state: &AppState,
    id: &str,
    access: Access,
) -> ApiResult<localwayback_core::repos::items::ItemRecord> {
    match localwayback_core::repos::items::get_visible(&state.pool, id, access).await? {
        Some(item) => Ok(item),
        None => Err(ApiError::not_found(format!("item {id}"))),
    }
}

pub async fn require_item(state: &AppState, id: &str, access: Access) -> ApiResult<()> {
    item_or_404(state, id, access).await.map(|_| ())
}
