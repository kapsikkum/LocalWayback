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

use localwayback_auth::{AuthPrincipal, Caller};
use localwayback_ia::{IaError, IaService};
use localwayback_ingest::service::{AppendResult, CompletedUpload, UploadCreated};
use localwayback_ingest::{CreateUploadRequest, UploadActor};
use tokio::io::AsyncWriteExt;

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

/// The ingest-side identity of a request: sessions are owned by the user that
/// created them, and only that user (or an admin) may touch them.
fn upload_actor(principal: &AuthPrincipal) -> UploadActor {
    UploadActor::user(
        principal.user_id.clone(),
        principal.actor_name(),
        principal.is_admin(),
    )
}

pub async fn create(
    State(state): State<Arc<AppState>>,
    Caller(principal): Caller,
    Json(body): Json<CreateBody>,
) -> ApiResult<(StatusCode, Json<UploadCreated>)> {
    let created = state
        .ingest
        .create_upload_for(
            CreateUploadRequest {
                filename: body.filename,
                claimed_mime: body.claimed_mime,
                size_hint: body.size_hint,
                chunk_size: body.chunk_size,
                collection: body.collection,
                tags: body.tags,
            },
            &upload_actor(&principal),
        )
        .await?;
    if let Some(user_id) = principal.user_id.as_deref() {
        localwayback_core::repos::uploads::set_user_id(&state.pool, &created.upload_id, user_id)
            .await?;
    }
    Ok((StatusCode::CREATED, Json(created)))
}

pub async fn detail(
    State(state): State<Arc<AppState>>,
    Caller(principal): Caller,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let upload = state
        .ingest
        .upload_for(&id, &upload_actor(&principal))
        .await?;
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
    Caller(principal): Caller,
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
    let result = state
        .ingest
        .append_chunk_for(&id, &upload_actor(&principal), range, stream)
        .await?;
    Ok(Json(result))
}

pub async fn complete(
    State(state): State<Arc<AppState>>,
    Caller(principal): Caller,
    Path(id): Path<String>,
) -> ApiResult<Json<CompletedUpload>> {
    let completed = state
        .ingest
        .complete_upload_for(&id, &upload_actor(&principal))
        .await?;
    Ok(Json(completed))
}

pub async fn abort(
    State(state): State<Arc<AppState>>,
    Caller(principal): Caller,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    state
        .ingest
        .abort_upload_for(&id, &upload_actor(&principal))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn warc_error(err: IaError) -> ApiError {
    match err {
        IaError::Warc(message) => {
            ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "Invalid WARC", message)
        }
        IaError::Core(err) => ApiError::from(err),
        IaError::Ingest(err) => ApiError::from(err),
        IaError::Storage(err) => ApiError::from(err),
        other => {
            tracing::error!(error = %other, "WARC indexing failed");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal",
                "the WARC could not be indexed; see the server log",
            )
        }
    }
}

/// Finish a resumable upload and index its stored blob as a WARC.
pub async fn warc_import(
    State(state): State<Arc<AppState>>,
    Caller(principal): Caller,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let actor = upload_actor(&principal);
    let completed = state
        .ingest
        .complete_upload_for(&id, &actor)
        .await?;
    let upload = state.ingest.upload_for(&id, &actor).await?;
    let filename = upload.filename.clone();
    let lower = filename.to_ascii_lowercase();
    if !lower.ends_with(".warc") && !lower.ends_with(".warc.gz") {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid WARC",
            format!("{filename:?} is not a .warc or .warc.gz file"),
        ));
    }
    let item_id = upload.item_id.clone().ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal",
            "completed upload has no item",
        )
    })?;

    let directory = state.data_dir.join("tmp").join("warc");
    tokio::fs::create_dir_all(&directory).await?;
    let path = directory.join(format!("{}.part", localwayback_core::ids::new_id()));
    let copy = async {
        let mut reader = state.router.get(&completed.blob_hash, None).await?;
        let mut file = tokio::fs::File::create(&path).await?;
        tokio::io::copy(&mut reader, &mut file).await?;
        file.flush().await?;
        Ok::<(), ApiError>(())
    }
    .await;
    if let Err(err) = copy {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(err);
    }

    let result = async {
        localwayback_ia::validate_warc_file(&path, &filename).map_err(|message| {
            ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "Invalid WARC", message)
        })?;
        let service = IaService::from_ingest(state.ingest.clone()).map_err(|err| {
            tracing::error!(error = %err, "could not build the IA service for WARC indexing");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal",
                "could not prepare the WARC importer",
            )
        })?;
        service
            .index_warc_for_item(&path, &filename, &item_id, &completed.blob_hash)
            .await
            .map_err(warc_error)
    }
    .await;
    let _ = tokio::fs::remove_file(&path).await;

    let report = result?;
    Ok(Json(json!({
        "upload_id": id,
        "filename": report.filename,
        "item_id": report.item_id,
        "blob_hash": completed.blob_hash,
        "records": report.records,
        "responses": report.responses,
    })))
}
