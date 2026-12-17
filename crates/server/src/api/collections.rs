//! Collection REST handlers.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;

use localwayback_auth::Viewer;
use localwayback_core::repos::collections::{self, CollectionRecord};
use localwayback_core::validation::validate_collection_name;

use crate::AppState;
use crate::api::{ApiError, ApiResult, parse_visibility, require_item, resolve_collection};

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub parent: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CollectionList {
    pub collections: Vec<CollectionRecord>,
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<CollectionList>> {
    let collections = match query.parent.as_deref() {
        Some(value) if !value.is_empty() => {
            let parent = resolve_collection(&state.pool, value).await?;
            collections::children_with_visibility(&state.pool, Some(&parent), access).await?
        }
        _ => collections::list_visible(&state.pool, access).await?,
    };
    Ok(Json(CollectionList { collections }))
}

#[derive(Debug, Deserialize)]
pub struct CreateBody {
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
}

pub async fn create(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateBody>,
) -> ApiResult<(StatusCode, Json<CollectionRecord>)> {
    if !collections::valid_slug(&body.slug) {
        return Err(ApiError::bad_request(
            "slug must be 1..=64 lower-case letters, digits or '-'",
        ));
    }
    if let Err(message) = validate_collection_name(&body.name) {
        return Err(ApiError::bad_request(message));
    }
    let parent = match body.parent.as_deref() {
        Some(value) if !value.is_empty() => Some(resolve_collection(&state.pool, value).await?),
        _ => None,
    };
    let id = collections::create(
        &state.pool,
        &body.slug,
        body.name.trim(),
        body.description.as_deref(),
        parent.as_deref(),
        "public",
    )
    .await?;
    let record = collections::get(&state.pool, &id)
        .await?
        .ok_or_else(|| ApiError::not_found("collection"))?;
    Ok((StatusCode::CREATED, Json(record)))
}

#[derive(Debug, Serialize)]
pub struct CollectionDetail {
    #[serde(flatten)]
    pub collection: CollectionRecord,
    pub children: Vec<CollectionRecord>,
    pub item_count: i64,
}

pub async fn detail(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Path(id): Path<String>,
) -> ApiResult<Json<CollectionDetail>> {
    let collection = collections::get_visible(&state.pool, &id, access)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("collection {id}")))?;
    let children = collections::children_with_visibility(&state.pool, Some(&id), access).await?;
    let item_count = collections::item_count(&state.pool, &id, access).await?;
    Ok(Json(CollectionDetail {
        collection,
        children,
        item_count,
    }))
}

#[derive(Debug, Deserialize)]
pub struct UpdateBody {
    pub name: Option<String>,
    pub description: Option<String>,
    /// Empty string clears the parent.
    pub parent: Option<String>,
    pub default_tier: Option<String>,
    pub visibility: Option<String>,
}

pub async fn update(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<UpdateBody>,
) -> ApiResult<Json<CollectionRecord>> {
    if let Some(name) = &body.name
        && let Err(message) = validate_collection_name(name)
    {
        return Err(ApiError::bad_request(message));
    }
    let visibility = match body.visibility.as_deref() {
        Some(value) => Some(parse_visibility(value)?),
        None => None,
    };
    let parent_id: Option<Option<String>> = match body.parent.as_deref() {
        None => None,
        Some("") => Some(None),
        Some(value) => Some(Some(resolve_collection(&state.pool, value).await?)),
    };
    let parent_ref = match &parent_id {
        None => None,
        Some(None) => Some(None),
        Some(Some(parent)) => Some(Some(parent.as_str())),
    };

    let updated = collections::update(
        &state.pool,
        &id,
        body.name.as_deref(),
        body.description.as_deref(),
        parent_ref,
        body.default_tier.as_deref(),
        visibility.as_deref(),
    )
    .await?;
    updated
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("collection {id}")))
}

pub async fn delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let deleted = collections::delete(&state.pool, &id).await?;
    if !deleted {
        return Err(ApiError::not_found(format!("collection {id}")));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn for_item(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    require_item(&state, &id, access).await?;
    let collections = collections::for_item(&state.pool, &id).await?;
    Ok(Json(json!({ "collections": collections })))
}

#[derive(Debug, Deserialize)]
pub struct AttachBody {
    pub collection: String,
}

pub async fn attach(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Path(id): Path<String>,
    Json(body): Json<AttachBody>,
) -> ApiResult<StatusCode> {
    require_item(&state, &id, access).await?;
    let collection_id = resolve_collection(&state.pool, &body.collection).await?;
    collections::attach_item(&state.pool, &id, &collection_id).await?;
    localwayback_core::search::refresh_item(&state.pool, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn detach(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Path((id, collection_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    require_item(&state, &id, access).await?;
    collections::detach_item(&state.pool, &id, &collection_id).await?;
    localwayback_core::search::refresh_item(&state.pool, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}
