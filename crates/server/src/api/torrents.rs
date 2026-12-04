//! `/api/v1/torrents`: metadata upload, magnet/IA ingest and `.torrent` download.

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use localwayback_torrent::{
    MAX_TORRENT_BYTES, SourceSpec, TorrentFilter, TorrentService, gate, model::DownloadPolicy,
};
use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncReadExt;

use crate::AppState;
use crate::api::{ApiError, ApiResult};

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    source: Option<String>,
    state: Option<String>,
    kind: Option<String>,
    size: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct MagnetRequest {
    magnet: String,
}

#[derive(Debug, Deserialize)]
pub struct IaRequest {
    identifier: String,
}

#[derive(Debug, Deserialize)]
pub struct PolicyRequest {
    download_policy: String,
}

fn service(state: &AppState) -> TorrentService {
    TorrentService::new(state.pool.clone(), state.ingest.clone())
}

async fn require(state: &AppState) -> ApiResult<()> {
    if !gate::effective_torrents(&state.pool, &state.config).await {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "Torrent support disabled",
            "torrent support is disabled; set [torrents] enabled = true and acknowledge at /setup/torrents",
        ));
    }
    Ok(())
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&state).await?;
    let filter = TorrentFilter {
        source: query.source.filter(|value| !value.is_empty()),
        state: query.state.filter(|value| !value.is_empty()),
        kind: query.kind.filter(|value| !value.is_empty()),
        size: query.size.filter(|value| !value.is_empty()),
    };
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let offset = query.offset.unwrap_or(0).max(0);
    let torrents = localwayback_torrent::repo::list(&state.pool, &filter, limit, offset).await?;
    let total = localwayback_torrent::repo::count(&state.pool, &filter).await?;
    Ok(Json(json!({
        "torrents": torrents,
        "total": total,
        "limit": limit,
        "offset": offset,
    })))
}

pub async fn upload(
    State(state): State<Arc<AppState>>,
    mut multipart: Multipart,
) -> ApiResult<Json<localwayback_torrent::TorrentIngestResult>> {
    require(&state).await?;
    let body_limit = usize::try_from(state.config.server.request_body_limit_bytes)
        .unwrap_or(MAX_TORRENT_BYTES)
        .saturating_sub(64 * 1024)
        .min(MAX_TORRENT_BYTES);
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|err| ApiError::bad_request(format!("invalid multipart body: {err}")))?
    {
        let Some(filename) = field.file_name().map(str::to_string) else {
            continue;
        };
        let bytes = field
            .bytes()
            .await
            .map_err(|err| ApiError::bad_request(format!("could not read file field: {err}")))?;
        if bytes.is_empty() {
            return Err(ApiError::bad_request("uploaded .torrent is empty"));
        }
        if bytes.len() > body_limit {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Payload Too Large",
                format!("torrent metadata exceeds the {body_limit} byte limit"),
            ));
        }
        let result = service(&state)
            .add_bytes(
                bytes.to_vec(),
                &filename,
                SourceSpec::upload(filename.clone()),
                "api",
            )
            .await?;
        return Ok(Json(result));
    }
    Err(ApiError::bad_request(
        "multipart upload needs a file field containing a .torrent",
    ))
}

pub async fn add_magnet(
    State(state): State<Arc<AppState>>,
    Json(request): Json<MagnetRequest>,
) -> ApiResult<Json<localwayback_torrent::TorrentIngestResult>> {
    require(&state).await?;
    let result = service(&state).add_magnet(request.magnet.trim()).await?;
    Ok(Json(result))
}

pub async fn add_ia(
    State(state): State<Arc<AppState>>,
    Json(request): Json<IaRequest>,
) -> ApiResult<Json<localwayback_torrent::TorrentIngestResult>> {
    require(&state).await?;
    let result = service(&state).add_ia(request.identifier.trim()).await?;
    Ok(Json(result))
}

pub async fn detail(
    State(state): State<Arc<AppState>>,
    Path(info_hash): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&state).await?;
    let detail = service(&state)
        .detail(&info_hash)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("torrent {info_hash}")))?;
    Ok(Json(json!({
        "torrent": detail.torrent,
        "files": detail.files,
        "trackers": detail.trackers,
        "webseeds": detail.webseeds,
        "sources": detail.sources,
        "content_archived": detail.torrent.bytes_held > 0,
    })))
}

pub async fn set_policy(
    State(state): State<Arc<AppState>>,
    Path(info_hash): Path<String>,
    Json(request): Json<PolicyRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&state).await?;
    let policy: DownloadPolicy =
        request
            .download_policy
            .parse()
            .map_err(|err: localwayback_torrent::TorrentError| {
                ApiError::bad_request(err.to_string())
            })?;
    let changed = localwayback_torrent::repo::set_policy(
        &state.pool,
        &info_hash,
        policy.as_str(),
        localwayback_core::ids::now_ms(),
    )
    .await?;
    if !changed {
        return Err(ApiError::not_found(format!("torrent {info_hash}")));
    }
    Ok(Json(json!({ "download_policy": policy.as_str() })))
}

pub async fn torrent_file(
    State(state): State<Arc<AppState>>,
    Path(info_hash): Path<String>,
) -> ApiResult<Response> {
    require(&state).await?;
    let torrent = localwayback_torrent::repo::get(&state.pool, &info_hash)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("torrent {info_hash}")))?;
    let blob_hash = torrent
        .torrent_blob_hash
        .ok_or_else(|| ApiError::not_found("this torrent has no archived .torrent blob"))?;
    let mut reader = state
        .router
        .get(&blob_hash, None)
        .await
        .map_err(|err| ApiError::new(StatusCode::BAD_GATEWAY, "Storage", err.to_string()))?;
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .await
        .map_err(|err| ApiError::new(StatusCode::BAD_GATEWAY, "Storage", err.to_string()))?;
    let filename = crate::api::raw::safe_filename(
        &format!("{}.torrent", torrent.info_hash),
        "torrent.torrent",
    );
    let length = bytes.len();
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-bittorrent"),
    );
    headers.insert(
        CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("0")),
    );
    headers.insert(
        CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
            .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );
    Ok(response.into_response())
}
