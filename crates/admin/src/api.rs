//! JSON admin API.
//!
//! Canonical paths live under `/api/v1/admin/`. The HTML console shares the
//! same commands but owns its own POST routes so forms can redirect.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::Response;
use axum::routing::{delete, get, patch, post};
use serde::Deserialize;
use serde_json::{Value, json};

use localwayback_core::Access;
use localwayback_core::formats;
use localwayback_core::notify;
use localwayback_core::repos::notifications as notification_repo;

use crate::backups;
use crate::commands;
use crate::config;
use crate::crawl;
use crate::error::AdminError;
use crate::logs::LogFilter;
use crate::queries::{self, AuditFilter, JobFilter};
use crate::state::{Actor, AdminState};
use crate::takedowns;
use crate::users::{self as user_ops, NewToken, NewUser, UserPatch, VisibilityPatch};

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

#[derive(Debug, Default, Deserialize)]
pub struct AtRiskQuery {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub format: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct NotificationQuery {
    pub unread: Option<bool>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct MarkNotificationsRequest {
    #[serde(default)]
    pub ids: Vec<String>,
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct ParityQuery {
    pub limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CreateParityRequest {
    /// Full or unique-prefix BLAKE3 hash. `blob` is accepted as an alias.
    #[serde(default, alias = "blob")]
    pub blob_hash: String,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct ParityActionRequest {
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct LogQuery {
    pub level: Option<String>,
    pub module: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TakedownQuery {
    pub status: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct CreateTakedownRequest {
    #[serde(default)]
    pub target_type: Option<String>,
    pub target_id: String,
    pub requester: String,
    pub reason: String,
    #[serde(default)]
    pub notice: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ApplyTakedownRequest {
    #[serde(default)]
    pub notice: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RejectTakedownRequest {
    pub reason: String,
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
        .route("/api/v1/admin/blocked-blobs", get(list_blocked_blobs))
        .route(
            "/api/v1/admin/blocked-blobs/{hash}",
            delete(unblock_blob),
        )
        .route("/api/v1/admin/at-risk", get(at_risk))
        .route(
            "/api/v1/admin/notifications",
            get(list_notifications).post(mark_notifications),
        )
        .route("/api/v1/admin/notifications/test", post(test_notification))
        .route("/api/v1/admin/integrity/summary", get(integrity_summary))
        .route("/api/v1/admin/integrity/quarantine", get(quarantine))
        .route("/api/v1/admin/integrity/trash", get(trash))
        .route("/api/v1/admin/integrity/scrub", post(scrub))
        .route("/api/v1/admin/integrity/doctor", post(doctor))
        .route("/api/v1/admin/parity", get(list_parity).post(create_parity))
        .route("/api/v1/admin/parity/{id}", delete(delete_parity))
        .route("/api/v1/admin/parity/{id}/verify", post(verify_parity))
        .route("/api/v1/admin/parity/{id}/repair", post(repair_parity))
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
        .route("/api/v1/admin/users", get(list_users).post(create_user))
        .route(
            "/api/v1/admin/users/{id}",
            get(user_detail).patch(patch_user).delete(delete_user),
        )
        .route(
            "/api/v1/admin/users/{id}/tokens",
            get(list_user_tokens).post(create_user_token),
        )
        .route(
            "/api/v1/admin/users/{id}/tokens/{token_id}",
            delete(revoke_user_token),
        )
        .route("/api/v1/admin/users/{id}/logout", post(force_logout_user))
        .route(
            "/api/v1/admin/collections/visibility",
            get(list_collection_visibility),
        )
        .route(
            "/api/v1/admin/collections/{slug}/visibility",
            patch(set_collection_visibility),
        )
        .route("/api/v1/admin/stats", get(stats))
        .route("/api/v1/admin/config", get(config_view))
        .route("/api/v1/admin/crawl", get(crawl_overview))
        .route("/api/v1/admin/crawl/seeds/{id}/run", post(crawl_run_seed))
        .route(
            "/api/v1/admin/crawl/seeds/{id}/pause",
            post(crawl_pause_seed),
        )
        .route(
            "/api/v1/admin/crawl/seeds/{id}/resume",
            post(crawl_resume_seed),
        )
        .route(
            "/api/v1/admin/crawl/seeds/{id}/dry-run",
            post(crawl_dry_run),
        )
        .route("/api/v1/admin/crawl/runs/{id}/pause", post(crawl_pause_run))
        .route(
            "/api/v1/admin/crawl/runs/{id}/resume",
            post(crawl_resume_run),
        )
        .route(
            "/api/v1/admin/crawl/runs/{id}/cancel",
            post(crawl_cancel_run),
        )
        .route(
            "/api/v1/admin/crawl/hosts/{host}/block",
            post(crawl_block_host),
        )
        .route(
            "/api/v1/admin/crawl/hosts/{host}/unblock",
            post(crawl_unblock_host),
        )
        .route("/api/v1/admin/logs", get(log_lines))
        .route(
            "/api/v1/admin/backups",
            get(list_backups).post(create_backup),
        )
        .route("/api/v1/admin/backups/{id}", delete(delete_backup))
        .route("/api/v1/admin/backups/{id}/verify", post(verify_backup))
        .route(
            "/api/v1/admin/takedowns",
            get(list_takedowns).post(create_takedown),
        )
        .route("/api/v1/admin/takedowns/{id}", get(takedown_detail))
        .route(
            "/api/v1/admin/takedowns/{id}/preview",
            get(takedown_preview),
        )
        .route("/api/v1/admin/takedowns/{id}/apply", post(apply_takedown))
        .route("/api/v1/admin/takedowns/{id}/reject", post(reject_takedown))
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
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<commands::JobAction>, AdminError> {
    let state = state.with_actor(&actor);
    Ok(Json(commands::retry_job(&state, &id).await?))
}

async fn cancel_job(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<commands::JobAction>, AdminError> {
    let state = state.with_actor(&actor);
    Ok(Json(commands::cancel_job(&state, &id).await?))
}

async fn pause_kind(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Path(kind): Path<String>,
) -> Result<Json<commands::JobKindAction>, AdminError> {
    let state = state.with_actor(&actor);
    Ok(Json(commands::pause_kind(&state, &kind).await?))
}

async fn resume_kind(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Path(kind): Path<String>,
) -> Result<Json<commands::JobKindAction>, AdminError> {
    let state = state.with_actor(&actor);
    Ok(Json(commands::resume_kind(&state, &kind).await?))
}

async fn at_risk(
    State(state): State<Arc<AdminState>>,
    Query(query): Query<AtRiskQuery>,
) -> Result<Json<formats::AtRiskReport>, AdminError> {
    Ok(Json(
        formats::at_risk_report(
            &state.pool,
            Access::PRIVILEGED,
            query.format.as_deref(),
            query.limit.unwrap_or(50),
            query.offset.unwrap_or(0),
        )
        .await?,
    ))
}

async fn list_notifications(
    State(state): State<Arc<AdminState>>,
    Query(query): Query<NotificationQuery>,
) -> Result<Json<Value>, AdminError> {
    let unread = notification_repo::unread_count(&state.pool).await?;
    let notifications = notification_repo::list(
        &state.pool,
        query.unread.unwrap_or(false),
        query.limit.unwrap_or(100),
        query.offset.unwrap_or(0),
    )
    .await?;
    Ok(Json(json!({
        "notifications": notifications,
        "unread": unread,
    })))
}

async fn mark_notifications(
    State(state): State<Arc<AdminState>>,
    Json(request): Json<MarkNotificationsRequest>,
) -> Result<Json<Value>, AdminError> {
    let marked = if request.all {
        notification_repo::mark_all(&state.pool).await?
    } else if request.ids.is_empty() {
        return Err(AdminError::Invalid("provide ids or all=true".to_string()));
    } else {
        notification_repo::mark_ids(&state.pool, &request.ids).await?
    };
    let unread = notification_repo::unread_count(&state.pool).await?;
    Ok(Json(json!({"marked": marked, "unread": unread})))
}

async fn test_notification(
    State(state): State<Arc<AdminState>>,
) -> Result<Json<notify::DeliveryOutcome>, AdminError> {
    let config = state.config()?;
    Ok(Json(notify::send_test(&config.notifications).await))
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
    actor: Actor,
    body: Option<Json<ScrubRequest>>,
) -> Result<Json<commands::EnqueuedJob>, AdminError> {
    let state = state.with_actor(&actor);
    let request = body.map(|Json(value)| value).unwrap_or_default();
    Ok(Json(
        commands::enqueue_scrub(&state, request.tier, request.sample_pct, request.limit).await?,
    ))
}

async fn doctor(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
) -> Result<Json<commands::EnqueuedJob>, AdminError> {
    let state = state.with_actor(&actor);
    Ok(Json(commands::enqueue_doctor(&state).await?))
}

async fn list_parity(
    State(state): State<Arc<AdminState>>,
    Query(query): Query<ParityQuery>,
) -> Result<Json<Value>, AdminError> {
    let enabled = state
        .config
        .as_ref()
        .map(|config| config.parity.enabled)
        .unwrap_or(false);
    let sets = queries::parity_sets(&state.pool, query.limit.unwrap_or(100)).await?;
    Ok(Json(json!({"enabled": enabled, "sets": sets})))
}

async fn create_parity(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    body: Option<Json<CreateParityRequest>>,
) -> Result<Json<commands::ParityCreateAction>, AdminError> {
    let state = state.with_actor(&actor);
    let request = body.map(|Json(value)| value).unwrap_or_default();
    if request.blob_hash.trim().is_empty() {
        return Err(AdminError::Invalid(
            "blob_hash is required to create a parity set".to_string(),
        ));
    }
    Ok(Json(
        commands::parity_create(
            &state,
            &request.blob_hash,
            request.collection,
            request.dry_run,
        )
        .await?,
    ))
}

async fn verify_parity(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    body: Option<Json<ParityActionRequest>>,
) -> Result<Json<localwayback_parity::VerifyReport>, AdminError> {
    let state = state.with_actor(&actor);
    let request = body.map(|Json(value)| value).unwrap_or_default();
    Ok(Json(
        commands::parity_verify(&state, &id, request.dry_run).await?,
    ))
}

async fn repair_parity(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    body: Option<Json<ParityActionRequest>>,
) -> Result<Json<localwayback_parity::RepairReport>, AdminError> {
    let state = state.with_actor(&actor);
    let request = body.map(|Json(value)| value).unwrap_or_default();
    Ok(Json(
        commands::parity_repair(&state, &id, request.dry_run).await?,
    ))
}

async fn delete_parity(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<localwayback_parity::DeleteReport>, AdminError> {
    let state = state.with_actor(&actor);
    Ok(Json(commands::parity_delete(&state, &id).await?))
}

async fn adopt_quarantine(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<commands::QuarantineAction>, AdminError> {
    let state = state.with_actor(&actor);
    Ok(Json(commands::adopt_quarantine(&state, &id).await?))
}

async fn purge_quarantine(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<commands::QuarantineAction>, AdminError> {
    let state = state.with_actor(&actor);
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
    actor: Actor,
    Path(hash): Path<String>,
) -> Result<Json<commands::EnqueuedJob>, AdminError> {
    let state = state.with_actor(&actor);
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

async fn config_view(
    State(state): State<Arc<AdminState>>,
) -> Result<Json<config::ConfigView>, AdminError> {
    let config = state.config()?;
    Ok(Json(config::view(config)))
}

async fn log_lines(
    State(state): State<Arc<AdminState>>,
    Query(query): Query<LogQuery>,
) -> Result<Json<Value>, AdminError> {
    let filter = LogFilter {
        level: query.level,
        module: query.module,
    };
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    let lines = state.logs.snapshot(&filter, limit);
    Ok(Json(json!({
        "lines": lines,
        "capacity": state.logs.capacity(),
        "retained": state.logs.len(),
        "total": state.logs.total(),
    })))
}

async fn list_backups(State(state): State<Arc<AdminState>>) -> Result<Json<Value>, AdminError> {
    let rows = backups::list(&state.pool).await?;
    Ok(Json(json!({"backups": rows})))
}

async fn create_backup(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
) -> Result<Json<backups::BackupRecord>, AdminError> {
    let state = state.with_actor(&actor);
    Ok(Json(backups::create(&state).await?))
}

async fn verify_backup(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<backups::VerificationResult>, AdminError> {
    let state = state.with_actor(&actor);
    Ok(Json(backups::verify(&state, &id).await?))
}

async fn delete_backup(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<backups::DeleteResult>, AdminError> {
    let state = state.with_actor(&actor);
    Ok(Json(backups::delete(&state, &id).await?))
}

async fn list_takedowns(
    State(state): State<Arc<AdminState>>,
    Query(query): Query<TakedownQuery>,
) -> Result<Json<Value>, AdminError> {
    let status = query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let rows = takedowns::list(&state.pool, status, query.limit.unwrap_or(100)).await?;
    Ok(Json(json!({"takedowns": rows})))
}

async fn takedown_detail(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<takedowns::TakedownRecord>, AdminError> {
    Ok(Json(takedowns::get(&state.pool, &id).await?))
}

async fn takedown_preview(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<takedowns::TakedownPreview>, AdminError> {
    Ok(Json(takedowns::preview(&state.pool, &id).await?))
}

async fn create_takedown(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Json(body): Json<CreateTakedownRequest>,
) -> Result<Json<takedowns::TakedownRecord>, AdminError> {
    let state = state.with_actor(&actor);
    let request = takedowns::NewTakedown {
        target_type: body.target_type.unwrap_or_else(|| "item".to_string()),
        target_id: body.target_id,
        requester: body.requester,
        reason: body.reason,
        notice: body.notice,
    };
    Ok(Json(takedowns::create(&state, &request).await?))
}

async fn apply_takedown(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    body: Option<Json<ApplyTakedownRequest>>,
) -> Result<Json<takedowns::TakedownAction>, AdminError> {
    let state = state.with_actor(&actor);
    let notice = body.and_then(|Json(body)| body.notice);
    Ok(Json(
        takedowns::apply(&state, &id, notice.as_deref()).await?,
    ))
}

async fn reject_takedown(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<RejectTakedownRequest>,
) -> Result<Json<takedowns::TakedownAction>, AdminError> {
    let state = state.with_actor(&actor);
    Ok(Json(takedowns::reject(&state, &id, &body.reason).await?))
}

async fn list_blocked_blobs(
    State(state): State<Arc<AdminState>>,
    Query(query): Query<LimitQuery>,
) -> Result<Json<Value>, AdminError> {
    state.ensure_enabled()?;
    let rows = takedowns::list_blocked(&state.pool, query.limit.unwrap_or(100)).await?;
    Ok(Json(json!({ "blocked": rows })))
}

async fn unblock_blob(
    State(state): State<Arc<AdminState>>,
    actor: Actor,
    Path(hash): Path<String>,
) -> Result<Json<Value>, AdminError> {
    let state = state.with_actor(&actor);
    takedowns::unblock(&state, &hash).await?;
    Ok(Json(json!({ "unblocked": true, "blob": hash })))
}

// ------------------------------------------------------------------ crawl

async fn crawl_overview(
    State(state): State<Arc<AdminState>>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let overview = crawl::overview(&state).await?;
    Ok(Json(serde_json::to_value(overview)?))
}

async fn crawl_run_seed(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let run_id = crawl::run_seed(&state, &id).await?;
    Ok(Json(json!({"run_id": run_id, "seed_id": id})))
}

async fn crawl_pause_seed(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    crawl::pause_seed(&state, &id, true).await?;
    Ok(Json(json!({"seed_id": id, "paused": true})))
}

async fn crawl_resume_seed(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    crawl::pause_seed(&state, &id, false).await?;
    Ok(Json(json!({"seed_id": id, "paused": false})))
}

async fn crawl_dry_run(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let report = crawl::dry_run(&state, &id).await?;
    Ok(Json(serde_json::to_value(report)?))
}

async fn crawl_pause_run(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let changed = crawl::pause_run(&state, &id, true).await?;
    Ok(Json(
        json!({"run_id": id, "paused": true, "changed": changed}),
    ))
}

async fn crawl_resume_run(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let changed = crawl::pause_run(&state, &id, false).await?;
    Ok(Json(
        json!({"run_id": id, "paused": false, "changed": changed}),
    ))
}

async fn crawl_cancel_run(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let changed = crawl::cancel_run(&state, &id).await?;
    Ok(Json(json!({"run_id": id, "cancelled": changed})))
}

async fn crawl_block_host(
    State(state): State<Arc<AdminState>>,
    Path(host): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    crawl::set_host_blocklisted(&state, &host, true).await?;
    Ok(Json(json!({"host": host, "blocklisted": true})))
}

async fn crawl_unblock_host(
    State(state): State<Arc<AdminState>>,
    Path(host): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    crawl::set_host_blocklisted(&state, &host, false).await?;
    Ok(Json(json!({"host": host, "blocklisted": false})))
}
// ------------------------------------------------------------------ users

async fn list_users(State(state): State<Arc<AdminState>>) -> Result<Json<Value>, AdminError> {
    let rows = user_ops::list_users(&state.pool).await?;
    Ok(Json(json!({"users": rows})))
}

async fn user_detail(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<user_ops::UserSummary>, AdminError> {
    Ok(Json(user_ops::get_user(&state.pool, &id).await?))
}

async fn create_user(
    State(state): State<Arc<AdminState>>,
    Actor(actor): Actor,
    Json(body): Json<NewUser>,
) -> Result<(StatusCode, Json<user_ops::UserSummary>), AdminError> {
    let user = user_ops::create_user(&state, &actor, body).await?;
    Ok((StatusCode::CREATED, Json(user)))
}

async fn patch_user(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
    Actor(actor): Actor,
    Json(body): Json<UserPatch>,
) -> Result<Json<user_ops::UserSummary>, AdminError> {
    Ok(Json(
        user_ops::update_user(&state, &actor, &id, body).await?,
    ))
}

async fn delete_user(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
    Actor(actor): Actor,
) -> Result<Json<user_ops::UserSummary>, AdminError> {
    Ok(Json(user_ops::delete_user(&state, &actor, &id).await?))
}

async fn force_logout_user(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
    Actor(actor): Actor,
) -> Result<Json<Value>, AdminError> {
    user_ops::force_logout(&state, &actor, &id).await?;
    Ok(Json(json!({"id": id, "logged_out": true})))
}

async fn list_user_tokens(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AdminError> {
    let tokens = user_ops::list_tokens(&state.pool, &id).await?;
    Ok(Json(json!({"tokens": tokens})))
}

async fn create_user_token(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
    Actor(actor): Actor,
    Json(body): Json<NewToken>,
) -> Result<(StatusCode, Json<user_ops::CreatedUserToken>), AdminError> {
    let created = user_ops::create_user_token(&state, &actor, &id, body).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

async fn revoke_user_token(
    State(state): State<Arc<AdminState>>,
    Path((id, token_id)): Path<(String, String)>,
    Actor(actor): Actor,
) -> Result<Json<Value>, AdminError> {
    let revoked = user_ops::revoke_user_token(&state, &actor, &id, &token_id).await?;
    Ok(Json(json!({"id": token_id, "revoked": revoked})))
}

async fn list_collection_visibility(
    State(state): State<Arc<AdminState>>,
) -> Result<Json<Value>, AdminError> {
    let collections = user_ops::list_collection_visibility(&state.pool).await?;
    Ok(Json(json!({"collections": collections})))
}

async fn set_collection_visibility(
    State(state): State<Arc<AdminState>>,
    Path(slug): Path<String>,
    Actor(actor): Actor,
    Json(body): Json<VisibilityPatch>,
) -> Result<Json<user_ops::CollectionVisibility>, AdminError> {
    Ok(Json(
        user_ops::set_collection_visibility(&state, &actor, &slug, &body.visibility).await?,
    ))
}
