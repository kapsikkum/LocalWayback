//! `/api/v1/admin/dht`: DHT state, filters and blocklist management.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use localwayback_torrent::dht;
use localwayback_torrent::gate;
use serde::Deserialize;
use serde_json::json;

use crate::AppState;
use crate::api::{ApiError, ApiResult};

#[derive(Debug, Deserialize)]
pub struct LimitQuery {
    limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct ImportRequest {
    hashes: Option<Vec<String>>,
    csv: Option<String>,
    reason: Option<String>,
    source: Option<String>,
}

async fn require(state: &AppState) -> ApiResult<()> {
    if !gate::effective_torrents(&state.pool, &state.config).await {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "Torrent support disabled",
            "torrent support is disabled; set [torrents] enabled = true and acknowledge at /setup/torrents",
        ));
    }
    if !gate::effective_dht(&state.pool, &state.config).await {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "DHT disabled",
            "DHT support is disabled; set [torrents] dht_enabled = true and acknowledge at /setup/torrents/dht",
        ));
    }
    Ok(())
}

pub async fn summary(
    State(state): State<Arc<AppState>>,
    Query(_query): Query<LimitQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&state).await?;
    let status = gate::status(&state.pool, &state.config).await?;
    let summary = dht::repo::summary(&state.pool).await?;
    let runs = dht::repo::recent_runs(&state.pool, 20).await?;
    Ok(Json(json!({
        "state": {
            "torrents_enabled": status.effective,
            "dht_enabled": status.dht_effective,
            "acknowledged_at": status.acknowledged_at,
            "dht_acknowledged_at": status.dht_acknowledged_at,
        },
        "summary": summary,
        "runs": runs,
        "filters": {
            "min_size_bytes": state.config.torrents.min_size_bytes,
            "max_size_bytes": state.config.torrents.max_size_bytes,
            "max_files": state.config.torrents.max_files,
            "extension_allow": state.config.torrents.extension_allow,
            "extension_deny": state.config.torrents.extension_deny,
            "name_include": state.config.torrents.name_include,
            "name_exclude": state.config.torrents.name_exclude,
        },
        "rates": {
            "max_infohashes_per_hour": state.config.torrents.max_infohashes_per_hour,
            "max_outstanding_queries": state.config.torrents.max_outstanding_queries,
            "query_timeout_ms": state.config.torrents.query_timeout_ms,
            "metadata_peer_attempts": state.config.torrents.metadata_peer_attempts,
        },
    })))
}

pub async fn blocklist(
    State(state): State<Arc<AppState>>,
    Query(query): Query<LimitQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&state).await?;
    let entries = dht::repo::blocklist(&state.pool, query.limit.unwrap_or(500)).await?;
    Ok(Json(json!({"blocklist": entries})))
}

pub async fn import_blocklist(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ImportRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&state).await?;
    let mut added = 0u64;
    let mut rejected = 0u64;
    let reason = request.reason.as_deref();
    let source = request.source.as_deref().unwrap_or("api");
    for value in request.hashes.unwrap_or_default() {
        if dht::repo::add_blocklist(&state.pool, value.trim(), reason, Some(source)).await? {
            added += 1;
        } else {
            rejected += 1;
        }
    }
    if let Some(csv) = request.csv {
        for line in csv.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.splitn(2, ',');
            let hash = parts.next().unwrap_or_default().trim();
            let line_reason = parts
                .next()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if dht::repo::add_blocklist(&state.pool, hash, line_reason.or(reason), Some(source))
                .await?
            {
                added += 1;
            } else {
                rejected += 1;
            }
        }
    }
    Ok(Json(json!({"added": added, "rejected": rejected})))
}

pub async fn remove_blocklist(
    State(state): State<Arc<AppState>>,
    Path(hash): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&state).await?;
    let removed = dht::repo::remove_blocklist(&state.pool, &hash).await?;
    if !removed {
        return Err(ApiError::not_found(format!("blocklist entry {hash}")));
    }
    Ok(Json(json!({"removed": true})))
}
