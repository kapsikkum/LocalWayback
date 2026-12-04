//! Search REST handler.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use serde_json::json;

use localwayback_auth::Viewer;
use localwayback_core::repos::tags;
use localwayback_core::search::{self, Facets, SearchFilter};

use crate::AppState;
use crate::api::{ApiError, ApiResult, parse_media_kind, parse_origin, resolve_collection};

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    pub q: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub origin: Option<String>,
    pub media_kind: Option<String>,
    pub collection: Option<String>,
    pub tag: Option<String>,
    pub facets: Option<bool>,
}

pub async fn search(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let text = query.q.unwrap_or_default();
    if text.trim().is_empty() {
        return Err(ApiError::bad_request("q is required"));
    }
    let collection_id = match query.collection.as_deref() {
        Some(value) if !value.is_empty() => Some(resolve_collection(&state.pool, value).await?),
        _ => None,
    };
    let filter = SearchFilter {
        origin: query.origin.as_deref().map(parse_origin).transpose()?,
        media_kind: query
            .media_kind
            .as_deref()
            .map(parse_media_kind)
            .transpose()?,
        collection_id,
        tag: query.tag.as_deref().map(|value| {
            let (namespace, tag_value) = tags::split_tag(value);
            (namespace.to_string(), tag_value.to_string())
        }),
        ..Default::default()
    };
    let page = search::search(
        &state.pool,
        &text,
        &filter,
        query.limit.unwrap_or(50),
        query.offset.unwrap_or(0),
        access,
    )
    .await?;
    let facets: Option<Facets> = if query.facets.unwrap_or(true) {
        Some(search::facets(&state.pool, &text, access).await?)
    } else {
        None
    };

    Ok(Json(json!({
        "query": text,
        "total": page.total,
        "items": page.items,
        "facets": facets,
    })))
}
