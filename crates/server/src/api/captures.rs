//! Cached thumbnails for archived web captures.

use std::io::Read;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, ETAG, IF_NONE_MATCH, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use localwayback_auth::Viewer;
use localwayback_preview::{Kind, PreviewError};
use tokio_util::io::ReaderStream;

use crate::AppState;
use crate::api::{ApiError, ApiResult};

const IMMUTABLE_CACHE: &str = "public, max-age=86400";

/// `GET /api/v1/captures/{id}/thumb`: the 256px thumbnail rendered from a
/// capture's chosen archived image resource. Returns 404 until one exists.
pub async fn thumb(
    State(state): State<Arc<AppState>>,
    Viewer(_access): Viewer,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let Some(previews) = &state.previews else {
        return Err(ApiError::not_found("previews are disabled"));
    };
    let capture = localwayback_ia::repo::get(&state.pool, &id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("capture {id}")))?;
    let Some(hash) = capture.thumb_blob_hash else {
        return Err(ApiError::not_found(format!(
            "capture {id} has no thumbnail"
        )));
    };
    let record = match previews.cached(&hash, Kind::ImageThumb256).await {
        Ok(Some(record)) => record,
        Ok(None) => {
            return Err(ApiError::not_found(format!(
                "capture {id} thumbnail is not cached"
            )));
        }
        Err(PreviewError::InvalidHash(_)) => {
            return Err(ApiError::not_found("invalid thumbnail hash"));
        }
        Err(err) => {
            tracing::error!(capture = %id, hash = %hash, error = %err, "capture thumbnail lookup failed");
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Capture",
                err.to_string(),
            ));
        }
    };

    let etag = match file_etag(&record.path).await {
        Ok(etag) => etag,
        Err(err) => {
            tracing::error!(path = %record.path.display(), error = %err, "could not hash capture thumbnail");
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Capture",
                "could not read the thumbnail",
            ));
        }
    };
    if if_none_match(&headers, &etag) {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        set_headers(response.headers_mut(), &etag);
        return Ok(response);
    }
    let file = match tokio::fs::File::open(&record.path).await {
        Ok(file) => file,
        Err(err) => {
            tracing::error!(path = %record.path.display(), error = %err, "could not open capture thumbnail");
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Capture",
                "could not open the thumbnail",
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
                "Capture",
                err.to_string(),
            )
        })?;
    let head = response.headers_mut();
    set_headers(head, &etag);
    if let Ok(value) = HeaderValue::from_str(record.mime) {
        head.insert(CONTENT_TYPE, value);
    }
    head.insert(CONTENT_LENGTH, header_value(&record.bytes.to_string()));
    Ok(response)
}

fn set_headers(headers: &mut HeaderMap, etag: &str) {
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(IMMUTABLE_CACHE));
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
