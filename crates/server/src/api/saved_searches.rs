//! Saved-search API (§11).
//!
//! Authenticated callers see and edit their own saved searches; administrators
//! may see all. With auth disabled the single operator owns rows with a NULL
//! `user_id`. Feeds are minted here and served by [`super::feeds`].

use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use localwayback_auth::AuthPrincipal;
use localwayback_core::repos::saved_searches::{
    self, NewSavedSearch, SavedSearchFilters, SavedSearchPatch, SavedSearchRecord,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::AppState;
use crate::api::{ApiError, ApiResult};

fn operator_mode(state: &AppState) -> bool {
    !state.auth.enabled()
}

fn caller(principal: Option<Extension<AuthPrincipal>>) -> AuthPrincipal {
    principal
        .map(|Extension(principal)| principal)
        .unwrap_or_else(|| AuthPrincipal::anonymous(false))
}

fn require_caller(state: &AppState, principal: &AuthPrincipal) -> ApiResult<Option<String>> {
    if operator_mode(state) {
        return Ok(None);
    }
    if !principal.authenticated {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "Authentication required",
            "sign in to manage saved searches",
        ));
    }
    Ok(principal.user_id.clone())
}

fn may_manage(state: &AppState, principal: &AuthPrincipal, record: &SavedSearchRecord) -> bool {
    if operator_mode(state) || principal.is_admin() {
        return true;
    }
    principal.authenticated
        && principal.user_id.is_some()
        && record.user_id.as_deref() == principal.user_id.as_deref()
}

async fn owned_record(
    state: &AppState,
    principal: &AuthPrincipal,
    id: &str,
) -> ApiResult<SavedSearchRecord> {
    let record = saved_searches::get(&state.pool, id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("saved search {id}")))?;
    if !may_manage(state, principal, &record) {
        // Do not reveal that another user's saved search exists.
        return Err(ApiError::not_found(format!("saved search {id}")));
    }
    Ok(record)
}

#[derive(Debug, Deserialize)]
pub struct CreateBody {
    pub name: String,
    pub query: String,
    #[serde(default)]
    pub filters: Option<SavedSearchFilters>,
    pub sort: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateBody {
    pub name: Option<String>,
    pub query: Option<String>,
    pub filters: Option<SavedSearchFilters>,
    pub sort: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct FeedTokenResponse {
    pub token: String,
    pub rss_url: String,
    pub atom_url: String,
    pub scopes: Vec<String>,
}

fn feed_urls(state: &AppState, token: &str) -> (String, String) {
    let base = state.config.server.base_url.trim_end_matches('/');
    (
        format!("{base}/feeds/search/{token}.xml"),
        format!("{base}/feeds/search/{token}.atom"),
    )
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
) -> ApiResult<Json<Vec<SavedSearchRecord>>> {
    let principal = caller(principal);
    let owner = require_caller(&state, &principal)?;
    let all = operator_mode(&state) || principal.is_admin();
    let rows = saved_searches::list(&state.pool, owner.as_deref(), all).await?;
    Ok(Json(rows))
}

pub async fn create(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
    Json(body): Json<CreateBody>,
) -> ApiResult<(StatusCode, Json<SavedSearchRecord>)> {
    let principal = caller(principal);
    let owner = require_caller(&state, &principal)?;
    let record = saved_searches::create(
        &state.pool,
        owner.as_deref(),
        &NewSavedSearch {
            name: body.name,
            query: body.query,
            filters: body.filters.unwrap_or_default(),
            sort: body.sort.unwrap_or_else(|| "relevance".to_string()),
        },
    )
    .await?;
    Ok((StatusCode::CREATED, Json(record)))
}

pub async fn update(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
    Path(id): Path<String>,
    Json(body): Json<UpdateBody>,
) -> ApiResult<Json<SavedSearchRecord>> {
    let principal = caller(principal);
    require_caller(&state, &principal)?;
    owned_record(&state, &principal, &id).await?;
    let record = saved_searches::update(
        &state.pool,
        &id,
        &SavedSearchPatch {
            name: body.name,
            query: body.query,
            filters: body.filters,
            sort: body.sort,
        },
    )
    .await?;
    Ok(Json(record))
}

pub async fn delete(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let principal = caller(principal);
    require_caller(&state, &principal)?;
    owned_record(&state, &principal, &id).await?;
    let deleted = saved_searches::delete(&state.pool, &id).await?;
    Ok(Json(json!({ "deleted": deleted })))
}

/// Return a new read-only feed token exactly once. Minting rotates any previous
/// token for this saved search.
pub async fn mint_feed_token(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let principal = caller(principal);
    require_caller(&state, &principal)?;
    owned_record(&state, &principal, &id).await?;
    let token = saved_searches::mint_feed_token(&state.pool, &id).await?;
    let (rss_url, atom_url) = feed_urls(&state, &token);
    let payload = Json(FeedTokenResponse {
        token,
        rss_url,
        atom_url,
        // Feed tokens are not API tokens: they only read this one feed.
        scopes: vec!["read".to_string()],
    });
    // The body carries the only copy of the secret; never let a cache keep it.
    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        payload,
    )
        .into_response())
}

pub async fn revoke_feed_token(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let principal = caller(principal);
    require_caller(&state, &principal)?;
    owned_record(&state, &principal, &id).await?;
    let revoked = saved_searches::revoke_feed_token(&state.pool, &id).await?;
    if !revoked {
        return Err(ApiError::not_found("this saved search has no feed token"));
    }
    Ok(Json(json!({ "revoked": true })))
}
