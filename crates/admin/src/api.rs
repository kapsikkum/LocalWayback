//! JSON admin API.
//!
//! Canonical paths live under `/api/v1/admin/`. The HTML console shares the
//! same commands but owns its own POST routes so forms can redirect.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::middleware;
use axum::response::Response;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::commands;
use crate::error::AdminError;
use crate::queries::{self, AuditFilter, JobFilter};
use crate::state::AdminState;

#[derive(Debug, Default, Deserialize)]
pub struct JobListQuery {
    pub status: Option<String>,
    pub kind: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct AuditQuery {
    pub actor: Option<String>,
    pub action: Option<String>,
    pub since: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct LimitQuery {
    pub limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ScrubRequest {
    pub tier: Option<String>,
    pub sample_pct: Option<u8>,
    pub limit: Option<i64>,
}

/// Build the admin API router. Mount it beside `/api/v1` with
/// `app.merge(localwayback_admin::router(state))`.
pub fn router(state: Arc<AdminState>) -> Router {
    Router::new()
        .route("/api/v1/admin/jobs", get(list_jobs))
        .route("/api/v1/admin/jobs/{id}", get(job_detail))
        .route("/api/v1/admin/jobs/{id}/retry", post(retry_job))
        .route("/api/v1/admin/jobs/{id}/cancel", post(cancel_job))
        .route("/api/v1/admin/jobs/kinds/{kind}/pause", post(pause_kind))
        .route("/api/v1/admin/jobs/kinds/{kind}/resume", post(resume_kind))
        .route("/api/v1/admin/integrity/summary", get(integrity_summary))
        .route("/api/v1/admin/integrity/quarantine", get(quarantine))
        .route("/api/v1/admin/integrity/trash", get(trash))
        .route("/api/v1/admin/integrity/scrub", post(scrub))
        .route("/api/v1/admin/integrity/doctor", post(doctor))
        .route(
            "/api/v1/admin/integrity/quarantine/{id}/adopt",
            post(adopt_quarantine),
        )
        .route(
            "/api/v1/admin/integrity/quarantine/{id}/purge",
            post(purge_quarantine),
        )
        .route("/api/v1/admin/blobs/{hash}", get(blob))
        .route("/api/v1/admin/blobs/{hash}/verify", post(blob_verify))
        .route("/api/v1/admin/storage", get(storage))
        .route("/api/v1/admin/audit", get(audit))
        .route("/api/v1/admin/stats", get(stats))
        .layer(middleware::from_fn_with_state(state.clone(), gate))
        .with_state(state)
}

async fn gate(
    State(state): State<Arc<AdminState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    match state.ensure_enabled() {
        Ok(()) => next.run(request).await,
        Err(err) => axum::response::IntoResponse::into_response(err),
    }
}

async fn list_jobs(
    State(state): State<Arc<AdminState>>,
    Query(query): Query<JobListQuery>,
) -> Result<Json<queries::JobPage>, AdminError> {
    let filter = JobFilter {
        status: query.status,
        kind: query.kind,
    };
    let page = queries::list_jobs(
        &state.pool,
        &filter,
        query.cursor.as_deref(),
        query.limit.unwrap_or(50),
    )
    .await?;
    Ok(Json(page))
}

async fn job_detail(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<queries::JobDetail>, AdminError> {
    Ok(Json(queries::job_detail(&state.pool, &id).await?))
}

async fn retry_job(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<commands::JobAction>, AdminError> {
    Ok(Json(commands::retry_job(&state, &id).await?))
}

async fn cancel_job(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<commands::JobAction>, AdminError> {
    Ok(Json(commands::cancel_job(&state, &id).await?))
}

async fn pause_kind(
    State(state): State<Arc<AdminState>>,
    Path(kind): Path<String>,
) -> Result<Json<commands::JobKindAction>, AdminError> {
    Ok(Json(commands::pause_kind(&state, &kind).await?))
}

async fn resume_kind(
    State(state): State<Arc<AdminState>>,
    Path(kind): Path<String>,
) -> Result<Json<commands::JobKindAction>, AdminError> {
    Ok(Json(commands::resume_kind(&state, &kind).await?))
}

async fn integrity_summary(
    State(state): State<Arc<AdminState>>,
) -> Result<Json<queries::IntegritySummary>, AdminError> {
    Ok(Json(queries::integrity_summary(&state.pool).await?))
}

async fn quarantine(
    State(state): State<Arc<AdminState>>,
    Query(query): Query<LimitQuery>,
) -> Result<Json<Value>, AdminError> {
    let entries = queries::quarantined(&state.pool, query.limit.unwrap_or(100)).await?;
    Ok(Json(json!({"quarantine": entries})))
}

async fn trash(
    State(state): State<Arc<AdminState>>,
    Query(query): Query<LimitQuery>,
) -> Result<Json<Value>, AdminError> {
    let entries = queries::trash_entries(&state.pool, query.limit.unwrap_or(100)).await?;
    Ok(Json(json!({"trash": entries})))
}

async fn scrub(
    State(state): State<Arc<AdminState>>,
    body: Option<Json<ScrubRequest>>,
) -> Result<Json<commands::EnqueuedJob>, AdminError> {
    let request = body.map(|Json(value)| value).unwrap_or_default();
    Ok(Json(
        commands::enqueue_scrub(&state, request.tier, request.sample_pct, request.limit).await?,
    ))
}

async fn doctor(
    State(state): State<Arc<AdminState>>,
) -> Result<Json<commands::EnqueuedJob>, AdminError> {
    Ok(Json(commands::enqueue_doctor(&state).await?))
}

async fn adopt_quarantine(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<commands::QuarantineAction>, AdminError> {
    Ok(Json(commands::adopt_quarantine(&state, &id).await?))
}

async fn purge_quarantine(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<commands::QuarantineAction>, AdminError> {
    Ok(Json(commands::purge_quarantine(&state, &id).await?))
}

async fn blob(
    State(state): State<Arc<AdminState>>,
    Path(hash): Path<String>,
) -> Result<Json<queries::BlobDetail>, AdminError> {
    Ok(Json(queries::blob_detail(&state.pool, &hash).await?))
}

async fn blob_verify(
    State(state): State<Arc<AdminState>>,
    Path(hash): Path<String>,
) -> Result<Json<commands::EnqueuedJob>, AdminError> {
    Ok(Json(commands::enqueue_blob_verify(&state, &hash).await?))
}

async fn storage(
    State(state): State<Arc<AdminState>>,
) -> Result<Json<queries::StorageOverview>, AdminError> {
    Ok(Json(queries::storage_overview(&state).await?))
}

async fn audit(
    State(state): State<Arc<AdminState>>,
    Query(query): Query<AuditQuery>,
) -> Result<Json<queries::AuditPage>, AdminError> {
    let filter = AuditFilter {
        actor: query.actor,
        action: query.action,
        since: query.since,
    };
    Ok(Json(
        queries::audit_log(
            &state.pool,
            &filter,
            query.cursor.as_deref(),
            query.limit.unwrap_or(100),
        )
        .await?,
    ))
}

async fn stats(State(state): State<Arc<AdminState>>) -> Result<Json<queries::Stats>, AdminError> {
    Ok(Json(queries::stats(&state).await?))
}
