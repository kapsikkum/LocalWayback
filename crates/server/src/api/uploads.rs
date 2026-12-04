//! Resumable upload REST handlers.

use std::io;
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::json;

use localwayback_ingest::CreateUploadRequest;
use localwayback_ingest::service::{AppendResult, CompletedUpload, UploadCreated};

use crate::AppState;
use crate::api::{ApiError, ApiResult};

#[derive(Debug, Deserialize)]
pub struct CreateBody {
    pub filename: String,
    #[serde(default)]
    pub size_hint: Option<u64>,
    #[serde(default)]
    pub chunk_size: Option<u64>,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub claimed_mime: Option<String>,
}

pub async fn create(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateBody>,
) -> ApiResult<(StatusCode, Json<UploadCreated>)> {
    let created = state
        .ingest
        .create_upload(CreateUploadRequest {
            filename: body.filename,
            claimed_mime: body.claimed_mime,
            size_hint: body.size_hint,
            chunk_size: body.chunk_size,
            collection: body.collection,
            tags: body.tags,
        })
        .await?;
    Ok((StatusCode::CREATED, Json(created)))
}

pub async fn detail(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let upload = localwayback_core::repos::uploads::get(&state.pool, &id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("upload {id}")))?;
    // Never expose temp_path.
    Ok(Json(json!({
        "upload_id": upload.id,
        "filename": upload.filename,
        "claimed_mime": upload.claimed_mime,
        "size_hint": upload.size_hint,
        "received_bytes": upload.received_bytes,
        "chunk_size": upload.chunk_size,
        "state": upload.state,
        "item_id": upload.item_id,
        "expires_at": upload.expires_at,
        "error": upload.error,
    })))
}

pub async fn append(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Json<AppendResult>> {
    let value = headers
        .get(header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| ApiError::bad_request("Content-Range header is required"))?;
    let range = localwayback_ingest::parse_content_range(value).map_err(ApiError::from)?;
    let stream = Box::pin(
        body.into_data_stream()
            .map(|result| result.map_err(io::Error::other)),
    );
    let result = state.ingest.append_chunk(&id, range, stream).await?;
    Ok(Json(result))
}

pub async fn complete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<CompletedUpload>> {
    let completed = state.ingest.complete_upload(&id).await?;
    Ok(Json(completed))
}

pub async fn abort(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    state.ingest.abort_upload(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}
