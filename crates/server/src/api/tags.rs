//! Tag REST handlers.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::json;

use localwayback_auth::Viewer;
use localwayback_core::repos::tags::{self, TagCount};
use localwayback_core::search;
use localwayback_core::validation::validate_tag_count;

use crate::AppState;
use crate::api::{ApiError, ApiResult, require_item, tag_strings};

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub namespace: Option<String>,
    pub limit: Option<i64>,
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let counts: Vec<TagCount> = tags::list_with_counts(
        &state.pool,
        query.namespace.as_deref(),
        query.limit.unwrap_or(100),
        access,
    )
    .await?;
    // Namespaces are derived from visible tags for public callers so a
    // namespace used only by hidden items is not disclosed.
    let namespaces = if access.is_privileged() {
        tags::namespaces(&state.pool).await?
    } else {
        let mut derived: Vec<String> = counts.iter().map(|tag| tag.namespace.clone()).collect();
        derived.sort();
        derived.dedup();
        derived
    };
    Ok(Json(json!({ "tags": counts, "namespaces": namespaces })))
}

pub async fn for_item(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    require_item(&state, &id, access).await?;
    let tags = tag_strings(tags::for_item(&state.pool, &id).await?);
    Ok(Json(json!({ "tags": tags })))
}

#[derive(Debug, Deserialize)]
pub struct AttachBody {
    /// Accepts `{"tags": ["year:1998"]}` or `{"tag": "year:1998"}`.
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub tag: Option<String>,
}

pub async fn attach(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Path(id): Path<String>,
    Json(body): Json<AttachBody>,
) -> ApiResult<Json<serde_json::Value>> {
    require_item(&state, &id, access).await?;
    let mut requested = body.tags;
    if let Some(tag) = body.tag {
        requested.push(tag);
    }
    if requested.is_empty() {
        return Err(ApiError::bad_request("no tags supplied"));
    }
    if let Err(message) = validate_tag_count(requested.len()) {
        return Err(ApiError::bad_request(message));
    }
    for tag in &requested {
        if !tags::valid_tag(tag) {
            return Err(ApiError::bad_request(format!(
                "invalid tag {:?}",
                tag.chars().take(64).collect::<String>()
            )));
        }
    }
    for tag in &requested {
        tags::tag_item(&state.pool, &id, tag).await?;
    }
    search::refresh_item(&state.pool, &id).await?;
    let current = tag_strings(tags::for_item(&state.pool, &id).await?);
    Ok(Json(json!({ "tags": current })))
}

pub async fn detach(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Path((id, tag)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    require_item(&state, &id, access).await?;
    tags::untag_item(&state.pool, &id, &tag).await?;
    search::refresh_item(&state.pool, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}
