//! Cached derivative previews.

use std::io::Read;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, IF_NONE_MATCH,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use localwayback_auth::Viewer;
use localwayback_preview::{Kind, PreviewError, text_candidates};
use serde_json::json;
use tokio_util::io::ReaderStream;

use crate::AppState;
use crate::api::{ApiError, ApiResult, item_or_404};

const IMMUTABLE_CACHE: &str = "public, max-age=86400";
const PREVIEW_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; script-src 'none'; \
img-src 'none'; font-src 'none'; connect-src 'none'; frame-ancestors 'self'";

pub async fn serve(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Path((id, kind)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let Some(previews) = &state.previews else {
        return Err(ApiError::not_found("previews are disabled"));
    };
    let item = item_or_404(&state, &id, access).await?;
    let Some(blob_hash) = item.primary_blob_hash.clone() else {
        return Err(ApiError::not_found(format!("item {id} has no payload")));
    };

    let cacheable = item.visibility == "public" && item.embargo_until.is_none();

    let kinds: Vec<Kind> = if kind == "text" {
        text_candidates().to_vec()
    } else {
        localwayback_preview::api_kind(&kind).into_iter().collect()
    };
    if kinds.is_empty() {
        return Err(ApiError::not_found(format!(
            "unknown preview kind {kind:?}"
        )));
    }

    for candidate in &kinds {
        let record = match previews.cached(&blob_hash, *candidate).await {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(PreviewError::InvalidHash(_)) => {
                return Err(ApiError::not_found("invalid blob hash"));
            }
            Err(err) => {
                tracing::error!(blob = %blob_hash, kind = %kind, error = %err, "preview cache lookup failed");
                return Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Preview",
                    err.to_string(),
                ));
            }
        };

        let etag = match file_etag(&record.path).await {
            Ok(etag) => etag,
            Err(err) => {
                tracing::error!(path = %record.path.display(), error = %err, "could not hash derivative");
                return Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Preview",
                    "could not read the derivative",
                ));
            }
        };
        if if_none_match(&headers, &etag) {
            let mut response = StatusCode::NOT_MODIFIED.into_response();
            set_immutable_headers(response.headers_mut(), &etag, cacheable);
            return Ok(response);
        }

        let file = match tokio::fs::File::open(&record.path).await {
            Ok(file) => file,
            Err(err) => {
                tracing::error!(path = %record.path.display(), error = %err, "could not open derivative");
                return Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Preview",
                    "could not open the derivative",
                ));
            }
        };
        let body = Body::from_stream(ReaderStream::new(file));
        let mut response = Response::builder()
            .status(StatusCode::OK)
            .body(body)
            .map_err(|err| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Preview",
                    err.to_string(),
                )
            })?;
        let head = response.headers_mut();
        set_immutable_headers(head, &etag, cacheable);
        if let Ok(value) = HeaderValue::from_str(record.mime) {
            head.insert(CONTENT_TYPE, value);
        }
        head.insert(CONTENT_LENGTH, header_value(&record.bytes.to_string()));
        if record.mime == "text/html" {
            head.insert(
                CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(PREVIEW_CSP),
            );
        }
        return Ok(response);
    }

    if preview_failed(previews, &blob_hash, &kind).await {
        return Err(ApiError::not_found(format!(
            "preview kind {kind:?} failed for this item"
        )));
    }
    enqueue_render(&state, &item, &blob_hash, &kind).await;
    Ok((
        StatusCode::ACCEPTED,
        [(CONTENT_TYPE, "application/json")],
        json!({"status": "pending"}).to_string(),
    )
        .into_response())
}

async fn preview_failed(
    previews: &localwayback_preview::PreviewService,
    blob_hash: &str,
    kind: &str,
) -> bool {
    if kind == "text" {
        for candidate in text_candidates() {
            if previews.failed(blob_hash, candidate).await {
                return true;
            }
        }
        return false;
    }
    match localwayback_preview::api_kind(kind) {
        Some(candidate) => previews.failed(blob_hash, candidate).await,
        None => false,
    }
}

async fn enqueue_render(
    state: &AppState,
    item: &localwayback_core::repos::items::ItemRecord,
    blob_hash: &str,
    kind: &str,
) {
    let Some(queue) = state.jobs.as_ref() else {
        tracing::warn!(item = %item.id, "preview miss but no job queue is running");
        return;
    };
    let (hint, _) = localwayback_preview::primary_for_media(
        item.media_kind.as_deref().unwrap_or("other"),
        item.mime.as_deref().unwrap_or("application/octet-stream"),
        item.original_filename.as_deref(),
    );
    let payload = json!({
        "item_id": item.id,
        "blob_hash": blob_hash,
        "kind": if kind == "text" { hint } else { kind },
    });
    let dedupe_key = format!("listing_thumb:{}:{}", item.id, kind);
    if let Err(err) = localwayback_core::jobs::JobEnqueuer::enqueue_job_deduped(
        queue.as_ref(),
        "preview_render",
        &payload,
        20,
        &dedupe_key,
    )
    .await
    {
        tracing::warn!(item = %item.id, error = %err, "could not enqueue preview_render");
    }
}

/// Shared caches may keep previews only of fully public items.
fn set_immutable_headers(headers: &mut HeaderMap, etag: &str, cacheable: bool) {
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(if cacheable {
            IMMUTABLE_CACHE
        } else {
            "private, no-store"
        }),
    );
    headers.insert(ETAG, header_value(etag));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
}

fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).unwrap_or_else(|_| HeaderValue::from_static(""))
}

fn if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .any(|candidate| candidate == etag || candidate == "*")
        })
        .unwrap_or(false)
}

async fn file_etag(path: &std::path::Path) -> std::io::Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> std::io::Result<String> {
        let mut file = std::fs::File::open(path)?;
        let mut hasher = blake3::Hasher::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(format!("\"{}\"", hasher.finalize().to_hex()))
    })
    .await
    .map_err(|err| std::io::Error::other(err.to_string()))?
}
