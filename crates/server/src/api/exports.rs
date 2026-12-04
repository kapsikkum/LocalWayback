//! Export API: queue BagIt/JSONL builds and stream finished artifacts.

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use localwayback_export::{
    ExportError, ExportFormat, ExportScope, ExportService, download_name, repo, scope::state, tar,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::io::ReaderStream;

use crate::AppState;
use crate::api::{ApiError, ApiResult};

fn service(state: &AppState) -> Arc<ExportService> {
    ExportService::new(
        state.pool.clone(),
        state.router.clone(),
        state.data_dir.clone(),
    )
}

fn map_error(err: ExportError) -> ApiError {
    match err {
        ExportError::NotFound(detail) => ApiError::not_found(detail),
        ExportError::InvalidInput(detail) => {
            ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "Invalid Input", detail)
        }
        ExportError::Conflict(detail) => ApiError::conflict(detail),
        ExportError::Cancelled => ApiError::new(StatusCode::CONFLICT, "Conflict", "cancelled"),
        ExportError::Storage(err) => {
            ApiError::new(StatusCode::BAD_GATEWAY, "Storage", err.to_string())
        }
        other => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Export",
            other.to_string(),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateBody {
    pub scope: ExportScope,
    pub format: ExportFormat,
}

#[derive(Debug, Serialize)]
pub struct Created {
    pub export_id: String,
    pub state: String,
}

pub async fn create(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateBody>,
) -> ApiResult<(StatusCode, Json<Created>)> {
    let Some(queue) = state.jobs.clone() else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Unavailable",
            "the job queue is not running in this process",
        ));
    };
    let service = service(&state);
    let record = service
        .queue(&*queue, &body.scope, body.format)
        .await
        .map_err(map_error)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(Created {
            export_id: record.id,
            state: record.state,
        }),
    ))
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub limit: Option<i64>,
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let service = service(&state);
    let records = service
        .recent(query.limit.unwrap_or(20))
        .await
        .map_err(map_error)?;
    Ok(Json(json!({
        "exports": records.iter().map(view).collect::<Vec<_>>(),
    })))
}

pub async fn detail(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let record = repo::get(&state.pool, &id)
        .await
        .map_err(map_error)?
        .ok_or_else(|| ApiError::not_found(format!("export {id}")))?;
    Ok(Json(view(&record)))
}

fn view(record: &localwayback_export::ExportRecord) -> serde_json::Value {
    let progress: Option<serde_json::Value> = record
        .progress_json
        .as_deref()
        .and_then(|value| serde_json::from_str(value).ok());
    json!({
        "export_id": record.id,
        "scope": {
            "kind": record.scope_kind,
            "id": record.scope_id,
            "label": record.scope_label,
        },
        "format": record.format,
        "state": record.state,
        "bytes": record.bytes,
        "items": record.item_count,
        "path": record.path,
        "etag": record.artifact_sha256,
        "progress": progress,
        "error": record.error,
        "job_id": record.job_id,
        "created_at": record.created_at,
        "finished_at": record.finished_at,
        "download_url": if record.state == state::SUCCEEDED {
            Some(format!("/api/v1/exports/{}/download", record.id))
        } else {
            None
        },
    })
}

pub async fn download(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let record = repo::get(&state.pool, &id)
        .await
        .map_err(map_error)?
        .ok_or_else(|| ApiError::not_found(format!("export {id}")))?;
    if record.state != state::SUCCEEDED {
        return Err(ApiError::conflict(format!(
            "export {id} is {}; no artifact yet",
            record.state
        )));
    }
    let service = service(&state);
    let path = service.artifact(&record).await.map_err(map_error)?;
    let format = record.format.parse::<ExportFormat>().map_err(|err| {
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "Export", err.to_string())
    })?;

    let etag = record.artifact_sha256.clone().unwrap_or_default();
    if !etag.is_empty()
        && headers
            .get(IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value.split(',').map(str::trim).any(|candidate| {
                    candidate == "*" || candidate.trim_matches('"') == etag.as_str()
                })
            })
    {
        return Ok(StatusCode::NOT_MODIFIED.into_response());
    }

    let filename = ascii_header_name(&download_name(&record));
    let mut response = match format {
        ExportFormat::Jsonl => {
            let file_path = path.join("items.jsonl");
            let meta = tokio::fs::metadata(&file_path).await.map_err(|err| {
                ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "Export", err.to_string())
            })?;
            let file = tokio::fs::File::open(&file_path).await.map_err(|err| {
                ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "Export", err.to_string())
            })?;
            let mut response = Response::new(Body::from_stream(ReaderStream::new(file)));
            response.headers_mut().insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(&meta.len().to_string())
                    .unwrap_or_else(|_| HeaderValue::from_static("0")),
            );
            response
        }
        ExportFormat::Bagit => {
            let (reader, writer) = tokio::io::duplex(64 * 1024);
            let root = path.clone();
            tokio::spawn(async move {
                let mut writer = writer;
                if let Err(err) = tar::write_tar(&root, &mut writer).await {
                    tracing::warn!(export = %root.display(), error = %err, "tar stream failed");
                }
            });
            Response::new(Body::from_stream(ReaderStream::new(reader)))
        }
    };
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static(format.content_type()),
    );
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(CONTENT_DISPOSITION, value);
    }
    if !etag.is_empty()
        && let Ok(value) = HeaderValue::from_str(&format!("\"{etag}\""))
    {
        headers.insert(ETAG, value);
    }
    Ok(response)
}

/// Header-safe filename: ASCII only, no separators or CR/LF.
fn ascii_header_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    out = out.trim_matches('.').to_string();
    if out.is_empty() {
        out = "export.bin".to_string();
    }
    out
}
