//! Read-only queries behind the admin API and the server-rendered console.
//!
//! Every function takes the pool (or [`AdminState`]) and returns plain data.
//! Formatting, HTML escaping and presentation live in the UI crate.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use localwayback_core::db::QueryBuilder;
use localwayback_core::ids::now_ms;
use localwayback_core::jobs::{JobQueue, JobRecord};
use localwayback_core::repos::blobs::{self, BlobRecord};
use localwayback_core::repos::items::{self, ItemRecord, OriginCheckRecord};
use localwayback_core::repos::parity::{self, ParitySetSummary};
use localwayback_core::repos::quarantine::{self, QuarantineRecord};
use localwayback_core::repos::replicas::{self, ReplicaRecord};
use localwayback_core::repos::tiers::{self, TierRecord};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::AnyPool;

use crate::error::{AdminError, Result};
use crate::state::AdminState;
use localwayback_core::db::DbBool;

const JOB_COLUMNS: &str = "id, kind, payload_json, status, priority, attempts,
     max_attempts, run_after, in_flight_until, locked_by, locked_at, progress_json,
     last_error, parent_job_id, dedupe_key, created_at, updated_at";

// ------------------------------------------------------------------ cursors

pub fn encode_cursor(created_at: i64, id: &str) -> String {
    format!("{created_at}:{id}")
}

pub fn decode_cursor(cursor: &str) -> Result<(i64, String)> {
    let Some((created, id)) = cursor.split_once(':') else {
        return Err(AdminError::Invalid(
            "cursor must be <created_at_ms>:<id>".to_string(),
        ));
    };
    let created_at = created
        .parse::<i64>()
        .map_err(|_| AdminError::Invalid("cursor timestamp is invalid".to_string()))?;
    if id.is_empty() || id.len() > 64 {
        return Err(AdminError::Invalid("cursor id is invalid".to_string()));
    }
    Ok((created_at, id.to_string()))
}

// -------------------------------------------------------------------- jobs

#[derive(Debug, Clone, Serialize)]
pub struct JobSummary {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub priority: i64,
    pub attempts: i64,
    pub max_attempts: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub run_after: i64,
    pub in_flight_until: Option<i64>,
    pub locked_by: Option<String>,
    pub parent_job_id: Option<String>,
    pub last_error: Option<String>,
    pub progress: Option<Value>,
}

impl JobSummary {
    fn from_record(record: &JobRecord) -> Self {
        Self {
            id: record.id.clone(),
            kind: record.kind.clone(),
            status: record.status.clone(),
            priority: record.priority,
            attempts: record.attempts,
            max_attempts: record.max_attempts,
            created_at: record.created_at,
            updated_at: record.updated_at,
            run_after: record.run_after,
            in_flight_until: record.in_flight_until,
            locked_by: record.locked_by.clone(),
            parent_job_id: record.parent_job_id.clone(),
            last_error: record.last_error.clone(),
            progress: record
                .progress_json
                .as_deref()
                .and_then(|json| serde_json::from_str(json).ok()),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct JobFilter {
    pub status: Option<String>,
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobPage {
    pub jobs: Vec<JobSummary>,
    pub next_cursor: Option<String>,
}

pub async fn list_jobs(
    pool: &AnyPool,
    filter: &JobFilter,
    cursor: Option<&str>,
    limit: i64,
) -> Result<JobPage> {
    let limit = limit.clamp(1, 200);
    let decode = cursor.map(decode_cursor).transpose()?;

    let mut query = QueryBuilder::new("SELECT ");
    query.push(JOB_COLUMNS);
    query.push(" FROM jobs WHERE 1 = 1");
    if let Some(status) = filter.status.as_deref().filter(|value| !value.is_empty()) {
        query.push(" AND status = ").push_bind(status);
    }
    if let Some(kind) = filter.kind.as_deref().filter(|value| !value.is_empty()) {
        query.push(" AND kind = ").push_bind(kind);
    }
    if let Some((created_at, id)) = decode {
        query
            .push(" AND (created_at < ")
            .push_bind(created_at)
            .push(" OR (created_at = ")
            .push_bind(created_at)
            .push(" AND id < ")
            .push_bind(id)
            .push("))");
    }
    query
        .push(" ORDER BY created_at DESC, id DESC LIMIT ")
        .push_bind(limit + 1);

    let mut rows = query.build_query_as::<JobRecord>().fetch_all(pool).await?;
    let has_more = i64::try_from(rows.len()).unwrap_or(0) > limit;
    if has_more {
        rows.truncate(usize::try_from(limit).unwrap_or(rows.len()));
    }
    let next_cursor = if has_more {
        rows.last()
            .map(|job| encode_cursor(job.created_at, &job.id))
    } else {
        None
    };
    Ok(JobPage {
        jobs: rows.iter().map(JobSummary::from_record).collect(),
        next_cursor,
    })
}

pub async fn job(pool: &AnyPool, id: &str) -> Result<JobRecord> {
    let sql = format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id = ?");
    localwayback_core::db::query_as::<JobRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("job {id}")))
}

#[derive(Debug, Clone, Serialize)]
pub struct JobTimings {
    pub created_at: i64,
    pub updated_at: i64,
    pub run_after: i64,
    pub locked_at: Option<i64>,
    pub in_flight_until: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobDetail {
    #[serde(flatten)]
    pub job: JobSummary,
    pub payload: Value,
    pub raw_payload: String,
    pub progress: Option<Value>,
    pub timings: JobTimings,
}

pub async fn job_detail(pool: &AnyPool, id: &str) -> Result<JobDetail> {
    let record = job(pool, id).await?;
    let payload: Value = serde_json::from_str(&record.payload_json)
        .unwrap_or_else(|_| Value::String(record.payload_json.clone()));
    Ok(JobDetail {
        job: JobSummary::from_record(&record),
        payload,
        raw_payload: record.payload_json.clone(),
        progress: record
            .progress_json
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok()),
        timings: JobTimings {
            created_at: record.created_at,
            updated_at: record.updated_at,
            run_after: record.run_after,
            locked_at: record.locked_at,
            in_flight_until: record.in_flight_until,
        },
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct JobCount {
    pub status: String,
    pub count: i64,
}

pub async fn job_counts(pool: &AnyPool) -> Result<Vec<JobCount>> {
    let rows: Vec<(String, i64)> = localwayback_core::db::query_as(
        "SELECT status, COUNT(*) FROM jobs GROUP BY status ORDER BY status",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(status, count)| JobCount { status, count })
        .collect())
}

pub async fn job_count(pool: &AnyPool, status: &str) -> Result<i64> {
    let count: i64 =
        localwayback_core::db::query_scalar("SELECT COUNT(*) FROM jobs WHERE status = ?")
            .bind(status)
            .fetch_one(pool)
            .await?;
    Ok(count)
}

pub async fn job_kinds(pool: &AnyPool) -> Result<Vec<String>> {
    let rows: Vec<(String,)> =
        localwayback_core::db::query_as("SELECT DISTINCT kind FROM jobs ORDER BY kind")
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().map(|(kind,)| kind).collect())
}

#[derive(Debug, Clone, Serialize)]
pub struct JobKindState {
    pub kind: String,
    pub concurrency: i64,
    pub updated_at: Option<i64>,
}

pub async fn job_kind_states(pool: &AnyPool) -> Result<Vec<JobKindState>> {
    let rows: Vec<(String, i64, i64)> = localwayback_core::db::query_as(
        "SELECT kind, concurrency, updated_at FROM job_kind_config ORDER BY kind",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(kind, concurrency, updated_at)| JobKindState {
            kind,
            concurrency,
            updated_at: Some(updated_at),
        })
        .collect())
}

/// Knobs exposed by the UI for pausing a kind.
pub async fn job_kind_state(pool: &AnyPool, kind: &str) -> Result<Option<JobKindState>> {
    let row: Option<(String, i64, i64)> = localwayback_core::db::query_as(
        "SELECT kind, concurrency, updated_at FROM job_kind_config WHERE kind = ?",
    )
    .bind(kind)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(kind, concurrency, updated_at)| JobKindState {
        kind,
        concurrency,
        updated_at: Some(updated_at),
    }))
}

/// Paused kinds are a convenience view over `job_kind_config`.
pub async fn paused_kinds(pool: &AnyPool) -> Result<BTreeSet<String>> {
    let rows: Vec<(String,)> =
        localwayback_core::db::query_as("SELECT kind FROM job_kind_config WHERE concurrency = 0")
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().map(|(kind,)| kind).collect())
}

// ------------------------------------------------------------------ audit

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AuditFilter {
    pub actor: Option<String>,
    pub action: Option<String>,
    /// Epoch milliseconds or RFC 3339.
    pub since: Option<String>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct AuditEntry {
    pub id: String,
    pub actor: String,
    pub action: String,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub detail_json: Option<String>,
    pub ip: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuditPage {
    pub entries: Vec<AuditEntry>,
    pub next_cursor: Option<String>,
    pub total: i64,
}

pub fn parse_time_ms(value: &str) -> Result<i64> {
    let value = value.trim();
    if value.is_empty() {
        return Err(AdminError::Invalid("time must not be empty".to_string()));
    }
    if value.chars().all(|c| c.is_ascii_digit()) {
        let parsed = value
            .parse::<i64>()
            .map_err(|_| AdminError::Invalid("time is not a number".to_string()))?;
        return Ok(if parsed < 10_000_000_000 {
            parsed.saturating_mul(1000)
        } else {
            parsed
        });
    }
    let parsed = time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .or_else(|_| {
            let date = format!("{value}T00:00:00Z");
            time::OffsetDateTime::parse(&date, &time::format_description::well_known::Rfc3339)
        })
        .map_err(|_| {
            AdminError::Invalid("time must be epoch ms, YYYY-MM-DD or RFC 3339".to_string())
        })?;
    Ok(parsed.unix_timestamp().saturating_mul(1000))
}

pub async fn audit_log(
    pool: &AnyPool,
    filter: &AuditFilter,
    cursor: Option<&str>,
    limit: i64,
) -> Result<AuditPage> {
    let limit = limit.clamp(1, 500);
    let decode = cursor.map(decode_cursor).transpose()?;
    let since = filter
        .since
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(parse_time_ms)
        .transpose()?;

    let mut query = QueryBuilder::new(
        "SELECT id, actor, action, target_type, target_id, detail_json, ip, created_at
         FROM audit_log WHERE 1 = 1",
    );
    if let Some(actor) = filter.actor.as_deref().filter(|value| !value.is_empty()) {
        query.push(" AND actor = ").push_bind(actor);
    }
    if let Some(action) = filter.action.as_deref().filter(|value| !value.is_empty()) {
        if let Some(prefix) = action.strip_suffix('*') {
            query
                .push(" AND action LIKE ")
                .push_bind(format!("{prefix}%"));
        } else {
            query.push(" AND action = ").push_bind(action);
        }
    }
    if let Some(since) = since {
        query.push(" AND created_at >= ").push_bind(since);
    }
    if let Some((created_at, id)) = decode {
        query
            .push(" AND (created_at < ")
            .push_bind(created_at)
            .push(" OR (created_at = ")
            .push_bind(created_at)
            .push(" AND id < ")
            .push_bind(id)
            .push("))");
    }
    query
        .push(" ORDER BY created_at DESC, id DESC LIMIT ")
        .push_bind(limit + 1);

    let mut rows = query.build_query_as::<AuditEntry>().fetch_all(pool).await?;
    let has_more = i64::try_from(rows.len()).unwrap_or(0) > limit;
    if has_more {
        rows.truncate(usize::try_from(limit).unwrap_or(rows.len()));
    }
    let next_cursor = if has_more {
        rows.last()
            .map(|entry| encode_cursor(entry.created_at, &entry.id))
    } else {
        None
    };

    let mut count_query = QueryBuilder::new("SELECT COUNT(*) FROM audit_log WHERE 1 = 1");
    if let Some(actor) = filter.actor.as_deref().filter(|value| !value.is_empty()) {
        count_query.push(" AND actor = ").push_bind(actor);
    }
    if let Some(action) = filter.action.as_deref().filter(|value| !value.is_empty()) {
        if let Some(prefix) = action.strip_suffix('*') {
            count_query
                .push(" AND action LIKE ")
                .push_bind(format!("{prefix}%"));
        } else {
            count_query.push(" AND action = ").push_bind(action);
        }
    }
    if let Some(since) = since {
        count_query.push(" AND created_at >= ").push_bind(since);
    }
    let total: i64 = count_query.build_query_scalar().fetch_one(pool).await?;

    Ok(AuditPage {
        entries: rows,
        next_cursor,
        total,
    })
}

// -------------------------------------------------------------- integrity

#[derive(Debug, Clone, Serialize)]
pub struct ReplicaStateCount {
    pub state: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Default, sqlx::FromRow)]
pub struct DoctorRun {
    pub id: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub fix: DbBool,
    pub tier_count: i64,
    pub db_replicas: i64,
    pub storage_files: i64,
    pub missing_in_storage: i64,
    pub adopted: i64,
    pub mismatched: i64,
    pub orphans: i64,
    pub quarantined: i64,
    pub still_missing: i64,
    pub errors: i64,
    pub details_json: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct IntegritySummary {
    pub present: i64,
    pub corrupt: i64,
    pub missing: i64,
    pub replica_states: Vec<ReplicaStateCount>,
    pub quarantine_open: i64,
    pub trash_pending: i64,
    pub orphan_count: i64,
    pub last_scrub: Option<JobSummary>,
    pub last_doctor: Option<DoctorRun>,
}

pub async fn integrity_summary(pool: &AnyPool) -> Result<IntegritySummary> {
    let state_rows: Vec<(String, i64)> = localwayback_core::db::query_as(
        "SELECT state, COUNT(*) FROM blob_replicas GROUP BY state ORDER BY state",
    )
    .fetch_all(pool)
    .await?;
    let mut present = 0;
    let mut corrupt = 0;
    let mut missing = 0;
    let mut replica_states = Vec::new();
    for (state, count) in state_rows {
        match state.as_str() {
            "present" => present = count,
            "corrupt" => corrupt = count,
            "missing" => missing = count,
            _ => {}
        }
        replica_states.push(ReplicaStateCount { state, count });
    }

    let last_scrub = localwayback_core::db::query_as::<JobRecord>(&format!(
        "SELECT {JOB_COLUMNS} FROM jobs WHERE kind = 'scrub_blobs'
         ORDER BY created_at DESC, id DESC LIMIT 1"
    ))
    .fetch_optional(pool)
    .await?
    .map(|record| JobSummary::from_record(&record));

    let last_doctor = latest_doctor_run(pool).await?;

    Ok(IntegritySummary {
        present,
        corrupt,
        missing,
        replica_states,
        quarantine_open: quarantine::count_open(pool).await?,
        trash_pending: trash_pending_count(pool).await?,
        orphan_count: last_doctor.as_ref().map(|run| run.orphans).unwrap_or(0),
        last_scrub,
        last_doctor,
    })
}

pub async fn latest_doctor_run(pool: &AnyPool) -> Result<Option<DoctorRun>> {
    let row = localwayback_core::db::query_as::<DoctorRun>(
        "SELECT id, started_at, finished_at, fix, tier_count, db_replicas,
                storage_files, missing_in_storage, adopted, mismatched, orphans,
                quarantined, still_missing, errors, details_json, last_error
         FROM doctor_runs ORDER BY started_at DESC, id DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn quarantined(pool: &AnyPool, limit: i64) -> Result<Vec<QuarantineRecord>> {
    quarantine::open(pool, limit.clamp(1, 500))
        .await
        .map_err(Into::into)
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TrashEntry {
    pub id: String,
    pub blob_hash: String,
    pub tier: String,
    pub backend_key: String,
    pub trash_key: String,
    pub size_bytes: Option<i64>,
    pub trashed_at: i64,
    pub expires_at: i64,
    pub purged_at: Option<i64>,
}

pub async fn trash_entries(pool: &AnyPool, limit: i64) -> Result<Vec<TrashEntry>> {
    let rows = localwayback_core::db::query_as::<TrashEntry>(
        "SELECT id, blob_hash, tier, backend_key, trash_key, size_bytes,
                trashed_at, expires_at, purged_at
         FROM trash WHERE purged_at IS NULL
         ORDER BY expires_at ASC, id ASC LIMIT ?",
    )
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn trash_pending_count(pool: &AnyPool) -> Result<i64> {
    let count: i64 =
        localwayback_core::db::query_scalar("SELECT COUNT(*) FROM trash WHERE purged_at IS NULL")
            .fetch_one(pool)
            .await?;
    Ok(count)
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ProblemReplica {
    pub blob_hash: String,
    pub tier: String,
    pub state: String,
    pub last_error: Option<String>,
    pub updated_at: i64,
    pub size_bytes: Option<i64>,
}

pub async fn problem_replicas(pool: &AnyPool, limit: i64) -> Result<Vec<ProblemReplica>> {
    let rows = localwayback_core::db::query_as::<ProblemReplica>(
        "SELECT r.blob_hash, r.tier, r.state, r.last_error, r.updated_at,
                COALESCE(r.bytes_on_disk, b.size_bytes) AS size_bytes
         FROM blob_replicas r JOIN blobs b ON b.blake3_hex = r.blob_hash
         WHERE r.state IN ('corrupt', 'missing')
         ORDER BY r.updated_at DESC, r.blob_hash ASC
         LIMIT ?",
    )
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

// ------------------------------------------------------------------ blobs

#[derive(Debug, Clone, Serialize)]
pub struct BlobReference {
    pub item: ItemRecord,
    pub origin_checks: Vec<OriginCheckRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BlobDetail {
    pub blob: BlobRecord,
    pub replicas: Vec<ReplicaRecord>,
    pub items: Vec<BlobReference>,
    pub present_replicas: i64,
}

/// Resolve a full BLAKE3 hash, a unique prefix, or the `latest` alias.
pub async fn resolve_blob(pool: &AnyPool, hash: &str) -> Result<BlobRecord> {
    let trimmed = hash.trim();
    if trimmed.is_empty() {
        return Err(AdminError::Invalid(
            "blob hash must not be empty".to_string(),
        ));
    }
    if trimmed == "latest" {
        let row = localwayback_core::db::query_as::<BlobRecord>(
            "SELECT blake3_hex, sha256_hex, size_bytes, mime, media_kind, format_id,
                    created_at, last_accessed_at, refcount_derived
             FROM blobs ORDER BY created_at DESC, blake3_hex DESC LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        return row.ok_or_else(|| AdminError::NotFound("no blobs yet".to_string()));
    }
    if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return blobs::get(pool, &trimmed.to_ascii_lowercase())
            .await?
            .ok_or_else(|| AdminError::NotFound(format!("blob {trimmed}")));
    }
    if !(4..=63).contains(&trimmed.len()) || !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(AdminError::Invalid(
            "blob hash must be 4..64 hex characters".to_string(),
        ));
    }
    let rows = localwayback_core::db::query_as::<BlobRecord>(
        "SELECT blake3_hex, sha256_hex, size_bytes, mime, media_kind, format_id,
                created_at, last_accessed_at, refcount_derived
         FROM blobs WHERE blake3_hex LIKE ? ORDER BY created_at DESC LIMIT 2",
    )
    .bind(format!("{}%", trimmed.to_ascii_lowercase()))
    .fetch_all(pool)
    .await?;
    match rows.len() {
        0 => Err(AdminError::NotFound(format!("blob {trimmed}"))),
        1 => rows
            .into_iter()
            .next()
            .ok_or_else(|| AdminError::NotFound(format!("blob {trimmed}"))),
        _ => Err(AdminError::Conflict(
            "blob prefix is ambiguous; use more characters".to_string(),
        )),
    }
}

pub async fn blob_detail(pool: &AnyPool, hash: &str) -> Result<BlobDetail> {
    let blob = resolve_blob(pool, hash).await?;
    let replicas = replicas::list_for_blob(pool, &blob.blake3_hex).await?;
    let present_replicas = replica_present_count(pool, &blob.blake3_hex).await?;
    let items = items::find_by_blob(pool, &blob.blake3_hex).await?;
    let mut references = Vec::with_capacity(items.len());
    for item in items {
        let checks = items::origin_checks(pool, &item.id).await?;
        references.push(BlobReference {
            item,
            origin_checks: checks,
        });
    }
    Ok(BlobDetail {
        blob,
        replicas,
        items: references,
        present_replicas,
    })
}

async fn replica_present_count(pool: &AnyPool, hash: &str) -> Result<i64> {
    let count: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM blob_replicas WHERE blob_hash = ? AND state = 'present'",
    )
    .bind(hash)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct RecentBlob {
    pub blake3_hex: String,
    pub size_bytes: i64,
    pub mime: Option<String>,
    pub media_kind: String,
    pub created_at: i64,
}

pub async fn recent_blobs(pool: &AnyPool, limit: i64) -> Result<Vec<RecentBlob>> {
    let rows = localwayback_core::db::query_as::<RecentBlob>(
        "SELECT blake3_hex, size_bytes, mime, media_kind, created_at
         FROM blobs ORDER BY created_at DESC, blake3_hex DESC LIMIT ?",
    )
    .bind(limit.clamp(1, 100))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

// ---------------------------------------------------------------- storage

#[derive(Debug, Clone, Serialize)]
pub struct TierProbe {
    pub checked_at: i64,
    pub healthy: bool,
    pub latency_ms: i64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TierStorage {
    pub name: String,
    pub backend_type: String,
    pub role: String,
    pub priority: i64,
    pub writable: bool,
    pub readable: bool,
    pub used_bytes: i64,
    pub max_bytes: Option<i64>,
    pub high_watermark_pct: Option<i64>,
    pub low_watermark_pct: Option<i64>,
    pub replica_states: Vec<ReplicaStateCount>,
    pub last_probe: Option<TierProbe>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StorageOverview {
    pub tiers: Vec<TierStorage>,
    pub last_probe: Option<i64>,
}

pub async fn storage_overview(state: &AdminState) -> Result<StorageOverview> {
    let mut tiers = tier_rows(&state.pool).await?;
    let mut last_probe: Option<i64> = None;

    // Admin views must not fsync a canary on every page load. Probe at most
    // once per TTL; otherwise serve the recorded result.
    const PROBE_TTL_MS: i64 = 30_000;
    let recorded = latest_tier_probe(&state.pool).await?;
    let fresh = recorded
        .map(|checked_at| now_ms().saturating_sub(checked_at) < PROBE_TTL_MS)
        .unwrap_or(false);

    if let Some(router) = state.storage.as_ref().filter(|_| !fresh) {
        let reports = router.probe_tiers().await;
        let now = now_ms();
        for report in reports {
            let checked_at = now;
            last_probe = Some(checked_at);
            if let Err(err) = record_tier_probe(
                &state.pool,
                &report.tier,
                checked_at,
                report.error.is_none(),
                i64::try_from(report.latency_ms).unwrap_or(i64::MAX),
                report.error.as_deref(),
            )
            .await
            {
                tracing::warn!(tier = %report.tier, error = %err, "could not record tier probe");
            }
        }
    }

    if last_probe.is_none() {
        last_probe = latest_tier_probe(&state.pool).await?;
    }

    for tier in &mut tiers {
        tier.last_probe = tier_probe(&state.pool, &tier.name).await?;
    }
    Ok(StorageOverview { tiers, last_probe })
}

pub async fn tier_rows(pool: &AnyPool) -> Result<Vec<TierStorage>> {
    let rows = tiers::list(pool).await?;
    let states = replica_state_counts_by_tier(pool).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let replica_states = states.get(&row.name).cloned().unwrap_or_default();
        let used_bytes = replicas::tier_used_bytes(pool, &row.name).await?;
        out.push(tier_storage(&row, replica_states, used_bytes));
    }
    Ok(out)
}

fn tier_storage(
    row: &TierRecord,
    replica_states: Vec<ReplicaStateCount>,
    used_bytes: i64,
) -> TierStorage {
    TierStorage {
        name: row.name.clone(),
        backend_type: row.backend_type.clone(),
        role: row.role.clone(),
        priority: row.priority,
        writable: *row.writable,
        readable: *row.readable,
        used_bytes,
        max_bytes: row.max_bytes,
        high_watermark_pct: row.high_watermark_pct,
        low_watermark_pct: row.low_watermark_pct,
        replica_states,
        last_probe: None,
    }
}

/// Per-tier used bytes from present replica bookkeeping.
pub async fn tier_used_bytes(pool: &AnyPool, tier: &str) -> Result<i64> {
    replicas::tier_used_bytes(pool, tier)
        .await
        .map_err(Into::into)
}

pub async fn replica_state_counts_by_tier(
    pool: &AnyPool,
) -> Result<BTreeMap<String, Vec<ReplicaStateCount>>> {
    let rows: Vec<(String, String, i64)> = localwayback_core::db::query_as(
        "SELECT tier, state, COUNT(*) FROM blob_replicas
         GROUP BY tier, state ORDER BY tier, state",
    )
    .fetch_all(pool)
    .await?;
    let mut map: BTreeMap<String, Vec<ReplicaStateCount>> = BTreeMap::new();
    for (tier, state, count) in rows {
        map.entry(tier)
            .or_default()
            .push(ReplicaStateCount { state, count });
    }
    Ok(map)
}

pub async fn record_tier_probe(
    pool: &AnyPool,
    tier: &str,
    checked_at: i64,
    healthy: bool,
    latency_ms: i64,
    error: Option<&str>,
) -> Result<()> {
    localwayback_core::db::query(
        "INSERT INTO tier_probes (tier, checked_at, healthy, latency_ms, error)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (tier) DO UPDATE SET
             checked_at = excluded.checked_at,
             healthy = excluded.healthy,
             latency_ms = excluded.latency_ms,
             error = excluded.error",
    )
    .bind(tier)
    .bind(checked_at)
    .bind(DbBool(healthy))
    .bind(latency_ms)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn tier_probe(pool: &AnyPool, tier: &str) -> Result<Option<TierProbe>> {
    let row: Option<(i64, DbBool, i64, Option<String>)> = localwayback_core::db::query_as(
        "SELECT checked_at, healthy, latency_ms, error FROM tier_probes WHERE tier = ?",
    )
    .bind(tier)
    .fetch_optional(pool)
    .await?;
    Ok(
        row.map(|(checked_at, healthy, latency_ms, error)| TierProbe {
            checked_at,
            healthy: healthy.0,
            latency_ms,
            error,
        }),
    )
}

pub async fn latest_tier_probe(pool: &AnyPool) -> Result<Option<i64>> {
    let row: Option<i64> =
        localwayback_core::db::query_scalar("SELECT MAX(checked_at) FROM tier_probes")
            .fetch_one(pool)
            .await?;
    Ok(row)
}

/// Fill used bytes for a single tier view (queries above sum replicas lazily).
pub async fn fill_tier_usage(pool: &AnyPool, tier: &mut TierStorage) -> Result<()> {
    tier.used_bytes = replicas::tier_used_bytes(pool, &tier.name).await?;
    Ok(())
}

// ------------------------------------------------------------------- stats

#[derive(Debug, Clone, Serialize)]
pub struct OriginStat {
    pub origin: String,
    pub count: i64,
    pub bytes: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Stats {
    pub items: i64,
    pub blobs: i64,
    pub bytes: i64,
    pub captures: Option<i64>,
    pub items_by_origin: Vec<OriginStat>,
    pub bytes_by_origin: Vec<OriginStat>,
    pub jobs_by_status: Vec<JobCount>,
    pub tiers: Vec<TierStorage>,
}

pub async fn stats(state: &AdminState) -> Result<Stats> {
    let item_count = items::count(&state.pool).await?;
    let blob_count = blobs::count(&state.pool).await?;
    let bytes = blobs::total_bytes(&state.pool).await?;
    let origins = items::count_by_origin(&state.pool).await?;
    let items_by_origin: Vec<OriginStat> = origins
        .iter()
        .map(|stat| OriginStat {
            origin: stat.origin.clone(),
            count: stat.count,
            bytes: stat.bytes,
        })
        .collect();
    let bytes_by_origin = items_by_origin.clone();
    let jobs_by_status = job_counts(&state.pool).await?;

    let mut tier_views = tier_rows(&state.pool).await?;
    for tier in &mut tier_views {
        fill_tier_usage(&state.pool, tier).await?;
    }

    Ok(Stats {
        items: item_count,
        blobs: blob_count,
        bytes,
        captures: None,
        items_by_origin,
        bytes_by_origin,
        jobs_by_status,
        tiers: tier_views,
    })
}

/// Database file size in bytes (SQLite `page_count * page_size`).
pub async fn database_bytes(pool: &AnyPool) -> Result<i64> {
    if localwayback_core::db::is_postgres() {
        return Ok(localwayback_core::db::query_scalar(
            "SELECT pg_database_size(current_database())",
        )
        .fetch_one(pool)
        .await?);
    }
    let pages: i64 = localwayback_core::db::query_scalar("PRAGMA page_count")
        .fetch_one(pool)
        .await?;
    let size: i64 = localwayback_core::db::query_scalar("PRAGMA page_size")
        .fetch_one(pool)
        .await?;
    Ok(pages.saturating_mul(size))
}

pub async fn instance_id(pool: &AnyPool) -> Result<Option<String>> {
    let value: Option<String> = localwayback_core::db::query_scalar(
        "SELECT value FROM schema_meta WHERE key = 'instance_id'",
    )
    .fetch_optional(pool)
    .await?;
    Ok(value)
}

/// Queue stats for the overview cards.
pub async fn waiting_jobs(pool: &AnyPool) -> Result<i64> {
    let count: i64 =
        localwayback_core::db::query_scalar("SELECT COUNT(*) FROM jobs WHERE status = 'queued'")
            .fetch_one(pool)
            .await?;
    Ok(count)
}

/// A handle-friendly watcher used by tests and future SSE counters.
pub fn queue_present(state: &AdminState) -> Option<&Arc<JobQueue>> {
    state.jobs.as_ref()
}

// ---------------------------------------------------------------- parity

/// Parity sets with their recorded shard count. No bytes are read: this is the
/// list view, not a verification.
pub async fn parity_sets(pool: &AnyPool, limit: i64) -> Result<Vec<ParitySetSummary>> {
    Ok(parity::list_with_counts(pool, limit).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip() {
        let cursor = encode_cursor(1_700_000_000_000, "01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let (created, id) = decode_cursor(&cursor).expect("cursor");
        assert_eq!(created, 1_700_000_000_000);
        assert_eq!(id, "01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert!(decode_cursor("nope").is_err());
        assert!(decode_cursor("x:y").is_err());
    }

    #[test]
    fn parses_admin_times() {
        assert_eq!(
            parse_time_ms("1700000000").expect("seconds"),
            1_700_000_000_000
        );
        assert_eq!(
            parse_time_ms("1700000000000").expect("millis"),
            1_700_000_000_000
        );
        assert_eq!(
            parse_time_ms("2026-11-27").expect("date"),
            1_795_737_600_000
        );
        assert!(parse_time_ms("not a time").is_err());
    }
}
