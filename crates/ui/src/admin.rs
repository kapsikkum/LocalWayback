//! Admin console for the server-rendered UI.
//!
//! Overview, jobs, audit, integrity and the blob inspector read the real
//! repositories through `localwayback-admin`; no screen renders mock numbers.
//! Mutations are
//! plain HTML forms (POST + redirect); there is no inline script or style.

use std::sync::Arc;

use askama::Template;
use axum::Form;
use axum::Router;
use axum::extract::{FromRef, FromRequestParts, Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header, request::Parts};
use axum::middleware;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use localwayback_admin::backups as backup_ops;
use localwayback_admin::config as config_ops;
use localwayback_admin::logs::LogFilter;
use localwayback_admin::queries::{
    self, AuditEntry, BlobDetail, DoctorRun, IntegritySummary, JobCount, JobDetail, JobSummary,
    TierStorage,
};
use localwayback_admin::takedowns as takedown_ops;
use localwayback_admin::users::{self as user_ops, Actor};
use localwayback_admin::{AdminError, AdminState, commands};
use localwayback_app::AppState;
use localwayback_core::Access;
use localwayback_core::formats;
use localwayback_core::repos::items::OriginCheckRecord;
use localwayback_core::repos::notifications as notification_repo;
use localwayback_core::repos::replicas::ReplicaRecord;
use localwayback_torrent::gate::{self, TorrentsStatus};
use localwayback_torrent::{dht, repo as torrent_repo};
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;
use time::macros::format_description;
use tower_http::set_header::SetResponseHeaderLayer;

use crate::view::{self, format_bytes, format_count, format_datetime};

/// Content security policy for every admin response. No inline script, no
/// inline style: theme boot lives in `/static/theme.js`.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
font-src 'self'; connect-src 'self'; form-action 'self'; base-uri 'self'; frame-ancestors 'self'";

/// Composite state: the application handles plus the admin handles.
#[derive(Clone)]
struct UiAdminState {
    app: Arc<AppState>,
    admin: Arc<AdminState>,
}

impl FromRef<UiAdminState> for Arc<AppState> {
    fn from_ref(state: &UiAdminState) -> Self {
        state.app.clone()
    }
}

impl FromRef<UiAdminState> for Arc<AdminState> {
    fn from_ref(state: &UiAdminState) -> Self {
        state.admin.clone()
    }
}

/// Build the admin console router.
pub fn router(state: Arc<AppState>) -> Router {
    let admin = AdminState::new(
        state.pool.clone(),
        state.jobs.clone(),
        Some(state.router.clone()),
    )
    .with_enabled(state.config.admin.enabled)
    .with_config(state.config.clone());
    let shared = UiAdminState { app: state, admin };

    Router::new()
        .route("/admin", get(overview))
        .route("/admin/users", get(users).post(create_user))
        .route("/admin/users/{id}/update", post(update_user))
        .route("/admin/users/{id}/logout", post(force_logout_user))
        .route("/admin/users/{id}/delete", post(delete_user))
        .route("/admin/users/{id}/tokens", post(create_user_token))
        .route(
            "/admin/users/{id}/tokens/{token_id}/delete",
            post(revoke_user_token),
        )
        .route(
            "/admin/users/collections/{slug}",
            post(set_collection_visibility),
        )
        .route("/admin/audit", get(audit))
        .route("/admin/backups", get(backups).post(create_backup))
        .route("/admin/backups/{id}/verify", post(verify_backup))
        .route("/admin/backups/{id}/delete", post(delete_backup))
        .route("/admin/config", get(config))
        .route("/admin/logs", get(logs))
        .route("/admin/blobs", get(blob_index))
        .route("/admin/blobs/{hash}", get(blob))
        .route("/admin/crawl", get(crawl))
        .route("/admin/crawl/seeds", post(crawl_add_seed))
        .route("/admin/crawl/seeds/{id}/run", post(crawl_run_seed))
        .route("/admin/crawl/seeds/{id}/pause", post(crawl_pause_seed))
        .route("/admin/crawl/seeds/{id}/resume", post(crawl_resume_seed))
        .route("/admin/crawl/seeds/{id}/dry-run", post(crawl_dry_run))
        .route("/admin/crawl/runs/{id}/pause", post(crawl_pause_run))
        .route("/admin/crawl/runs/{id}/resume", post(crawl_resume_run))
        .route("/admin/crawl/runs/{id}/cancel", post(crawl_cancel_run))
        .route("/admin/crawl/hosts/{host}/block", post(crawl_block_host))
        .route(
            "/admin/crawl/hosts/{host}/unblock",
            post(crawl_unblock_host),
        )
        .route("/admin/integrity", get(integrity))
        .route("/admin/at-risk", get(at_risk))
        .route("/admin/notifications", get(notifications))
        .route("/admin/notifications/{id}/read", post(mark_notification))
        .route(
            "/admin/notifications/read-all",
            post(mark_all_notifications),
        )
        .route("/admin/integrity/parity", post(create_parity))
        .route("/admin/integrity/parity/{id}/verify", post(verify_parity))
        .route("/admin/integrity/parity/{id}/repair", post(repair_parity))
        .route("/admin/integrity/parity/{id}/delete", post(delete_parity))
        .route("/admin/torrents", get(torrents))
        .route("/admin/takedowns", get(takedowns).post(create_takedown))
        .route("/admin/takedowns/{id}/apply", post(apply_takedown))
        .route("/admin/takedowns/{id}/reject", post(reject_takedown))
        .route("/jobs", get(jobs))
        .route("/preferences", get(preferences).post(save_preferences))
        .route("/admin/jobs/{id}/retry", post(retry_job))
        .route("/admin/jobs/{id}/cancel", post(cancel_job))
        .route("/admin/jobs/kinds/{kind}/pause", post(pause_kind))
        .route("/admin/jobs/kinds/{kind}/resume", post(resume_kind))
        .route("/admin/integrity/scrub", post(run_scrub))
        .route("/admin/integrity/doctor", post(run_doctor))
        .route(
            "/admin/integrity/quarantine/{id}/adopt",
            post(adopt_quarantine),
        )
        .route(
            "/admin/integrity/quarantine/{id}/purge",
            post(purge_quarantine),
        )
        .route("/admin/blobs/{hash}/verify", post(verify_blob))
        .layer(middleware::from_fn_with_state(shared.clone(), gate))
        .with_state(shared)
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
}

async fn gate(
    State(state): State<UiAdminState>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    if !state.admin.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    next.run(request).await
}

/// Static assets this shard owns. Standalone use mounts both routers; at merge
/// time the core static route takes over and this one is dropped.
pub fn static_router() -> Router {
    Router::new()
        .route("/static/design-system.css", get(design_system_css))
        .route("/static/shard.css", get(shard_css))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP),
        ))
}

#[derive(RustEmbed)]
#[folder = "static/"]
struct Assets;

async fn design_system_css() -> Response {
    asset("design-system.css")
}

async fn shard_css() -> Response {
    asset("shard.css")
}

fn asset(name: &str) -> Response {
    match Assets::get(name) {
        Some(file) => (
            [
                (header::CONTENT_TYPE, "text/css; charset=utf-8"),
                (header::CACHE_CONTROL, "public, max-age=300"),
            ],
            file.data.into_owned(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

// ---------- Theme ----------

#[derive(Deserialize)]
struct ThemeQuery {
    theme: Option<String>,
}

/// Resolved theme for this request: `?theme=light|dark`, then the `lw_theme`
/// cookie, then light. Server-side rendering means no flash and no JS needed.
struct Theme(&'static str);

impl<S> FromRequestParts<S> for Theme
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(resolve_theme(parts)))
    }
}

/// The stored choice, which may be `system`.
struct ThemeChoice(&'static str);

impl<S> FromRequestParts<S> for ThemeChoice
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(resolve_theme_choice(parts)))
    }
}

fn query_theme(parts: &Parts) -> Option<&'static str> {
    match Query::<ThemeQuery>::try_from_uri(&parts.uri) {
        Ok(Query(query)) => match query.theme.as_deref() {
            Some("dark") => Some("dark"),
            Some("light") => Some("light"),
            _ => None,
        },
        Err(_) => None,
    }
}

fn cookie_theme(parts: &Parts) -> Option<&'static str> {
    let cookies = parts
        .headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())?;
    for cookie in cookies.split(';') {
        let (name, value) = cookie.trim().split_once('=')?;
        if name != "lw_theme" {
            continue;
        }
        return match value {
            "dark" => Some("dark"),
            "light" => Some("light"),
            "system" => Some("system"),
            _ => None,
        };
    }
    None
}

fn resolve_theme_choice(parts: &Parts) -> &'static str {
    if let Some(theme) = query_theme(parts) {
        return theme;
    }
    cookie_theme(parts).unwrap_or("system")
}

fn resolve_theme(parts: &Parts) -> &'static str {
    match resolve_theme_choice(parts) {
        "dark" => "dark",
        _ => "light",
    }
}

// ---------- Template shapes ----------

struct PairView {
    k: String,
    v: String,
}

struct StatView {
    label: String,
    fig: String,
    delta: String,
}

struct AlertView {
    box_class: &'static str,
    title: String,
    body: String,
    action: String,
    href: String,
}

struct TierCardView {
    name: String,
    sub: String,
    status_class: &'static str,
    status_label: String,
    used: String,
    of: String,
    pct: u8,
    warn: bool,
    limited: bool,
    low: u8,
    high: u8,
    bar_note: String,
    stats: Vec<PairView>,
}

struct JobRowView {
    kind: String,
    id: String,
    status_class: &'static str,
    status_label: String,
    pct: u8,
    has_pct: bool,
    note: String,
    attempt: String,
    age: String,
    bad: bool,
    selected: bool,
}

struct OriginRowView {
    label: String,
    css: String,
    items: String,
    bytes: String,
    bar: String,
}

struct ProblemView {
    blob: String,
    short: String,
    tier: String,
    state_class: &'static str,
    state_label: String,
    error: String,
    updated: String,
}

struct JobCountsView {
    all: String,
    running: String,
    waiting: String,
    failed: String,
    done: String,
}

struct JobTimingView {
    label: String,
    value: String,
}

struct JobDetailView {
    id: String,
    kind: String,
    status_class: &'static str,
    status_label: String,
    payload: String,
    progress: String,
    error: Option<String>,
    attempt: String,
    timings: Vec<JobTimingView>,
    retry_allowed: bool,
    cancel_allowed: bool,
    next: String,
}

struct AuditEntryView {
    time: String,
    actor: String,
    action: String,
    target: String,
    ip: String,
    detail: String,
}

struct DoctorView {
    last_run: String,
    status: String,
    status_class: &'static str,
    tiers: String,
    replicas: String,
    files: String,
    missing: String,
    mismatched: String,
    adopted: String,
    quarantined: String,
    orphans: String,
    errors: String,
    details: String,
}

struct ReplicaView {
    tier: String,
    key: String,
    state_class: &'static str,
    state_label: String,
    verified: String,
    bytes: String,
}

struct CheckView {
    algorithm: String,
    verdict: String,
    css: &'static str,
}

struct BlobItemView {
    id: String,
    title: String,
    origin_label: String,
    origin_css: String,
    added: String,
    checks: Vec<CheckView>,
}

struct RecentBlobView {
    hash: String,
    short: String,
    size: String,
    mime: String,
    kind: String,
    created: String,
}

#[derive(Template)]
#[template(path = "admin/overview.html")]
struct OverviewPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    service_line: String,
    alerts: Vec<AlertView>,
    stats: Vec<StatView>,
    tiers: Vec<TierCardView>,
    jobs: Vec<JobRowView>,
    job_counts: JobCountsView,
    origins: Vec<OriginRowView>,
    problems: Vec<ProblemView>,
}

#[derive(Template)]
#[template(path = "admin/jobs.html")]
struct JobsPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    status_filter: String,
    kind_filter: String,
    kinds: Vec<String>,
    counts: JobCountsView,
    jobs: Vec<JobRowView>,
    selected: Option<JobDetailView>,
    next_cursor: Option<String>,
    total_label: String,
}

#[derive(Template)]
#[template(path = "admin/audit.html")]
struct AuditPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    actor_filter: String,
    action_filter: String,
    since_filter: String,
    entries: Vec<AuditEntryView>,
    total: String,
    next_cursor: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/integrity.html")]
struct IntegrityPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    stats: Vec<StatView>,
    summary: IntegritySummaryView,
    problems: Vec<ProblemView>,
    quarantine: Vec<QuarantineView>,
    trash: Vec<TrashView>,
    doctor: Option<DoctorView>,
    parity_enabled: bool,
    parity: Vec<ParityView>,
    verify_sample: String,
    retention_days: String,
}

struct IntegritySummaryView {
    last_scrub: String,
    last_scrub_status: String,
    quarantine_open: String,
    trash_pending: String,
    at_risk_items: String,
    at_risk_bytes: String,
    at_risk_formats: Vec<AtRiskCountView>,
    at_risk_empty: bool,
}

struct AtRiskCountView {
    id: String,
    label: String,
    count: String,
    bytes: String,
    migration: String,
    link: String,
}

#[derive(Template)]
#[template(path = "admin/at_risk.html")]
struct AtRiskPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    format_filter: String,
    formats: Vec<AtRiskCountView>,
    items: Vec<AtRiskItemView>,
    total_items: String,
    total_bytes: String,
    matching: String,
    next_offset: Option<i64>,
    empty: bool,
}

struct AtRiskItemView {
    id: String,
    title: String,
    filename: String,
    format_label: String,
    reason: String,
    migration: String,
    size: String,
    created: String,
}

#[derive(Template)]
#[template(path = "admin/notifications.html")]
struct NotificationsPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    unread: String,
    notifications: Vec<NotificationView>,
    empty: bool,
}

struct NotificationView {
    id: String,
    level: String,
    level_class: &'static str,
    code: String,
    message: String,
    created: String,
    detail: Option<String>,
}

struct QuarantineView {
    id: String,
    tier: String,
    key: String,
    quarantine_key: String,
    reason: String,
    size: String,
    found: String,
}

struct ParityView {
    id: String,
    blob: String,
    short: String,
    state_class: &'static str,
    state_label: String,
    geometry: String,
    shards: String,
    size: String,
    updated: String,
}

struct TrashView {
    short: String,
    tier: String,
    size: String,
    expires: String,
}

#[derive(Template)]
#[template(path = "admin/blob.html")]
struct BlobPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    hash: String,
    short: String,
    sha256: String,
    size: String,
    size_bytes: String,
    mime: String,
    kind: String,
    created: String,
    last_read: String,
    present: String,
    replicas: Vec<ReplicaView>,
    items: Vec<BlobItemView>,
    next: String,
}

#[derive(Template)]
#[template(path = "admin/blob_index.html")]
struct BlobIndexPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    query: String,
    blobs: Vec<RecentBlobView>,
    total: String,
}

#[derive(Template)]
#[template(path = "admin/preferences.html")]
struct PreferencesPage {
    theme: String,
    nav: &'static str,
    choice: String,
}

#[derive(Template)]
#[template(path = "admin/config.html")]
struct ConfigPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    config_json: String,
    valid: bool,
    validation_error: Option<String>,
    restart_keys: Vec<RestartKeyView>,
}

struct RestartKeyView {
    key: String,
    note: String,
}

#[derive(Template)]
#[template(path = "admin/logs.html")]
struct LogsPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    lines: Vec<LogLineView>,
    level_filter: String,
    module_filter: String,
    capacity: String,
    retained: String,
    total: String,
}

struct LogLineView {
    at: String,
    level: String,
    module: String,
    message: String,
    class: &'static str,
}

#[derive(Template)]
#[template(path = "admin/backups.html")]
struct BackupsPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    rows: Vec<BackupRowView>,
    count: String,
    total_size: String,
    latest: String,
    verified: String,
    any: bool,
}

struct BackupRowView {
    id: String,
    created: String,
    filename: String,
    size: String,
    sha256: String,
    state_class: &'static str,
    state_label: String,
    verified_at: String,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/takedowns.html")]
struct TakedownsPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    rows: Vec<TakedownRowView>,
    status_filter: String,
    selected: Option<TakedownDetailView>,
    open: String,
    applied: String,
    rejected: String,
}

struct TakedownRowView {
    id: String,
    created: String,
    target: String,
    requester: String,
    reason: String,
    status_class: &'static str,
    status_label: String,
    selected: bool,
}

struct TakedownDetailView {
    id: String,
    status_class: &'static str,
    status_label: String,
    target_id: String,
    requester: String,
    reason: String,
    notice: Option<String>,
    resolution: Option<String>,
    applied_at: String,
    preview: Option<TakedownPreviewView>,
    can_decide: bool,
}

struct TakedownPreviewView {
    title: String,
    origin: String,
    payload_blob: String,
    payload_size: String,
    payload_served: bool,
    derivative_count: String,
    will_remove: Vec<String>,
    will_keep: Vec<String>,
    notice: String,
}

#[derive(Template)]
#[template(path = "admin/users.html")]
struct UsersPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    auth_enabled: bool,
    any_users: bool,
    users: Vec<UserRowView>,
    roles: Vec<String>,
    selected: Option<UserDetailView>,
    tokens: Vec<TokenRowView>,
    new_token: Option<NewTokenView>,
    collections: Vec<CollectionVisibilityView>,
}

#[allow(dead_code)]
struct UserRowView {
    id: String,
    initial: String,
    name: String,
    role: String,
    quota_label: String,
    quota_gib: String,
    used_label: String,
    has_quota: bool,
    pct: u8,
    last_login: String,
    disabled: bool,
    status_class: &'static str,
    status_label: String,
    sessions: String,
}

#[allow(dead_code)]
struct UserDetailView {
    id: String,
    username: String,
    role: String,
    quota_label: String,
    quota_gib: String,
    used_label: String,
    last_login: String,
    created: String,
    disabled: bool,
    status_class: &'static str,
    status_label: String,
    sessions: String,
}

struct TokenRowView {
    id: String,
    name: String,
    scopes: String,
    created: String,
    last_used: String,
    expires: String,
}

struct NewTokenView {
    token: String,
    name: String,
    scopes: String,
    user: String,
}

struct CollectionVisibilityView {
    slug: String,
    name: String,
    visibility: String,
}

#[derive(Template)]
#[template(path = "admin/torrents.html")]
struct TorrentsAdminPage {
    theme: &'static str,
    nav: &'static str,
    active: &'static str,
    status: TorrentsStatus,
    torrent_total: String,
    torrent_indexed: String,
    torrent_bytes: String,
    torrents_held: String,
    dht: Option<DhtAdminView>,
    dht_runs: Vec<DhtRunView>,
    blocklist: Vec<DhtBlockView>,
}

struct DhtAdminView {
    nodes: String,
    stale_nodes: String,
    discoveries: String,
    pending: String,
    fetched: String,
    failed: String,
    blocked: String,
    skipped: String,
    observations: String,
    blocklist: String,
    queue_depth: String,
    last_run: String,
}

struct DhtRunView {
    id: String,
    started: String,
    finished: String,
    counters: String,
    stopped: String,
}

struct DhtBlockView {
    hash: String,
    reason: String,
    added: String,
    source: String,
}

#[derive(Template)]
#[template(path = "admin/not_found.html")]
struct NotFoundPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    path: String,
}

// ---------- Formatting helpers ----------

fn now_ms() -> i64 {
    localwayback_core::ids::now_ms()
}

fn age_label(then: i64, now: i64) -> String {
    let delta = now.saturating_sub(then).max(0);
    let minutes = delta / 60_000;
    if minutes < 1 {
        "just now".to_string()
    } else if minutes < 60 {
        format!("{minutes} min")
    } else if minutes < 60 * 24 {
        format!("{} h", minutes / 60)
    } else {
        format!("{} d", minutes / (60 * 24))
    }
}

fn date_label(ms: i64) -> String {
    if ms <= 0 {
        "—".to_string()
    } else {
        format_datetime(ms)
    }
}

fn status_view(status: &str) -> (&'static str, String) {
    match status {
        "queued" => ("none", "waiting".to_string()),
        "running" => ("run", "running".to_string()),
        "succeeded" => ("ok", "succeeded".to_string()),
        "failed" => ("bad", "failed".to_string()),
        "dead" => ("bad", "dead-lettered".to_string()),
        "cancelled" => ("none", "cancelled".to_string()),
        other => ("none", other.to_string()),
    }
}

fn parity_status(state: &str) -> (&'static str, String) {
    match state {
        "ready" => ("ok", "ready".to_string()),
        "degraded" => ("warn", "degraded".to_string()),
        "repairing" => ("run", "repairing".to_string()),
        "creating" => ("run", "creating".to_string()),
        "failed" => ("bad", "failed".to_string()),
        other => ("none", other.to_string()),
    }
}

fn parity_view(summary: &localwayback_core::repos::parity::ParitySetSummary) -> ParityView {
    let (state_class, state_label) = parity_status(&summary.state);
    ParityView {
        id: summary.id.clone(),
        blob: summary.blob_hash.clone(),
        short: short_hash(&summary.blob_hash),
        state_class,
        state_label,
        geometry: format!(
            "{} data + {} parity",
            summary.data_shards, summary.parity_shards
        ),
        shards: format!("{} recorded", summary.shard_rows),
        size: format_bytes(summary.total_bytes),
        updated: date_label(summary.updated_at),
    }
}

fn replica_status(state: &str) -> (&'static str, String) {
    match state {
        "present" => ("ok", "present".to_string()),
        "corrupt" => ("bad", "corrupt".to_string()),
        "missing" => ("warn", "missing".to_string()),
        "evicting" => ("warn", "evicting".to_string()),
        "verifying" => ("run", "verifying".to_string()),
        other => ("none", other.to_string()),
    }
}

fn short_hash(hash: &str) -> String {
    if hash.len() <= 14 {
        hash.to_string()
    } else {
        format!("{}…{}", &hash[..6], &hash[hash.len() - 4..])
    }
}

fn progress_view(progress: Option<&Value>) -> (bool, u8, String) {
    let Some(value) = progress else {
        return (false, 0, "no progress reported".to_string());
    };
    if let Some(pct) = value.get("pct").and_then(Value::as_u64) {
        return (
            true,
            u8::try_from(pct.min(100)).unwrap_or(100),
            format!("{pct}%"),
        );
    }
    let checked = value.get("checked").and_then(Value::as_u64);
    let total = value.get("total").and_then(Value::as_u64);
    if let (Some(checked), Some(total)) = (checked, total)
        && total > 0
    {
        let pct = checked.saturating_mul(100) / total;
        return (
            true,
            u8::try_from(pct.min(100)).unwrap_or(100),
            format!("{checked} of {total}"),
        );
    }
    if let Some(phase) = value.get("phase").and_then(Value::as_str) {
        let mut note = phase.to_string();
        if let Some(target) = value.get("target").and_then(Value::as_str) {
            note.push_str(" → ");
            note.push_str(target);
        }
        if let Some(fetched) = value.get("fetched").and_then(Value::as_u64) {
            note.push_str(&format!(" · {fetched} fetched"));
        }
        if let Some(updated) = value.get("updated").and_then(Value::as_u64) {
            note.push_str(&format!(" · {updated} updated"));
        }
        if let Some(head) = value.get("head").and_then(Value::as_str) {
            note.push_str(" · ");
            note.push_str(head.chars().take(12).collect::<String>().as_str());
        }
        return (false, 0, note);
    }
    if let Some(blob) = value.get("blob_hash").and_then(Value::as_str) {
        return (
            false,
            0,
            format!("blob {}", blob.chars().take(12).collect::<String>()),
        );
    }
    let text = serde_json::to_string(value).unwrap_or_else(|_| "progress unavailable".to_string());
    let trimmed = if text.chars().count() > 90 {
        text.chars().take(90).collect::<String>() + "…"
    } else {
        text
    };
    (false, 0, trimmed)
}

fn job_row(job: &JobSummary, now: i64, selected: bool) -> JobRowView {
    let (status_class, status_label) = status_view(&job.status);
    let (has_pct, pct, note) = progress_view(job.progress.as_ref());
    JobRowView {
        kind: job.kind.clone(),
        id: job.id.clone(),
        status_class,
        status_label,
        pct,
        has_pct,
        note,
        attempt: format!("{} / {}", job.attempts, job.max_attempts),
        age: age_label(job.created_at, now),
        bad: matches!(job.status.as_str(), "failed" | "dead"),
        selected,
    }
}

fn counts_view(counts: &[JobCount]) -> JobCountsView {
    let get = |status: &str| {
        counts
            .iter()
            .find(|count| count.status == status)
            .map(|count| count.count)
            .unwrap_or(0)
    };
    let all: i64 = counts.iter().map(|count| count.count).sum();
    JobCountsView {
        all: format_count(all),
        running: format_count(get("running")),
        waiting: format_count(get("queued")),
        failed: format_count(get("failed").saturating_add(get("dead"))),
        done: format_count(get("succeeded")),
    }
}

fn stat(label: &str, fig: String, delta: String) -> StatView {
    StatView {
        label: label.to_string(),
        fig,
        delta,
    }
}

fn origin_row(stat: &queries::OriginStat, total: i64) -> OriginRowView {
    let pct = if total > 0 {
        stat.count.saturating_mul(100) / total
    } else {
        0
    };
    let width = pct.clamp(0, 100);
    OriginRowView {
        label: view::origin_label(&stat.origin),
        css: view::origin_css(&stat.origin),
        items: format_count(stat.count),
        bytes: format_bytes(stat.bytes),
        bar: format!("w-{width}"),
    }
}

fn tier_card(tier: &TierStorage) -> TierCardView {
    let pct = tier
        .max_bytes
        .filter(|max| *max > 0)
        .map(|max| {
            u8::try_from((tier.used_bytes.saturating_mul(100) / max).clamp(0, 100)).unwrap_or(100)
        })
        .unwrap_or(0);
    let high = tier.high_watermark_pct.unwrap_or(0);
    let low = tier.low_watermark_pct.unwrap_or(0);
    let warn = high > 0 && i64::from(pct) >= high;
    let (status_class, status_label) = if warn {
        ("warn", "above high watermark".to_string())
    } else if tier
        .replica_states
        .iter()
        .any(|state| state.state == "corrupt")
    {
        let corrupt = tier
            .replica_states
            .iter()
            .find(|state| state.state == "corrupt")
            .map(|state| state.count)
            .unwrap_or(0);
        ("bad", format!("{corrupt} corrupt replica(s)"))
    } else if tier.last_probe.as_ref().is_some_and(|probe| !probe.healthy) {
        ("bad", "last probe failed".to_string())
    } else {
        ("ok", "healthy".to_string())
    };

    let mut stats = Vec::new();
    for state in &tier.replica_states {
        stats.push(PairView {
            k: state.state.clone(),
            v: format_count(state.count),
        });
    }
    if let Some(probe) = &tier.last_probe {
        stats.push(PairView {
            k: "last probe".to_string(),
            v: date_label(probe.checked_at),
        });
    }

    TierCardView {
        name: tier.name.clone(),
        sub: format!(
            "{} · {} · priority {}",
            tier.role, tier.backend_type, tier.priority
        ),
        status_class,
        status_label,
        used: format_bytes(tier.used_bytes),
        of: tier
            .max_bytes
            .map(|max| format!("of {}", format_bytes(max)))
            .unwrap_or_else(|| "no size limit".to_string()),
        pct,
        warn,
        limited: tier.max_bytes.is_some(),
        low: u8::try_from(low.clamp(0, 100)).unwrap_or(0),
        high: u8::try_from(high.clamp(0, 100)).unwrap_or(0),
        bar_note: tier
            .max_bytes
            .map(|_| format!("{pct}% of configured maximum"))
            .unwrap_or_else(|| "no maximum; watermarks do not apply".to_string()),
        stats,
    }
}

fn problem_view(row: &queries::ProblemReplica) -> ProblemView {
    let (state_class, state_label) = replica_status(&row.state);
    ProblemView {
        blob: row.blob_hash.clone(),
        short: short_hash(&row.blob_hash),
        tier: row.tier.clone(),
        state_class,
        state_label,
        error: row
            .last_error
            .clone()
            .unwrap_or_else(|| "no error recorded".to_string()),
        updated: date_label(row.updated_at),
    }
}

fn audit_entry_view(entry: &AuditEntry) -> AuditEntryView {
    let target = match (&entry.target_type, &entry.target_id) {
        (Some(kind), Some(id)) => format!("{kind} {id}"),
        (Some(kind), None) => kind.clone(),
        (None, Some(id)) => id.clone(),
        (None, None) => "—".to_string(),
    };
    AuditEntryView {
        time: date_label(entry.created_at),
        actor: entry.actor.clone(),
        action: entry.action.clone(),
        target,
        ip: entry.ip.clone().unwrap_or_else(|| "—".to_string()),
        detail: entry.detail_json.clone().unwrap_or_default(),
    }
}

fn replica_view(row: &ReplicaRecord) -> ReplicaView {
    let (state_class, state_label) = replica_status(&row.state);
    ReplicaView {
        tier: row.tier.clone(),
        key: row.backend_key.clone(),
        state_class,
        state_label,
        verified: row
            .verified_at
            .map(date_label)
            .unwrap_or_else(|| "never".to_string()),
        bytes: row
            .bytes_on_disk
            .map(format_bytes)
            .unwrap_or_else(|| "unknown".to_string()),
    }
}

fn check_view(check: &OriginCheckRecord) -> CheckView {
    let css = match check.verdict.as_str() {
        "verified" | "match" => "ok",
        "mismatch" => "bad",
        _ => "none",
    };
    CheckView {
        algorithm: check.algorithm.clone(),
        verdict: check.verdict.clone(),
        css,
    }
}

fn blob_page(theme: String, detail: BlobDetail) -> BlobPage {
    let hash = detail.blob.blake3_hex.clone();
    let mut items = Vec::with_capacity(detail.items.len());
    for reference in &detail.items {
        items.push(BlobItemView {
            id: reference.item.id.clone(),
            title: reference.item.title.clone(),
            origin_label: view::origin_label(&reference.item.origin),
            origin_css: view::origin_css(&reference.item.origin),
            added: date_label(reference.item.created_at),
            checks: reference
                .origin_checks
                .iter()
                .map(check_view)
                .collect::<Vec<_>>(),
        });
    }
    BlobPage {
        theme,
        nav: "admin",
        active: "blob",
        short: short_hash(&hash),
        next: format!("/admin/blobs/{hash}"),
        hash,
        sha256: detail.blob.sha256_hex.clone(),
        size: format_bytes(detail.blob.size_bytes),
        size_bytes: format!("{} bytes", detail.blob.size_bytes),
        mime: detail
            .blob
            .mime
            .clone()
            .unwrap_or_else(|| "application/octet-stream".to_string()),
        kind: detail.blob.media_kind.clone(),
        created: date_label(detail.blob.created_at),
        last_read: detail
            .blob
            .last_accessed_at
            .map(date_label)
            .unwrap_or_else(|| "never".to_string()),
        present: format!("{} / {}", detail.present_replicas, detail.replicas.len()),
        replicas: detail.replicas.iter().map(replica_view).collect(),
        items,
    }
}

fn doctor_view(run: &DoctorRun) -> DoctorView {
    let (status_class, status) = match (&run.finished_at, run.errors) {
        (None, _) => ("run", "running".to_string()),
        (Some(_), errors) if errors > 0 => ("warn", "finished with errors".to_string()),
        (Some(_), _) => ("ok", "finished".to_string()),
    };
    DoctorView {
        last_run: date_label(run.started_at),
        status,
        status_class,
        tiers: format_count(run.tier_count),
        replicas: format_count(run.db_replicas),
        files: format_count(run.storage_files),
        missing: format_count(run.missing_in_storage),
        mismatched: format_count(run.mismatched),
        adopted: format_count(run.adopted),
        quarantined: format_count(run.quarantined),
        orphans: format_count(run.orphans),
        errors: format_count(run.errors),
        details: run.details_json.clone().unwrap_or_default(),
    }
}

fn summary_view(
    summary: &IntegritySummary,
    at_risk: &formats::AtRiskReport,
) -> IntegritySummaryView {
    let last_scrub = summary
        .last_scrub
        .as_ref()
        .map(|job| date_label(job.created_at))
        .unwrap_or_else(|| "never".to_string());
    let last_scrub_status = summary
        .last_scrub
        .as_ref()
        .map(|job| job.status.clone())
        .unwrap_or_else(|| "no scrub job yet".to_string());
    IntegritySummaryView {
        last_scrub,
        last_scrub_status,
        quarantine_open: format_count(summary.quarantine_open),
        trash_pending: format_count(summary.trash_pending),
        at_risk_items: format_count(at_risk.total_items),
        at_risk_bytes: format_bytes(at_risk.total_bytes),
        at_risk_formats: at_risk
            .formats
            .iter()
            .take(6)
            .map(|entry| AtRiskCountView {
                id: entry.format_id.clone(),
                label: entry.label.clone(),
                count: format_count(entry.count),
                bytes: format_bytes(entry.bytes),
                migration: entry.migration.clone(),
                link: format!("/admin/at-risk?format={}", entry.format_id),
            })
            .collect(),
        at_risk_empty: at_risk.total_items == 0,
    }
}

// ---------- Handlers ----------

fn render<T: Template>(page: &T) -> Response {
    match page.render() {
        Ok(body) => Html(body).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "admin template rendering failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "the admin console could not render this page\n",
            )
                .into_response()
        }
    }
}

fn not_found(theme: &str, path: String) -> Response {
    match (NotFoundPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "overview",
        path,
    })
    .render()
    {
        Ok(body) => (StatusCode::NOT_FOUND, Html(body)).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[derive(Template)]
#[template(path = "admin/error.html")]
struct AdminErrorPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    heading: String,
    status: String,
    message: String,
}

/// A failed admin form post: the real status code with the console chrome and
/// a way back. Server faults keep a generic message; the detail is logged.
fn error_response(err: AdminError) -> Response {
    let status = err.status();
    let message = if status == StatusCode::INTERNAL_SERVER_ERROR {
        tracing::error!(error = %err, "admin command failed");
        "The server could not complete this request; see the server log.".to_string()
    } else {
        err.to_string()
    };
    let heading = match status {
        StatusCode::NOT_FOUND => "Not found",
        StatusCode::CONFLICT => "Conflict",
        StatusCode::UNPROCESSABLE_ENTITY | StatusCode::BAD_REQUEST => "Invalid request",
        StatusCode::FORBIDDEN => "Forbidden",
        StatusCode::SERVICE_UNAVAILABLE => "Unavailable",
        _ => "Request failed",
    };
    let page = AdminErrorPage {
        theme: "light".to_string(),
        nav: "admin",
        active: "overview",
        heading: heading.to_string(),
        status: format!(
            "{} {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        ),
        message: message.clone(),
    };
    match page.render() {
        Ok(body) => (status, Html(body)).into_response(),
        Err(_) => (status, format!("{message}\n")).into_response(),
    }
}

fn redirect_to(next: Option<String>, fallback: &str) -> Response {
    let target = next
        .filter(|value| crate::auth::is_local_path(value))
        .unwrap_or_else(|| fallback.to_string());
    Redirect::to(&target).into_response()
}

async fn overview(
    State(admin): State<Arc<AdminState>>,
    State(app): State<Arc<AppState>>,
    Theme(theme): Theme,
) -> Response {
    let result: Result<_, AdminError> = async {
        let stats = queries::stats(&admin).await?;
        let integrity = queries::integrity_summary(&admin.pool).await?;
        let jobs = queries::list_jobs(&admin.pool, &Default::default(), None, 8).await?;
        let counts = queries::job_counts(&admin.pool).await?;
        let waiting = queries::waiting_jobs(&admin.pool).await?;
        let problems = queries::problem_replicas(&admin.pool, 6).await?;
        let db_bytes = queries::database_bytes(&admin.pool).await?;
        let instance = queries::instance_id(&admin.pool).await?;
        Ok((
            stats, integrity, jobs, counts, waiting, problems, db_bytes, instance,
        ))
    }
    .await;
    let (stats, integrity, jobs, counts, waiting, problems, db_bytes, instance) = match result {
        Ok(values) => values,
        Err(err) => return error_response(err),
    };
    let now = now_ms();
    let service_line = format!(
        "version {} · up {} · SQLite {} · {} tier(s) · instance {}",
        env!("CARGO_PKG_VERSION"),
        age_label(app.started_at_ms, now),
        format_bytes(db_bytes),
        app.tier_count(),
        instance.unwrap_or_else(|| "unset".to_string()),
    );

    let mut alerts = Vec::new();
    if integrity.corrupt.saturating_add(integrity.missing) > 0 {
        alerts.push(AlertView {
            box_class: "s-bad-box",
            title: format!(
                "{} replica failure(s) need review.",
                integrity.corrupt.saturating_add(integrity.missing)
            ),
            body: format!(
                "{} corrupt, {} missing. Repairs copy from a verified replica.",
                integrity.corrupt, integrity.missing
            ),
            action: "Review".to_string(),
            href: "/admin/integrity".to_string(),
        });
    }
    if integrity.quarantine_open > 0 {
        alerts.push(AlertView {
            box_class: "s-warn-box",
            title: format!(
                "{} quarantined object(s) await a decision.",
                integrity.quarantine_open
            ),
            body: "Adopt after hashing or purge permanently. Nothing in quarantine is served."
                .to_string(),
            action: "Open".to_string(),
            href: "/admin/integrity".to_string(),
        });
    }
    for tier in &stats.tiers {
        if let Some(max) = tier.max_bytes.filter(|max| *max > 0) {
            let pct = tier.used_bytes.saturating_mul(100) / max;
            if tier.high_watermark_pct.is_some_and(|high| pct >= high) {
                alerts.push(AlertView {
                    box_class: "s-warn-box",
                    title: format!("{} is above its high watermark.", tier.name),
                    body: format!(
                        "{} used of {} ({}%). Eviction targets the low watermark.",
                        format_bytes(tier.used_bytes),
                        format_bytes(max),
                        pct
                    ),
                    action: "Inspect".to_string(),
                    href: "/admin/integrity".to_string(),
                });
            }
        }
    }

    let stat_cards = vec![
        stat(
            "Items",
            format_count(stats.items),
            format!("{} distinct blobs", format_count(stats.blobs)),
        ),
        stat(
            "Unique bytes stored",
            format_bytes(stats.bytes),
            format!("{} by items", format_bytes(stats.bytes)),
        ),
        stat(
            "Jobs waiting",
            format_count(waiting),
            format!(
                "{} running, {} failed",
                counts
                    .iter()
                    .find(|count| count.status == "running")
                    .map(|count| count.count)
                    .unwrap_or(0),
                counts
                    .iter()
                    .find(|count| count.status == "failed")
                    .map(|count| count.count)
                    .unwrap_or(0)
            ),
        ),
        stat(
            "Replica problems",
            format_count(integrity.corrupt.saturating_add(integrity.missing)),
            format!("{} in quarantine", format_count(integrity.quarantine_open)),
        ),
    ];

    render(&OverviewPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "overview",
        service_line,
        alerts,
        stats: stat_cards,
        tiers: stats.tiers.iter().map(tier_card).collect(),
        jobs: jobs
            .jobs
            .iter()
            .map(|job| job_row(job, now, false))
            .collect(),
        job_counts: counts_view(&counts),
        origins: stats
            .items_by_origin
            .iter()
            .map(|origin| origin_row(origin, stats.items))
            .collect(),
        problems: problems.iter().map(problem_view).collect(),
    })
}

#[derive(Deserialize)]
struct UsersQuery {
    user: Option<String>,
}

async fn users(
    State(admin): State<Arc<AdminState>>,
    Theme(theme): Theme,
    Query(query): Query<UsersQuery>,
) -> Response {
    render_users_page(&admin, theme, query.user.as_deref(), None).await
}

async fn render_users_page(
    admin: &Arc<AdminState>,
    theme: &'static str,
    selected_id: Option<&str>,
    new_token: Option<NewTokenView>,
) -> Response {
    let auth_enabled = admin
        .config
        .as_ref()
        .map(|config| config.auth.enabled)
        .unwrap_or(false);
    let result: Result<_, AdminError> = async {
        let rows = user_ops::list_users(&admin.pool).await?;
        let collections = user_ops::list_collection_visibility(&admin.pool).await?;
        let selected = match selected_id.filter(|id| !id.is_empty()) {
            Some(id) => Some(user_ops::get_user(&admin.pool, id).await?),
            None => None,
        };
        let tokens = match selected.as_ref() {
            Some(user) => user_ops::list_tokens(&admin.pool, &user.id).await?,
            None => Vec::new(),
        };
        Ok((rows, collections, selected, tokens))
    }
    .await;
    let (rows, collections, selected, tokens) = match result {
        Ok(values) => values,
        Err(err) => return error_response(err),
    };

    let users = rows.iter().map(user_row).collect::<Vec<_>>();
    let selected_view = selected.as_ref().map(user_detail_view);
    render(&UsersPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "users",
        auth_enabled,
        any_users: !users.is_empty(),
        users,
        roles: user_roles(),
        selected: selected_view,
        tokens: tokens.iter().map(token_row).collect(),
        new_token,
        collections: collections.iter().map(collection_row).collect(),
    })
}

fn user_roles() -> Vec<String> {
    localwayback_core::domain::UserRole::ALL
        .iter()
        .map(|role| role.as_str().to_string())
        .collect()
}

fn user_row(user: &user_ops::UserSummary) -> UserRowView {
    UserRowView {
        id: user.id.clone(),
        initial: avatar_initial(&user.username),
        name: user.username.clone(),
        role: user.role.clone(),
        quota_label: user_ops::format_quota(user.quota_bytes),
        quota_gib: quota_gib_value(user.quota_bytes),
        used_label: format_bytes(user.used_bytes),
        has_quota: user.quota_bytes.is_some(),
        pct: quota_pct(user.quota_bytes, user.used_bytes),
        last_login: user
            .last_login_at
            .map(date_label)
            .unwrap_or_else(|| "never".to_string()),
        disabled: *user.disabled,
        status_class: if *user.disabled { "bad" } else { "ok" },
        status_label: if *user.disabled {
            "disabled".to_string()
        } else {
            "active".to_string()
        },
        sessions: format_count(user.open_sessions),
    }
}

fn user_detail_view(user: &user_ops::UserSummary) -> UserDetailView {
    UserDetailView {
        id: user.id.clone(),
        username: user.username.clone(),
        role: user.role.clone(),
        quota_label: user_ops::format_quota(user.quota_bytes),
        quota_gib: quota_gib_value(user.quota_bytes),
        used_label: format_bytes(user.used_bytes),
        last_login: user
            .last_login_at
            .map(date_label)
            .unwrap_or_else(|| "never".to_string()),
        created: date_label(user.created_at),
        disabled: *user.disabled,
        status_class: if *user.disabled { "bad" } else { "ok" },
        status_label: if *user.disabled {
            "disabled".to_string()
        } else {
            "active".to_string()
        },
        sessions: format_count(user.open_sessions),
    }
}

fn token_row(token: &user_ops::TokenSummary) -> TokenRowView {
    TokenRowView {
        id: token.id.clone(),
        name: token.name.clone(),
        scopes: token.scopes.join(", "),
        created: date_label(token.created_at),
        last_used: token
            .last_used_at
            .map(date_label)
            .unwrap_or_else(|| "never".to_string()),
        expires: token
            .expires_at
            .map(date_label)
            .unwrap_or_else(|| "never".to_string()),
    }
}

fn collection_row(collection: &user_ops::CollectionVisibility) -> CollectionVisibilityView {
    CollectionVisibilityView {
        slug: collection.slug.clone(),
        name: collection.name.clone(),
        visibility: collection.visibility.clone(),
    }
}

fn avatar_initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|ch| ch.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string())
}

fn quota_pct(quota: Option<i64>, used: i64) -> u8 {
    match quota {
        Some(quota) if quota > 0 => {
            u8::try_from((used.saturating_mul(100) / quota).clamp(0, 100)).unwrap_or(100)
        }
        Some(_) => 100,
        None => 0,
    }
}

fn quota_gib_value(quota: Option<i64>) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    quota
        .map(|bytes| {
            let value = bytes as f64 / GIB;
            let text = format!("{value:.2}");
            text.trim_end_matches('0').trim_end_matches('.').to_string()
        })
        .unwrap_or_default()
}

fn parse_quota_gib(value: Option<&str>) -> Result<Option<i64>, AdminError> {
    let Some(raw) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let gib = raw.parse::<f64>().map_err(|_| {
        AdminError::Invalid("quota must be a number of GiB (blank means unlimited)".to_string())
    })?;
    if !gib.is_finite() || gib < 0.0 {
        return Err(AdminError::Invalid(
            "quota must be zero or a positive number of GiB".to_string(),
        ));
    }
    let bytes = gib * 1024.0 * 1024.0 * 1024.0;
    if bytes > i64::MAX as f64 {
        return Err(AdminError::Invalid("quota is too large".to_string()));
    }
    Ok(Some(bytes.round() as i64))
}

fn parse_repeated_scopes(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|scope| !scope.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_expiry_days(value: Option<&str>) -> Result<Option<i64>, AdminError> {
    let Some(raw) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let days = raw
        .parse::<i64>()
        .map_err(|_| AdminError::Invalid("expiry must be a whole number of days".to_string()))?;
    if !(1..=36_500).contains(&days) {
        return Err(AdminError::Invalid(
            "expiry must be between 1 and 36500 days".to_string(),
        ));
    }
    Ok(Some(days))
}

#[derive(Deserialize)]
struct CreateUserForm {
    username: String,
    password: String,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    quota_gib: Option<String>,
    next: Option<String>,
}

async fn create_user(
    State(admin): State<Arc<AdminState>>,
    Actor(actor): Actor,
    Form(form): Form<CreateUserForm>,
) -> Response {
    let quota = match parse_quota_gib(form.quota_gib.as_deref()) {
        Ok(quota) => quota,
        Err(err) => return error_response(err),
    };
    let request = user_ops::NewUser {
        username: form.username,
        password: form.password,
        role: form.role.unwrap_or_else(|| "viewer".to_string()),
        quota_bytes: quota,
    };
    match user_ops::create_user(&admin, &actor, request).await {
        Ok(user) => redirect_to(form.next, &format!("/admin/users?user={}", user.id)),
        Err(err) => error_response(err),
    }
}

#[derive(Deserialize)]
struct UpdateUserForm {
    role: String,
    #[serde(default)]
    quota_gib: Option<String>,
    #[serde(default)]
    disabled: Option<String>,
    next: Option<String>,
}

async fn update_user(
    State(admin): State<Arc<AdminState>>,
    Path(id): Path<String>,
    Actor(actor): Actor,
    Form(form): Form<UpdateUserForm>,
) -> Response {
    let quota = match parse_quota_gib(form.quota_gib.as_deref()) {
        Ok(quota) => quota,
        Err(err) => return error_response(err),
    };
    let patch = user_ops::UserPatch {
        role: Some(form.role),
        quota_bytes: Some(quota),
        disabled: Some(form.disabled.is_some()),
        force_logout: false,
    };
    match user_ops::update_user(&admin, &actor, &id, patch).await {
        Ok(_) => redirect_to(form.next, &format!("/admin/users?user={id}")),
        Err(err) => error_response(err),
    }
}

async fn force_logout_user(
    State(admin): State<Arc<AdminState>>,
    Path(id): Path<String>,
    Actor(actor): Actor,
    Form(form): Form<ActionForm>,
) -> Response {
    match user_ops::force_logout(&admin, &actor, &id).await {
        Ok(()) => redirect_to(form.next, &format!("/admin/users?user={id}")),
        Err(err) => error_response(err),
    }
}

async fn delete_user(
    State(admin): State<Arc<AdminState>>,
    Path(id): Path<String>,
    Actor(actor): Actor,
    Form(form): Form<ActionForm>,
) -> Response {
    match user_ops::delete_user(&admin, &actor, &id).await {
        Ok(_) => redirect_to(form.next, "/admin/users"),
        Err(err) => error_response(err),
    }
}

#[derive(Deserialize)]
struct CreateTokenForm {
    name: String,
    #[serde(default)]
    scopes: Option<String>,
    #[serde(default)]
    expires_in_days: Option<String>,
}

async fn create_user_token(
    State(admin): State<Arc<AdminState>>,
    Path(id): Path<String>,
    Actor(actor): Actor,
    Theme(theme): Theme,
    Form(form): Form<CreateTokenForm>,
) -> Response {
    let expires_in_days = match parse_expiry_days(form.expires_in_days.as_deref()) {
        Ok(days) => days,
        Err(err) => return error_response(err),
    };
    let request = user_ops::NewToken {
        name: form.name,
        scopes: parse_repeated_scopes(form.scopes.as_deref()),
        expires_at: None,
        expires_in_days,
    };
    match user_ops::create_user_token(&admin, &actor, &id, request).await {
        Ok(created) => {
            let username = user_ops::get_user(&admin.pool, &id)
                .await
                .map(|user| user.username)
                .unwrap_or_else(|_| id.clone());
            render_users_page(
                &admin,
                theme,
                Some(&id),
                Some(NewTokenView {
                    token: created.token,
                    name: created.name,
                    scopes: created.scopes.join(", "),
                    user: username,
                }),
            )
            .await
        }
        Err(err) => error_response(err),
    }
}

async fn revoke_user_token(
    State(admin): State<Arc<AdminState>>,
    Path((id, token_id)): Path<(String, String)>,
    Actor(actor): Actor,
    Form(form): Form<ActionForm>,
) -> Response {
    match user_ops::revoke_user_token(&admin, &actor, &id, &token_id).await {
        Ok(_) => redirect_to(form.next, &format!("/admin/users?user={id}#tokens")),
        Err(err) => error_response(err),
    }
}

#[derive(Deserialize)]
struct VisibilityForm {
    visibility: String,
    next: Option<String>,
}

async fn set_collection_visibility(
    State(admin): State<Arc<AdminState>>,
    Path(slug): Path<String>,
    Actor(actor): Actor,
    Form(form): Form<VisibilityForm>,
) -> Response {
    match user_ops::set_collection_visibility(&admin, &actor, &slug, &form.visibility).await {
        Ok(_) => redirect_to(form.next, "/admin/users#visibility"),
        Err(err) => error_response(err),
    }
}

async fn backups(State(admin): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    let rows = match backup_ops::list(&admin.pool).await {
        Ok(rows) => rows,
        Err(err) => return error_response(err),
    };
    let verified = rows.iter().filter(|row| row.state == "verified").count();
    let total_size = rows.iter().map(|row| row.size_bytes).sum::<i64>();
    let latest = rows
        .first()
        .map(|row| format!("{} · {}", date_label(row.created_at), row.filename))
        .unwrap_or_else(|| "no backup yet".to_string());
    render(&BackupsPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "backups",
        rows: rows.iter().map(backup_row).collect(),
        count: format_count(i64::try_from(rows.len()).unwrap_or(i64::MAX)),
        total_size: format_bytes(total_size),
        latest,
        verified: format_count(i64::try_from(verified).unwrap_or(i64::MAX)),
        any: !rows.is_empty(),
    })
}

fn backup_row(row: &backup_ops::BackupRecord) -> BackupRowView {
    let (state_class, state_label) = match row.state.as_str() {
        "verified" => ("ok", "verified".to_string()),
        "mismatch" => ("bad", "checksum mismatch".to_string()),
        "missing" => ("bad", "file missing".to_string()),
        other => ("none", other.to_string()),
    };
    BackupRowView {
        id: row.id.clone(),
        created: date_label(row.created_at),
        filename: row.filename.clone(),
        size: format_bytes(row.size_bytes),
        sha256: short_hash(&row.sha256_hex),
        state_class,
        state_label,
        verified_at: row
            .verified_at
            .map(date_label)
            .unwrap_or_else(|| "never".to_string()),
        error: row.last_error.clone(),
    }
}

async fn config(State(admin): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    let config = match admin.config() {
        Ok(config) => config,
        Err(err) => return error_response(err),
    };
    let view = config_ops::view(config);
    let config_json = serde_json::to_string_pretty(&view.config)
        .unwrap_or_else(|_| "{\"error\":\"config could not be serialised\"}".to_string());
    render(&ConfigPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "config",
        config_json,
        valid: view.valid,
        validation_error: view.validation_error,
        restart_keys: view
            .restart_required
            .iter()
            .map(|key| RestartKeyView {
                key: key.key.to_string(),
                note: key.note.to_string(),
            })
            .collect(),
    })
}

#[derive(Deserialize)]
struct LogsQuery {
    level: Option<String>,
    module: Option<String>,
    limit: Option<usize>,
}

async fn logs(
    State(admin): State<Arc<AdminState>>,
    Theme(theme): Theme,
    Query(query): Query<LogsQuery>,
) -> Response {
    let level = query.level.unwrap_or_default();
    let module = query.module.unwrap_or_default();
    let filter = LogFilter {
        level: (!level.trim().is_empty()).then(|| level.clone()),
        module: (!module.trim().is_empty()).then(|| module.clone()),
    };
    let limit = query.limit.unwrap_or(500).clamp(1, 1000);
    let lines = admin.logs.snapshot(&filter, limit);
    render(&LogsPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "logs",
        lines: lines
            .iter()
            .map(|line| LogLineView {
                at: view::format_datetime(line.timestamp_ms),
                level: line.level.clone(),
                module: line.module.clone(),
                message: line.message.clone(),
                class: match line.level.as_str() {
                    "error" => "err",
                    "warn" => "warn",
                    "debug" | "trace" => "none",
                    _ => "",
                },
            })
            .collect(),
        level_filter: level,
        module_filter: module,
        capacity: format_count(i64::try_from(admin.logs.capacity()).unwrap_or(i64::MAX)),
        retained: format_count(i64::try_from(admin.logs.len()).unwrap_or(i64::MAX)),
        total: format_count(i64::try_from(admin.logs.total()).unwrap_or(i64::MAX)),
    })
}

#[derive(Deserialize)]
struct TakedownsQuery {
    status: Option<String>,
    takedown: Option<String>,
}

async fn takedowns(
    State(admin): State<Arc<AdminState>>,
    Theme(theme): Theme,
    Query(query): Query<TakedownsQuery>,
) -> Response {
    let all = match takedown_ops::list(&admin.pool, None, 500).await {
        Ok(rows) => rows,
        Err(err) => return error_response(err),
    };
    let status = query.status.unwrap_or_default();
    let status_filter = status.trim().to_ascii_lowercase();
    let open = all
        .iter()
        .filter(|row| matches!(row.status.as_str(), "received" | "accepted"))
        .count();
    let applied = all.iter().filter(|row| row.status == "applied").count();
    let rejected = all.iter().filter(|row| row.status == "rejected").count();

    let selected_id = query.takedown.unwrap_or_default();
    let selected_record = if selected_id.trim().is_empty() {
        None
    } else {
        match takedown_ops::get(&admin.pool, selected_id.trim()).await {
            Ok(record) => Some(record),
            Err(AdminError::NotFound(detail)) => {
                return not_found(theme, format!("/admin/takedowns?{detail}"));
            }
            Err(err) => return error_response(err),
        }
    };
    let selected = match selected_record {
        Some(record) => {
            let preview = takedown_ops::preview(&admin.pool, &record.id)
                .await
                .ok()
                .map(|preview| TakedownPreviewView {
                    title: preview.title,
                    origin: preview.origin,
                    payload_blob: preview
                        .payload_blob
                        .unwrap_or_else(|| "no payload".to_string()),
                    payload_size: format_bytes(preview.payload_size_bytes),
                    payload_served: preview.payload_served,
                    derivative_count: format_count(preview.derivative_count),
                    will_remove: preview.will_remove,
                    will_keep: preview.will_keep,
                    notice: preview.notice,
                });
            Some(takedown_detail(&record, preview))
        }
        None => None,
    };

    let rows: Vec<TakedownRowView> = all
        .iter()
        .filter(|row| status_filter.is_empty() || row.status == status_filter)
        .map(|row| takedown_row(row, selected.as_ref().map(|detail| detail.id.as_str())))
        .collect();

    render(&TakedownsPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "takedowns",
        rows,
        status_filter,
        selected,
        open: format_count(i64::try_from(open).unwrap_or(i64::MAX)),
        applied: format_count(i64::try_from(applied).unwrap_or(i64::MAX)),
        rejected: format_count(i64::try_from(rejected).unwrap_or(i64::MAX)),
    })
}

fn takedown_status(status: &str) -> (&'static str, String) {
    match status {
        "received" | "accepted" => ("warn", status.to_string()),
        "applied" => ("ok", "applied".to_string()),
        "rejected" => ("none", "rejected".to_string()),
        other => ("none", other.to_string()),
    }
}

fn takedown_row(row: &takedown_ops::TakedownRecord, selected: Option<&str>) -> TakedownRowView {
    let (status_class, status_label) = takedown_status(&row.status);
    TakedownRowView {
        id: row.id.clone(),
        created: date_label(row.created_at),
        target: row.target_id.clone(),
        requester: row.requester.clone(),
        reason: row.reason.clone(),
        status_class,
        status_label,
        selected: selected.is_some_and(|id| id == row.id),
    }
}

fn takedown_detail(
    record: &takedown_ops::TakedownRecord,
    preview: Option<TakedownPreviewView>,
) -> TakedownDetailView {
    let (status_class, status_label) = takedown_status(&record.status);
    TakedownDetailView {
        id: record.id.clone(),
        status_class,
        status_label,
        target_id: record.target_id.clone(),
        requester: record.requester.clone(),
        reason: record.reason.clone(),
        notice: record.notice.clone(),
        resolution: record.resolution.clone(),
        applied_at: record
            .applied_at
            .map(date_label)
            .unwrap_or_else(|| "not applied".to_string()),
        preview,
        can_decide: matches!(record.status.as_str(), "received" | "accepted"),
    }
}

struct CrawlSeedView {
    id: String,
    name: String,
    kind: String,
    entry: String,
    schedule: String,
    last: String,
    pages: String,
    bytes: String,
    status_class: &'static str,
    status_label: String,
    paused: bool,
}

struct CrawlHostView {
    host: String,
    robots: String,
    delay: String,
    failures: String,
    bytes: String,
    status_class: &'static str,
    status_label: String,
    blocklisted: bool,
}

#[derive(Clone)]
struct CrawlRunView {
    id: String,
    seed: String,
    status_class: &'static str,
    status_label: String,
    paused: bool,
    pages: String,
    bytes: String,
    frontier: String,
    elapsed: String,
    current_url: String,
    max_pages: String,
}

struct CrawlKvView {
    key: String,
    value: String,
}

struct CrawlDryHostView {
    host: String,
    robots: String,
    status_class: &'static str,
}

struct CrawlDryView {
    seed: String,
    discoverable: String,
    within: String,
    archived: String,
    estimated: String,
    fetched: String,
    hosts: Vec<CrawlDryHostView>,
    note: String,
}

#[derive(Template)]
#[template(path = "admin/crawl.html")]
struct CrawlPage {
    theme: String,
    nav: &'static str,
    active: &'static str,
    enabled: bool,
    stats: Vec<StatView>,
    seeds: Vec<CrawlSeedView>,
    hosts: Vec<CrawlHostView>,
    runs: Vec<CrawlRunView>,
    live: Option<CrawlRunView>,
    politeness: Vec<CrawlKvView>,
    dry_run: Option<CrawlDryView>,
    seed_summary: String,
}

async fn crawl(
    State(admin): State<Arc<AdminState>>,
    State(app): State<Arc<AppState>>,
    Theme(theme): Theme,
) -> Response {
    render_crawl(admin, app, theme, None).await
}

#[derive(Debug, Deserialize, Default)]
struct CrawlSeedForm {
    #[serde(default, alias = "seed")]
    url: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    schedule: String,
    #[serde(default)]
    max_pages: Option<u64>,
    #[serde(default)]
    max_depth: Option<u32>,
}

fn crawl_seed_host(input: &str) -> String {
    let rest = input
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(input);
    let authority = rest.split('/').next().unwrap_or(rest);
    authority
        .split('@')
        .next_back()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or(authority)
        .to_ascii_lowercase()
}

async fn crawl_add_seed(
    State(admin): State<Arc<AdminState>>,
    Form(form): Form<CrawlSeedForm>,
) -> Response {
    let url = form.url.trim().to_string();
    if url.is_empty() {
        return error_response(AdminError::Invalid("A seed URL is required.".to_string()));
    }
    let kind = match form.kind.trim() {
        "" => localwayback_crawl::SeedKind::Url,
        value => match value.parse::<localwayback_crawl::SeedKind>() {
            Ok(kind) => kind,
            Err(err) => return error_response(AdminError::Invalid(err.to_string())),
        },
    };
    let mut entry = localwayback_crawl::service::SeedEntry::default();
    match kind {
        localwayback_crawl::SeedKind::Url => entry.urls = vec![url.clone()],
        localwayback_crawl::SeedKind::Sitemap => entry.sitemap = Some(url.clone()),
        localwayback_crawl::SeedKind::Feed => entry.feed = Some(url.clone()),
        localwayback_crawl::SeedKind::IaCdx => entry.query = Some(url.clone()),
        localwayback_crawl::SeedKind::Warc => entry.warc_item_id = Some(url.clone()),
        localwayback_crawl::SeedKind::Manifest | localwayback_crawl::SeedKind::LocalList => {
            entry.file = Some(url.clone())
        }
    }
    let host = crawl_seed_host(&url);
    let mut scope = localwayback_crawl::Scope {
        value: url.clone(),
        ..localwayback_crawl::Scope::default()
    };
    if let Some(max_pages) = form.max_pages {
        scope.max_pages = max_pages;
    }
    if let Some(max_depth) = form.max_depth {
        scope.max_depth = max_depth;
    }
    let name = if form.name.trim().is_empty() {
        if host.is_empty() { url.clone() } else { host }
    } else {
        form.name.trim().to_string()
    };
    let schedule = if form.schedule.trim().is_empty() {
        None
    } else {
        Some(form.schedule.trim().to_string())
    };
    let new = localwayback_crawl::NewSeed {
        name,
        kind,
        entry,
        scope,
        schedule_cron: schedule,
        enabled: true,
    };
    match localwayback_admin::crawl::add_seed(&admin, new).await {
        Ok(_) => redirect_to(Some("/admin/crawl".to_string()), "/admin/crawl"),
        Err(err) => error_response(err),
    }
}

async fn crawl_run_seed(State(admin): State<Arc<AdminState>>, Path(id): Path<String>) -> Response {
    match localwayback_admin::crawl::run_seed(&admin, &id).await {
        Ok(_) => redirect_to(Some("/admin/crawl".to_string()), "/admin/crawl"),
        Err(err) => error_response(err),
    }
}

async fn crawl_pause_seed(
    State(admin): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Response {
    match localwayback_admin::crawl::pause_seed(&admin, &id, true).await {
        Ok(()) => redirect_to(Some("/admin/crawl".to_string()), "/admin/crawl"),
        Err(err) => error_response(err),
    }
}

async fn crawl_resume_seed(
    State(admin): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Response {
    match localwayback_admin::crawl::pause_seed(&admin, &id, false).await {
        Ok(()) => redirect_to(Some("/admin/crawl".to_string()), "/admin/crawl"),
        Err(err) => error_response(err),
    }
}

async fn crawl_pause_run(State(admin): State<Arc<AdminState>>, Path(id): Path<String>) -> Response {
    match localwayback_admin::crawl::pause_run(&admin, &id, true).await {
        Ok(_) => redirect_to(Some("/admin/crawl".to_string()), "/admin/crawl"),
        Err(err) => error_response(err),
    }
}

async fn crawl_resume_run(
    State(admin): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Response {
    match localwayback_admin::crawl::pause_run(&admin, &id, false).await {
        Ok(_) => redirect_to(Some("/admin/crawl".to_string()), "/admin/crawl"),
        Err(err) => error_response(err),
    }
}

async fn crawl_cancel_run(
    State(admin): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Response {
    match localwayback_admin::crawl::cancel_run(&admin, &id).await {
        Ok(_) => redirect_to(Some("/admin/crawl".to_string()), "/admin/crawl"),
        Err(err) => error_response(err),
    }
}

async fn crawl_block_host(
    State(admin): State<Arc<AdminState>>,
    Path(host): Path<String>,
) -> Response {
    match localwayback_admin::crawl::set_host_blocklisted(&admin, &host, true).await {
        Ok(()) => redirect_to(Some("/admin/crawl".to_string()), "/admin/crawl"),
        Err(err) => error_response(err),
    }
}

async fn crawl_unblock_host(
    State(admin): State<Arc<AdminState>>,
    Path(host): Path<String>,
) -> Response {
    match localwayback_admin::crawl::set_host_blocklisted(&admin, &host, false).await {
        Ok(()) => redirect_to(Some("/admin/crawl".to_string()), "/admin/crawl"),
        Err(err) => error_response(err),
    }
}

async fn crawl_dry_run(
    State(admin): State<Arc<AdminState>>,
    State(app): State<Arc<AppState>>,
    Path(id): Path<String>,
    Theme(theme): Theme,
) -> Response {
    match localwayback_admin::crawl::dry_run(&admin, &id).await {
        Ok(report) => {
            let dry = CrawlDryView {
                seed: report
                    .seed_id
                    .clone()
                    .split('-')
                    .next()
                    .unwrap_or(&report.seed_id)
                    .to_string(),
                discoverable: format_count(report.urls_discoverable as i64),
                within: format_count(report.within_scope as i64),
                archived: format_count(report.already_archived as i64),
                estimated: format_bytes(report.estimated_bytes as i64),
                fetched: report.fetched.join(" · "),
                hosts: report
                    .hosts
                    .iter()
                    .map(|host| CrawlDryHostView {
                        host: host.host.clone(),
                        robots: host.robots.clone(),
                        status_class: if host.allowed { "ok" } else { "warn" },
                    })
                    .collect(),
                note: report.note,
            };
            render_crawl(admin, app, theme, Some(dry)).await
        }
        Err(err) => error_response(err),
    }
}

async fn render_crawl(
    admin: Arc<AdminState>,
    app: Arc<AppState>,
    theme: &'static str,
    dry_run: Option<CrawlDryView>,
) -> Response {
    let overview = match localwayback_admin::crawl::overview(&admin).await {
        Ok(overview) => overview,
        Err(err) => return error_response(err),
    };
    let now = now_ms();

    let mut seeds = Vec::new();
    for seed in &overview.seeds {
        let run = overview
            .runs
            .iter()
            .find(|run| run.seed_id.as_deref() == Some(seed.id.as_str()));
        let counters = run.map(|run| run.counters());
        let (status_class, status_label) = if seed.paused {
            ("warn", "paused".to_string())
        } else if !seed.enabled {
            ("none", "disabled".to_string())
        } else if let Some(run) = run {
            let (class, label) = crawl_run_status(run.status.as_str());
            match &run.stopped_reason {
                Some(reason) => (class, format!("{label} · {reason}")),
                None => (class, label),
            }
        } else {
            ("none", "never run".to_string())
        };
        seeds.push(CrawlSeedView {
            id: seed.id.clone(),
            name: seed.name.clone(),
            kind: seed.kind.as_str().to_string(),
            entry: seed_entry_label(&seed.entry_json),
            schedule: seed_schedule_label(seed, now),
            last: run
                .and_then(|run| run.started_at)
                .or(seed.last_run_at)
                .map(date_label)
                .unwrap_or_else(|| "never".to_string()),
            pages: counters
                .as_ref()
                .map(|counters| format_count(counters.pages_done as i64))
                .unwrap_or_else(|| "0".to_string()),
            bytes: counters
                .as_ref()
                .map(|counters| format_bytes(counters.bytes as i64))
                .unwrap_or_else(|| "0 B".to_string()),
            status_class,
            status_label,
            paused: seed.paused,
        });
    }

    let mut hosts = Vec::new();
    for host in &overview.hosts {
        let circuit_open = host.circuit_open_until.is_some_and(|until| until > now);
        let (status_class, status_label) = if host.blocklisted {
            ("bad", "blocklisted".to_string())
        } else if circuit_open {
            ("warn", "circuit open".to_string())
        } else if host.robots_status.as_deref() == Some("deferred") {
            ("warn", "deferred".to_string())
        } else {
            ("ok", "closed".to_string())
        };
        hosts.push(CrawlHostView {
            host: host.host.clone(),
            robots: crawl_robots_label(host.robots_status.as_deref(), host.crawl_delay_ms),
            delay: format!(
                "{} ms",
                host.crawl_delay_ms
                    .unwrap_or(app.config.crawl.default_delay_ms as i64)
            ),
            failures: host.consecutive_failures.to_string(),
            bytes: format_bytes(host.bytes_today),
            status_class,
            status_label,
            blocklisted: host.blocklisted,
        });
    }

    let mut runs = Vec::new();
    let mut live = None;
    for run in &overview.runs {
        let counters = run.counters();
        let seed_name = run
            .seed_id
            .as_ref()
            .and_then(|seed_id| overview.seeds.iter().find(|seed| &seed.id == seed_id))
            .map(|seed| seed.name.clone())
            .unwrap_or_else(|| "unknown seed".to_string());
        let (status_class, status_label) = crawl_run_status(run.status.as_str());
        let paused = run.status.as_str() == "paused";
        let view = CrawlRunView {
            id: run.id.clone(),
            seed: seed_name,
            status_class,
            status_label,
            paused,
            pages: format_count(counters.pages_done as i64),
            bytes: format_bytes(counters.bytes as i64),
            frontier: format_count(counters.frontier_remaining as i64),
            elapsed: run
                .started_at
                .map(|started| age_label(started, now))
                .unwrap_or_else(|| "not started".to_string()),
            current_url: counters.current_url.clone().unwrap_or_default(),
            max_pages: run
                .seed_id
                .as_ref()
                .and_then(|seed_id| overview.seeds.iter().find(|seed| &seed.id == seed_id))
                .map(|seed| seed_max_pages(&seed.scope_json))
                .unwrap_or_else(|| "unknown".to_string()),
        };
        if live.is_none() && matches!(run.status.as_str(), "queued" | "running" | "paused") {
            live = Some(CrawlRunView {
                id: view.id.clone(),
                seed: view.seed.clone(),
                status_class: view.status_class,
                status_label: view.status_label.clone(),
                paused: view.paused,
                pages: view.pages.clone(),
                bytes: view.bytes.clone(),
                frontier: view.frontier.clone(),
                elapsed: view.elapsed.clone(),
                current_url: view.current_url.clone(),
                max_pages: view.max_pages.clone(),
            });
        }
        runs.push(view);
    }
    runs.truncate(20);

    let total_pages: u64 = overview
        .runs
        .iter()
        .map(|run| run.counters().pages_done)
        .sum();
    let total_bytes: i64 = overview.hosts.iter().map(|host| host.bytes_today).sum();
    let stats = vec![
        stat(
            "active runs",
            overview.active_runs.to_string(),
            format!("{} seeds configured", overview.seeds.len()),
        ),
        stat(
            "pages captured",
            format_count(total_pages as i64),
            "across recorded runs".to_string(),
        ),
        stat(
            "bytes today",
            format_bytes(total_bytes),
            format!(
                "cap {} per host",
                format_bytes(app.config.crawl.max_host_bytes_per_day as i64)
            ),
        ),
        stat(
            "hosts paused",
            overview.paused_hosts.to_string(),
            format!("{} blocklisted", overview.blocklisted_hosts),
        ),
    ];

    let crawl_config = &app.config.crawl;
    let politeness = vec![
        crawl_kv(
            "global concurrency",
            crawl_config.global_concurrency.to_string(),
        ),
        crawl_kv("per host", crawl_config.per_host_concurrency.to_string()),
        crawl_kv(
            "default delay",
            format!("{} ms", crawl_config.default_delay_ms),
        ),
        crawl_kv(
            "window",
            crawl_config
                .crawl_window
                .clone()
                .unwrap_or_else(|| "always".to_string()),
        ),
        crawl_kv("UA", crawl_config.user_agent()),
        crawl_kv(
            "private targets",
            if crawl_config.allow_private_targets {
                "allowlisted only".to_string()
            } else {
                "blocked".to_string()
            },
        ),
        crawl_kv(
            "batch",
            format!(
                "{} URLs / {} s",
                crawl_config.batch_urls, crawl_config.batch_seconds
            ),
        ),
        crawl_kv(
            "SSRF guard",
            "resolve, pin IP, re-check redirects".to_string(),
        ),
    ];

    render(&CrawlPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "crawl",
        enabled: overview.enabled,
        stats,
        seeds,
        hosts,
        runs,
        live,
        politeness,
        dry_run,
        seed_summary: format!(
            "{} seeds · {} active runs · missed schedules coalesce into one catch-up run",
            overview.seeds.len(),
            overview.active_runs
        ),
    })
}

/// `manual`, or the cron text plus when the scheduler will next start it.
fn seed_schedule_label(seed: &localwayback_crawl::Seed, now: i64) -> String {
    let Some(cron) = seed.schedule_cron.as_deref() else {
        return "manual".to_string();
    };
    let Ok(schedule) = localwayback_crawl::Schedule::parse(cron) else {
        return format!("{cron} · unsupported, never runs");
    };
    if seed.paused || !seed.enabled {
        return format!("{cron} · not scheduled (paused or disabled)");
    }
    let anchor = seed.last_run_at.unwrap_or(seed.created_at);
    match schedule.next_after(anchor) {
        Some(next) if next > now => format!("{cron} · next {}", date_label(next)),
        Some(_) => format!("{cron} · due now"),
        None => cron.to_string(),
    }
}

fn crawl_run_status(status: &str) -> (&'static str, String) {
    match status {
        "queued" => ("run", "queued".to_string()),
        "running" => ("run", "running".to_string()),
        "paused" => ("warn", "paused".to_string()),
        "done" => ("ok", "done".to_string()),
        "aborted" => ("warn", "aborted".to_string()),
        "failed" => ("bad", "failed".to_string()),
        other => ("none", other.to_string()),
    }
}

fn crawl_robots_label(robots_status: Option<&str>, crawl_delay_ms: Option<i64>) -> String {
    let status = robots_status.unwrap_or("unknown");
    match status {
        "ok" => match crawl_delay_ms {
            Some(delay) if delay > 0 => format!("allow · crawl-delay {} s", delay / 1000),
            _ => "allow".to_string(),
        },
        "missing" => "allow (no robots.txt)".to_string(),
        "blocked" => "disallow (robots 403)".to_string(),
        "deferred" => "deferred".to_string(),
        other => other.to_string(),
    }
}

fn seed_entry_label(entry_json: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(entry_json) else {
        return "invalid entry".to_string();
    };
    for key in ["url", "sitemap", "feed", "query", "file", "warc_item_id"] {
        if let Some(value) = value.get(key).and_then(Value::as_str) {
            return value.to_string();
        }
    }
    if let Some(url) = value
        .get("urls")
        .and_then(Value::as_array)
        .and_then(|urls| urls.first())
        .and_then(Value::as_str)
    {
        return url.to_string();
    }
    "—".to_string()
}

fn seed_max_pages(scope_json: &str) -> String {
    serde_json::from_str::<Value>(scope_json)
        .ok()
        .and_then(|value| value.get("max_pages").and_then(Value::as_u64))
        .map(|value| format_count(value as i64))
        .unwrap_or_else(|| "unknown".to_string())
}

fn crawl_kv(key: &str, value: String) -> CrawlKvView {
    CrawlKvView {
        key: key.to_string(),
        value,
    }
}

async fn torrents(State(app): State<Arc<AppState>>, Theme(theme): Theme) -> Response {
    let status = match gate::status(&app.pool, &app.config).await {
        Ok(status) => status,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{err}\n")).into_response(),
    };
    let mut page = TorrentsAdminPage {
        theme,
        nav: "admin",
        active: "torrents",
        status,
        torrent_total: "0".to_string(),
        torrent_indexed: "0".to_string(),
        torrent_bytes: "0 B".to_string(),
        torrents_held: "0 B".to_string(),
        dht: None,
        dht_runs: Vec::new(),
        blocklist: Vec::new(),
    };
    if !page.status.effective {
        return render(&page);
    }
    if let Ok(stats) = torrent_repo::stats(&app.pool).await {
        page.torrent_total = format_count(stats.torrents);
        page.torrent_indexed = format_count(stats.indexed);
        page.torrent_bytes = format_bytes(stats.total_bytes);
        page.torrents_held = format_bytes(stats.bytes_held);
    }
    if !page.status.dht_effective {
        return render(&page);
    }
    if let Ok(summary) = dht::repo::summary(&app.pool).await {
        page.dht = Some(DhtAdminView {
            nodes: format_count(summary.nodes),
            stale_nodes: format_count(summary.stale_nodes),
            discoveries: format_count(summary.discoveries),
            pending: format_count(summary.pending),
            fetched: format_count(summary.fetched),
            failed: format_count(summary.failed),
            blocked: format_count(summary.blocked),
            skipped: format_count(summary.skipped),
            observations: format_count(summary.observations),
            blocklist: format_count(summary.blocklist),
            queue_depth: format_count(summary.queue_depth),
            last_run: summary
                .last_run_at
                .map(format_datetime)
                .unwrap_or_else(|| "never".to_string()),
        });
    }
    if let Ok(runs) = dht::repo::recent_runs(&app.pool, 10).await {
        page.dht_runs = runs
            .iter()
            .map(|run| DhtRunView {
                id: run.id.clone(),
                started: format_datetime(run.started_at),
                finished: run
                    .finished_at
                    .map(format_datetime)
                    .unwrap_or_else(|| "running".to_string()),
                counters: run.counters_json.clone().unwrap_or_default(),
                stopped: run.stopped_reason.clone().unwrap_or_default(),
            })
            .collect();
    }
    if let Ok(entries) = dht::repo::blocklist(&app.pool, 100).await {
        page.blocklist = entries
            .iter()
            .map(|entry| DhtBlockView {
                hash: entry.sha1_hex.clone(),
                reason: entry.reason.clone().unwrap_or_default(),
                added: format_datetime(entry.added_at),
                source: entry.source.clone().unwrap_or_default(),
            })
            .collect();
    }
    render(&page)
}

#[derive(Deserialize)]
struct JobsQuery {
    status: Option<String>,
    kind: Option<String>,
    cursor: Option<String>,
    job: Option<String>,
}

async fn jobs(
    State(admin): State<Arc<AdminState>>,
    Theme(theme): Theme,
    Query(query): Query<JobsQuery>,
) -> Response {
    let status = query.status.unwrap_or_default();
    let kind = query.kind.unwrap_or_default();
    let filter = queries::JobFilter {
        status: (!status.is_empty()).then(|| status.clone()),
        kind: (!kind.is_empty()).then(|| kind.clone()),
    };
    let result: Result<_, AdminError> = async {
        let page = queries::list_jobs(&admin.pool, &filter, query.cursor.as_deref(), 50).await?;
        let counts = queries::job_counts(&admin.pool).await?;
        let kinds = queries::job_kinds(&admin.pool).await?;
        let selected = match query.job.as_deref().filter(|id| !id.is_empty()) {
            Some(id) => Some(queries::job_detail(&admin.pool, id).await?),
            None => None,
        };
        Ok((page, counts, kinds, selected))
    }
    .await;
    let (page, counts, kinds, selected) = match result {
        Ok(values) => values,
        Err(AdminError::NotFound(detail)) => {
            return not_found(theme, format!("/jobs?{detail}"));
        }
        Err(err) => return error_response(err),
    };
    let now = now_ms();
    let selected_id = selected.as_ref().map(|detail| detail.job.id.clone());
    let total_label = format_count(counts.iter().map(|count| count.count).sum::<i64>());
    render(&JobsPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "jobs",
        status_filter: status,
        kind_filter: kind,
        kinds,
        counts: counts_view(&counts),
        jobs: page
            .jobs
            .iter()
            .map(|job| {
                job_row(
                    job,
                    now,
                    selected_id.as_deref().is_some_and(|id| id == job.id),
                )
            })
            .collect(),
        selected: selected.as_ref().map(job_detail_view),
        next_cursor: page.next_cursor,
        total_label,
    })
}

fn job_detail_view(detail: &JobDetail) -> JobDetailView {
    let (status_class, status_label) = status_view(&detail.job.status);
    let payload = serde_json::to_string_pretty(&detail.payload)
        .unwrap_or_else(|_| detail.raw_payload.clone());
    let progress = detail
        .progress
        .as_ref()
        .and_then(|value| serde_json::to_string_pretty(value).ok())
        .unwrap_or_else(|| "no progress reported".to_string());
    let timings = vec![
        JobTimingView {
            label: "created".to_string(),
            value: date_label(detail.timings.created_at),
        },
        JobTimingView {
            label: "updated".to_string(),
            value: date_label(detail.timings.updated_at),
        },
        JobTimingView {
            label: "run after".to_string(),
            value: date_label(detail.timings.run_after),
        },
        JobTimingView {
            label: "locked at".to_string(),
            value: detail
                .timings
                .locked_at
                .map(date_label)
                .unwrap_or_else(|| "—".to_string()),
        },
        JobTimingView {
            label: "lease until".to_string(),
            value: detail
                .timings
                .in_flight_until
                .map(date_label)
                .unwrap_or_else(|| "—".to_string()),
        },
    ];
    JobDetailView {
        id: detail.job.id.clone(),
        kind: detail.job.kind.clone(),
        status_class,
        status_label,
        payload,
        progress,
        error: detail.job.last_error.clone(),
        attempt: format!("{} of {}", detail.job.attempts, detail.job.max_attempts),
        timings,
        retry_allowed: matches!(detail.job.status.as_str(), "failed" | "dead" | "cancelled"),
        cancel_allowed: matches!(detail.job.status.as_str(), "queued" | "running"),
        next: format!("/jobs?job={}", detail.job.id),
    }
}

#[derive(Deserialize)]
struct AuditQuery {
    actor: Option<String>,
    action: Option<String>,
    since: Option<String>,
    cursor: Option<String>,
}

async fn audit(
    State(admin): State<Arc<AdminState>>,
    Theme(theme): Theme,
    Query(query): Query<AuditQuery>,
) -> Response {
    let filter = queries::AuditFilter {
        actor: query.actor.clone(),
        action: query.action.clone(),
        since: query.since.clone(),
    };
    let page = match queries::audit_log(&admin.pool, &filter, query.cursor.as_deref(), 100).await {
        Ok(page) => page,
        Err(AdminError::Invalid(detail)) => return error_response(AdminError::Invalid(detail)),
        Err(err) => return error_response(err),
    };
    render(&AuditPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "audit",
        actor_filter: query.actor.unwrap_or_default(),
        action_filter: query.action.unwrap_or_default(),
        since_filter: query.since.unwrap_or_default(),
        entries: page.entries.iter().map(audit_entry_view).collect(),
        total: format_count(page.total),
        next_cursor: page.next_cursor,
    })
}

async fn integrity(
    State(admin): State<Arc<AdminState>>,
    State(app): State<Arc<AppState>>,
    Theme(theme): Theme,
) -> Response {
    let result: Result<_, AdminError> = async {
        let summary = queries::integrity_summary(&admin.pool).await?;
        let problems = queries::problem_replicas(&admin.pool, 50).await?;
        let quarantine = queries::quarantined(&admin.pool, 100).await?;
        let trash = queries::trash_entries(&admin.pool, 100).await?;
        let at_risk = formats::at_risk_report(&admin.pool, Access::PRIVILEGED, None, 6, 0).await?;
        let parity = queries::parity_sets(&admin.pool, 100).await?;
        Ok((summary, problems, quarantine, trash, at_risk, parity))
    }
    .await;
    let (summary, problems, quarantine, trash, at_risk, parity) = match result {
        Ok(values) => values,
        Err(err) => return error_response(err),
    };
    let stats = vec![
        stat(
            "present replicas",
            summary.present.to_string(),
            format!("{} corrupt", summary.corrupt),
        ),
        stat(
            "missing replicas",
            summary.missing.to_string(),
            "files absent during reconcile".to_string(),
        ),
        stat(
            "quarantine open",
            summary.quarantine_open.to_string(),
            "holding area, never served".to_string(),
        ),
        stat(
            "orphans (last doctor)",
            summary.orphan_count.to_string(),
            "files not in the database".to_string(),
        ),
    ];
    let doctor = summary.last_doctor.as_ref().map(doctor_view);
    render(&IntegrityPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "integrity",
        stats,
        summary: summary_view(&summary, &at_risk),
        problems: problems.iter().map(problem_view).collect(),
        quarantine: quarantine
            .iter()
            .map(|entry| QuarantineView {
                id: entry.id.clone(),
                tier: entry.tier.clone(),
                key: entry.backend_key.clone(),
                quarantine_key: entry.quarantine_key.clone(),
                reason: entry.reason.clone(),
                size: entry
                    .size_bytes
                    .map(format_bytes)
                    .unwrap_or_else(|| "unknown".to_string()),
                found: date_label(entry.created_at),
            })
            .collect(),
        trash: trash
            .iter()
            .map(|entry| TrashView {
                short: short_hash(&entry.blob_hash),
                tier: entry.tier.clone(),
                size: entry
                    .size_bytes
                    .map(format_bytes)
                    .unwrap_or_else(|| "unknown".to_string()),
                expires: date_label(entry.expires_at),
            })
            .collect(),
        parity_enabled: app.config.parity.enabled,
        parity: parity.iter().map(parity_view).collect(),
        doctor,
        verify_sample: app.config.storage.verify_sample_pct_per_day.to_string(),
        retention_days: app.config.storage.trash_retention_days.to_string(),
    })
}

#[derive(Deserialize)]
struct AtRiskQuery {
    format: Option<String>,
    offset: Option<i64>,
}

async fn at_risk(
    State(admin): State<Arc<AdminState>>,
    Theme(theme): Theme,
    Query(query): Query<AtRiskQuery>,
) -> Response {
    let format = query
        .format
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let report = match formats::at_risk_report(
        &admin.pool,
        Access::PRIVILEGED,
        format,
        50,
        query.offset.unwrap_or(0),
    )
    .await
    {
        Ok(report) => report,
        Err(err) => return error_response(err.into()),
    };
    render(&AtRiskPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "at-risk",
        format_filter: format.unwrap_or_default().to_string(),
        formats: report
            .formats
            .iter()
            .map(|entry| AtRiskCountView {
                id: entry.format_id.clone(),
                label: entry.label.clone(),
                count: format_count(entry.count),
                bytes: format_bytes(entry.bytes),
                migration: entry.migration.clone(),
                link: format!("/admin/at-risk?format={}", entry.format_id),
            })
            .collect(),
        items: report
            .items
            .iter()
            .map(|item| AtRiskItemView {
                id: item.item_id.clone(),
                title: item.title.clone(),
                filename: item
                    .filename
                    .clone()
                    .unwrap_or_else(|| "(no filename)".to_string()),
                format_label: item.label.clone(),
                reason: item.reason.clone(),
                migration: item.migration.clone(),
                size: format_bytes(item.size_bytes),
                created: date_label(item.created_at),
            })
            .collect(),
        total_items: format_count(report.total_items),
        total_bytes: format_bytes(report.total_bytes),
        matching: format_count(report.matching),
        next_offset: report.next_offset,
        empty: report.matching == 0,
    })
}

async fn notifications(State(admin): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    let result = async {
        let unread = notification_repo::unread_count(&admin.pool).await?;
        let notifications = notification_repo::list(&admin.pool, false, 100, 0).await?;
        Ok::<_, localwayback_core::CoreError>((unread, notifications))
    }
    .await;
    let (unread, notifications) = match result {
        Ok(values) => values,
        Err(err) => return error_response(err.into()),
    };
    render(&NotificationsPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "notifications",
        unread: format_count(unread),
        empty: notifications.is_empty(),
        notifications: notifications
            .iter()
            .map(|record| NotificationView {
                id: record.id.clone(),
                level: record.level.clone(),
                level_class: match record.level.as_str() {
                    "error" | "critical" | "fatal" => "bad",
                    "warn" | "warning" => "warn",
                    _ => "ok",
                },
                code: record.code.clone(),
                message: record.message.clone(),
                created: date_label(record.created_at),
                detail: record.detail().map(|value| {
                    let text =
                        serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
                    if text.chars().count() > 800 {
                        format!("{}…", text.chars().take(800).collect::<String>())
                    } else {
                        text
                    }
                }),
            })
            .collect(),
    })
}

async fn mark_notification(
    State(admin): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(err) = notification_repo::mark_ids(&admin.pool, &[id]).await {
        return error_response(err.into());
    }
    Redirect::to("/admin/notifications").into_response()
}

async fn mark_all_notifications(State(admin): State<Arc<AdminState>>) -> Response {
    if let Err(err) = notification_repo::mark_all(&admin.pool).await {
        return error_response(err.into());
    }
    Redirect::to("/admin/notifications").into_response()
}

#[derive(Deserialize)]
struct BlobIndexQuery {
    hash: Option<String>,
}

async fn blob_index(
    State(admin): State<Arc<AdminState>>,
    Theme(theme): Theme,
    Query(query): Query<BlobIndexQuery>,
) -> Response {
    if let Some(hash) = query.hash.as_deref().filter(|hash| !hash.trim().is_empty()) {
        return blob(State(admin), Theme(theme), Path(hash.to_string())).await;
    }
    let result: Result<_, AdminError> = async {
        let blobs = queries::recent_blobs(&admin.pool, 20).await?;
        let total = localwayback_core::repos::blobs::count(&admin.pool).await?;
        Ok((blobs, total))
    }
    .await;
    let (blobs, total) = match result {
        Ok(values) => values,
        Err(err) => return error_response(err),
    };
    render(&BlobIndexPage {
        theme: theme.to_string(),
        nav: "admin",
        active: "blob",
        query: query.hash.unwrap_or_default(),
        blobs: blobs
            .iter()
            .map(|blob| RecentBlobView {
                hash: blob.blake3_hex.clone(),
                short: short_hash(&blob.blake3_hex),
                size: format_bytes(blob.size_bytes),
                mime: blob
                    .mime
                    .clone()
                    .unwrap_or_else(|| "application/octet-stream".to_string()),
                kind: blob.media_kind.clone(),
                created: date_label(blob.created_at),
            })
            .collect(),
        total: format_count(total),
    })
}

async fn blob(
    State(admin): State<Arc<AdminState>>,
    Theme(theme): Theme,
    Path(hash): Path<String>,
) -> Response {
    match queries::blob_detail(&admin.pool, &hash).await {
        Ok(detail) => render(&blob_page(theme.to_string(), detail)),
        Err(AdminError::NotFound(_)) => not_found(theme, format!("/admin/blobs/{hash}")),
        Err(err) => error_response(err),
    }
}

async fn preferences(Theme(theme): Theme, ThemeChoice(choice): ThemeChoice) -> Response {
    render(&PreferencesPage {
        theme: theme.to_string(),
        nav: "admin",
        choice: choice.to_string(),
    })
}

#[derive(Deserialize)]
struct PreferencesForm {
    theme: Option<String>,
}

async fn save_preferences(Form(form): Form<PreferencesForm>) -> Response {
    let choice = match form.theme.as_deref() {
        Some("dark") => "dark",
        Some("light") => "light",
        _ => "system",
    };
    let mut response = Redirect::to("/preferences").into_response();
    let cookie = format!("lw_theme={choice}; Path=/; Max-Age=31536000; SameSite=Lax");
    match HeaderValue::from_str(&cookie) {
        Ok(value) => {
            response.headers_mut().insert(header::SET_COOKIE, value);
        }
        Err(err) => {
            tracing::error!(error = %err, "could not build theme cookie");
        }
    }
    response
}

#[derive(Deserialize)]
struct ActionForm {
    next: Option<String>,
}

async fn retry_job(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match commands::retry_job(&admin, &id).await {
        Ok(_) => redirect_to(form.next, &format!("/jobs?job={id}")),
        Err(err) => error_response(err),
    }
}

async fn cancel_job(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match commands::cancel_job(&admin, &id).await {
        Ok(_) => redirect_to(form.next, &format!("/jobs?job={id}")),
        Err(err) => error_response(err),
    }
}

async fn pause_kind(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(kind): Path<String>,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match commands::pause_kind(&admin, &kind).await {
        Ok(_) => redirect_to(form.next, "/jobs"),
        Err(err) => error_response(err),
    }
}

async fn resume_kind(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(kind): Path<String>,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match commands::resume_kind(&admin, &kind).await {
        Ok(_) => redirect_to(form.next, "/jobs"),
        Err(err) => error_response(err),
    }
}

async fn run_scrub(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match commands::enqueue_scrub(&admin, None, None, None).await {
        Ok(_) => redirect_to(form.next, "/admin/integrity"),
        Err(err) => error_response(err),
    }
}

async fn run_doctor(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match commands::enqueue_doctor(&admin).await {
        Ok(_) => redirect_to(form.next, "/admin/integrity"),
        Err(err) => error_response(err),
    }
}

#[derive(Deserialize)]
struct ParityCreateForm {
    blob_hash: String,
    #[serde(default)]
    collection: Option<String>,
    #[serde(default)]
    next: Option<String>,
}

async fn create_parity(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Form(form): Form<ParityCreateForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    let collection = form
        .collection
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    match commands::parity_create(&admin, form.blob_hash.trim(), collection, false).await {
        Ok(_) => redirect_to(form.next, "/admin/integrity"),
        Err(err) => error_response(err),
    }
}

async fn verify_parity(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match commands::parity_verify(&admin, &id, false).await {
        Ok(_) => redirect_to(form.next, "/admin/integrity"),
        Err(err) => error_response(err),
    }
}

async fn repair_parity(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match commands::parity_repair(&admin, &id, false).await {
        Ok(_) => redirect_to(form.next, "/admin/integrity"),
        Err(err) => error_response(err),
    }
}

async fn delete_parity(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match commands::parity_delete(&admin, &id).await {
        Ok(_) => redirect_to(form.next, "/admin/integrity"),
        Err(err) => error_response(err),
    }
}

async fn adopt_quarantine(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match commands::adopt_quarantine(&admin, &id).await {
        Ok(_) => redirect_to(form.next, "/admin/integrity"),
        Err(err) => error_response(err),
    }
}

async fn purge_quarantine(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match commands::purge_quarantine(&admin, &id).await {
        Ok(_) => redirect_to(form.next, "/admin/integrity"),
        Err(err) => error_response(err),
    }
}

async fn verify_blob(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(hash): Path<String>,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match commands::enqueue_blob_verify(&admin, &hash).await {
        Ok(_) => redirect_to(form.next, &format!("/admin/blobs/{hash}")),
        Err(err) => error_response(err),
    }
}

async fn create_backup(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match backup_ops::create(&admin).await {
        Ok(_) => redirect_to(form.next, "/admin/backups"),
        Err(err) => error_response(err),
    }
}

async fn verify_backup(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match backup_ops::verify(&admin, &id).await {
        Ok(_) => redirect_to(form.next, "/admin/backups"),
        Err(err) => error_response(err),
    }
}

async fn delete_backup(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    Form(form): Form<ActionForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match backup_ops::delete(&admin, &id).await {
        Ok(_) => redirect_to(form.next, "/admin/backups"),
        Err(err) => error_response(err),
    }
}

#[derive(Deserialize)]
struct CreateTakedownForm {
    target_id: String,
    requester: String,
    reason: String,
    notice: Option<String>,
    next: Option<String>,
}

async fn create_takedown(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Form(form): Form<CreateTakedownForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    let request = takedown_ops::NewTakedown {
        target_type: "item".to_string(),
        target_id: form.target_id,
        requester: form.requester,
        reason: form.reason,
        notice: form.notice,
    };
    match takedown_ops::create(&admin, &request).await {
        Ok(record) => redirect_to(
            form.next,
            &format!("/admin/takedowns?takedown={}", record.id),
        ),
        Err(err) => error_response(err),
    }
}

#[derive(Deserialize)]
struct ApplyTakedownForm {
    notice: Option<String>,
    next: Option<String>,
}

async fn apply_takedown(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    Form(form): Form<ApplyTakedownForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match takedown_ops::apply(&admin, &id, form.notice.as_deref()).await {
        Ok(_) => redirect_to(form.next, &format!("/admin/takedowns?takedown={id}")),
        Err(err) => error_response(err),
    }
}

#[derive(Deserialize)]
struct RejectTakedownForm {
    reason: String,
    next: Option<String>,
}

async fn reject_takedown(
    State(admin): State<Arc<AdminState>>,
    actor: Actor,
    Path(id): Path<String>,
    Form(form): Form<RejectTakedownForm>,
) -> Response {
    let admin = admin.with_actor(&actor);
    match takedown_ops::reject(&admin, &id, &form.reason).await {
        Ok(_) => redirect_to(form.next, &format!("/admin/takedowns?takedown={id}")),
        Err(err) => error_response(err),
    }
}

#[allow(dead_code)]
fn stamp() -> String {
    const FORMAT: &[time::format_description::FormatItem<'static>] =
        format_description!("[hour]:[minute]:[second]");
    OffsetDateTime::now_utc()
        .format(FORMAT)
        .unwrap_or_else(|_| String::from("--:--:--"))
}
