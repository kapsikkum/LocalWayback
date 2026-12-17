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
use localwayback_core::CoreError;
use localwayback_core::jobs::JobRecord;
use localwayback_core::repos::tags;
use localwayback_ia::IaError;
use localwayback_ingest::service::{AppendResult, CompletedUpload, UploadCreated};
use localwayback_ingest::{CreateUploadRequest, UploadActor};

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

const JOB_COLUMNS: &str = "id, kind, payload_json, status, priority, attempts,
     max_attempts, run_after, in_flight_until, locked_by, locked_at, progress_json,
     last_error, parent_job_id, created_at, updated_at";

async fn warc_job_for_upload(state: &AppState, upload_id: &str) -> ApiResult<Option<JobRecord>> {
    let pattern = format!("%\"upload_id\":\"{upload_id}\"%");
    let sql = format!(
        "SELECT {JOB_COLUMNS} FROM jobs
         WHERE kind = ? AND payload_json LIKE ?
         ORDER BY created_at ASC LIMIT 1"
    );
    localwayback_core::db::query_as::<JobRecord>(&sql)
        .bind(localwayback_ia::WARC_INDEX)
        .bind(pattern)
        .fetch_optional(&state.pool)
        .await
        .map_err(|err| ApiError::from(CoreError::from(err)))
}

async fn enqueue_warc_job(
    state: &AppState,
    upload_id: &str,
    filename: &str,
    item_id: &str,
    blob_hash: &str,
) -> ApiResult<String> {
    let Some(queue) = state.jobs.as_ref() else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Service Unavailable",
            "the job queue is not running",
        ));
    };
    let payload = json!({
        "upload_id": upload_id,
        "filename": filename,
        "item_id": item_id,
        "blob_hash": blob_hash,
    });
    queue
        .enqueue(localwayback_ia::WARC_INDEX, &payload, 20)
        .await
        .map_err(ApiError::from)
}

fn upload_error(err: localwayback_ingest::IngestError) -> ApiError {
    ApiError::from(err)
}

fn ia_error(err: IaError) -> ApiError {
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

/// Finish a resumable upload as a WARC import and queue indexing.
pub async fn warc_import(
    State(state): State<Arc<AppState>>,
    Caller(principal): Caller,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let actor = upload_actor(&principal);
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
    if state.jobs.is_none() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Service Unavailable",
            "the job queue is not running",
        ));
    }
    if let Some(job) = warc_job_for_upload(&state, &id).await? {
        return Ok(Json(json!({
            "upload_id": id,
            "job_id": job.id,
            "item_id": upload.item_id,
            "filename": filename,
        })));
    }

    let (item_id, blob_hash) = match upload.state.as_str() {
        "complete" => {
            let item_id = upload.item_id.clone().ok_or_else(|| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal",
                    "completed upload has no item",
                )
            })?;
            let item = localwayback_core::repos::items::get(&state.pool, &item_id)
                .await?
                .ok_or_else(|| {
                    ApiError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Internal",
                        "completed upload item is missing",
                    )
                })?;
            if item.origin != "warc_import" || item.source_type != "warc_import" {
                localwayback_core::db::query(
                    "UPDATE items SET origin = 'warc_import', source_type = 'warc_import',
                     source_ref = ?, updated_at = ? WHERE id = ?",
                )
                .bind(&filename)
                .bind(localwayback_core::ids::now_ms())
                .bind(&item_id)
                .execute(&state.pool)
                .await
                .map_err(|err| ApiError::from(CoreError::from(err)))?;
            }
            tags::tag_item(&state.pool, &item_id, "source:warc").await?;
            let blob_hash = item.primary_blob_hash.unwrap_or_default();
            (item_id, blob_hash)
        }
        "open" => {
            let path = std::path::PathBuf::from(&upload.temp_path);
            let file_len = tokio::fs::metadata(&path)
                .await
                .map_err(|err| {
                    ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "Invalid Upload",
                        format!("could not read the upload: {err}"),
                    )
                })?
                .len();
            let received = u64::try_from(upload.received_bytes).unwrap_or(0);
            if file_len < received
                || upload.size_hint.is_some_and(|hint| {
                    let hint = u64::try_from(hint).unwrap_or(u64::MAX);
                    received != hint || file_len != hint
                })
            {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Invalid Upload",
                    "upload is incomplete",
                ));
            }
            localwayback_ia::validate_warc_file(&path, &filename).map_err(|message| {
                ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "Invalid WARC", message)
            })?;
            let digests = localwayback_ia::checksums::digest_file(&path)
                .await
                .map_err(ia_error)?;
            let existing =
                localwayback_ia::repo::warc_import_get(&state.pool, &filename, &digests.sha256)
                    .await?;
            if let Some(existing) = existing
                && let Some(existing_item) = existing.item_id
            {
                let completed = state
                    .ingest
                    .complete_upload_into_item_for(&id, &actor, &existing_item)
                    .await
                    .map_err(upload_error)?;
                let blob_hash = existing.blob_hash.unwrap_or(completed.blob_hash);
                (existing_item, blob_hash)
            } else {
                let completed = state
                    .ingest
                    .complete_warc_upload_for(&id, &actor)
                    .await
                    .map_err(upload_error)?;
                (completed.item_id, completed.blob_hash)
            }
        }
        "aborted" | "expired" => {
            return Err(ApiError::from(
                localwayback_ingest::IngestError::UploadGone(id.clone()),
            ));
        }
        "completing" => {
            let completed = state
                .ingest
                .complete_warc_upload_for(&id, &actor)
                .await
                .map_err(upload_error)?;
            (completed.item_id, completed.blob_hash)
        }
        other => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "Conflict",
                format!("upload {id} is in unexpected state {other}"),
            ));
        }
    };
    let job_id = enqueue_warc_job(&state, &id, &filename, &item_id, &blob_hash).await?;
    Ok(Json(json!({
        "upload_id": id,
        "job_id": job_id,
        "item_id": item_id,
        "blob_hash": blob_hash,
        "filename": filename,
    })))
}

/// Poll the WARC indexing job for an upload owned by the caller (or an admin).
pub async fn warc_status(
    State(state): State<Arc<AppState>>,
    Caller(principal): Caller,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let actor = upload_actor(&principal);
    let upload = state.ingest.upload_for(&id, &actor).await?;
    let job = warc_job_for_upload(&state, &id)
        .await?
        .ok_or_else(|| ApiError::not_found("WARC indexing job"))?;
    let progress: Option<serde_json::Value> = job
        .progress_json
        .as_deref()
        .and_then(|json| serde_json::from_str(json).ok());
    let item_id = progress
        .as_ref()
        .and_then(|value| value.get("item_id"))
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .or_else(|| upload.item_id.clone());
    let records = progress
        .as_ref()
        .and_then(|value| value.get("records"))
        .and_then(|value| value.as_u64());
    let responses = progress
        .as_ref()
        .and_then(|value| value.get("responses"))
        .and_then(|value| value.as_u64());
    let error = if matches!(job.status.as_str(), "failed" | "dead" | "cancelled") {
        job.last_error.clone()
    } else {
        None
    };
    Ok(Json(json!({
        "upload_id": id,
        "job_id": job.id,
        "status": job.status,
        "item_id": item_id,
        "filename": upload.filename,
        "records": records,
        "responses": responses,
        "progress": progress,
        "error": error,
    })))
}
